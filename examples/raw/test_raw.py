"""The weeks 9-12 exit test: workers and a host in languages Reins has no binding for, from the specification.

    cd examples && python3 -m pytest raw -q

What runs (standard library only, offline, deterministic: the model is a script):

* the schema validator of raw_schema.py against every fixture of protocol/fixtures/MANIFEST.json, so that the
  checks below rest on a validator that agrees with the specification's own examples;
* each Ruby worker alone on its pipe, fed well-formed, malformed and hostile messages;
* a run over stdio: reins-runtime starts the Ruby controller, tool and model workers as process workers
  (through pipe_tap.py, which records every line), and a JSON Lines host written here drives it;
* the same over HTTP: the Ruby workers are remote workers leasing requests, and sh/host.sh is the host, both
  through a recording proxy;
* every line and every HTTP body the Ruby workers and host.sh send, and every answer they get, is checked
  against protocol/schema, tool values against the output_schema each tool declares.

It skips only when ruby or curl is missing. jq is needed by host.sh, and its absence fails the HTTP test.
reins-runtime is $REINS_RUNTIME, or target/debug/reins-runtime (built with cargo if it is missing).
"""

from __future__ import annotations

import base64
import hashlib
import http.client
import http.server
import json
import os
import queue
import secrets
import shutil
import signal
import subprocess
import sys
import threading
import time
from pathlib import Path

import pytest

HERE = Path(__file__).resolve().parent
REPO = HERE.parent.parent
PROTOCOL = REPO / "protocol"
RUBY_DIR = HERE / "ruby"
HOST_SH = HERE / "sh" / "host.sh"
PIPE_TAP = HERE / "pipe_tap.py"

sys.path.insert(0, str(HERE))
from raw_schema import Malformed, Schemas, json_equal, strict_line, strict_loads  # noqa: E402

RUBY = shutil.which("ruby")
CURL = shutil.which("curl")
pytestmark = pytest.mark.skipif(not (RUBY and CURL), reason="needs ruby and curl on PATH")

ADAPTER = "adapter.schema.json"
COMMON = "common.schema.json"
CONTROLLER = "controller.schema.json"
EVENTS = "events.schema.json"
HOST = "host.schema.json"
MODEL = "model.schema.json"

GREET = '# Greets someone.\ndef greet(name)\n  "Hello, " + name + "!"\nend\n'
TEST_GREET = """require_relative "greet"
checks = {
  'greet("Ada")' => ["Hello, Ada!", -> { greet("Ada") }],
  "greet(nil)" => ["Hello, world!", -> { greet(nil) }],
  'greet("")' => ["Hello, world!", -> { greet("") }],
}
failed = 0
checks.each do |call, (want, run)|
  got = begin
    run.call
  rescue StandardError => e
    e.class.name
  end
  next if got == want
  failed += 1
  puts "FAIL #{call}: expected #{want.inspect}, got #{got.inspect}"
end
puts "#{checks.size - failed} of #{checks.size} checks passed"
exit(failed.zero? ? 0 : 1)
"""
FIX_1 = '# Greets someone.\ndef greet(name)\n  "Hello, #{name || "world"}!"\nend\n'
# Not ASCII on purpose: the diff then has multi-byte characters that chunked artifact reads must not split.
FIX_2 = ('# Greets someone (grüßt jemanden) \U0001F44B.\ndef greet(name)\n  name = "world" if name.nil? || name.empty?\n'
         '  "Hello, #{name}!"\nend\n')
TASK = {
    "file": "greet.rb",
    "test": "test_greet.rb",
    "task": 'greet(nil) and greet("") must return "Hello, world!"',
    "max_attempts": 2,
}


def turns(delay_ms: int = 0) -> dict:
    """The model's script: a first fix that misses greet(""), then the right one."""
    first = {"text": "Use string interpolation with a default:\n\n```ruby\n" + FIX_1 + "```\n"}
    if delay_ms:
        first["delay_ms"] = delay_ms
    return {"turns": [first, {"text": "Treat an empty name like a missing one:\n\n```ruby\n" + FIX_2 + "```\n"}]}


def sha256(data: bytes) -> str:
    return "sha256:" + hashlib.sha256(data).hexdigest()


def run_config(workers: dict) -> dict:
    return {
        "version": 1,
        "controller": {"kind": "worker", "name": "ruby.repair", "worker": "ruby-controller"},
        "models": {"coder": {"provider": "ruby-scripted"}},
        "tools": ["file.read", "file.write", "ruby.test"],
        "workers": workers,
        "policy": {
            "default": "deny",
            "rules": [
                {"effect": "fs.read", "decision": "allow"},
                # Matches only because the tool names its paths with path_args (section 5.2).
                {"tool": "file.write", "paths": ["*.rb"], "decision": "defer", "deadline_ms": 60000},
                {"tool": "ruby.test", "decision": "allow"},
            ],
        },
        "verify": {"require": ["tests"]},
        "grants": ["fs.read", "fs.write", "exec"],
        "deadlines": {"decide_ms": 10000, "model_ms": 20000, "tool_ms": 30000},
        "budget": {"max_steps": 20},
    }


def make_project(root: Path) -> Path:
    project = root / "project"
    project.mkdir()
    (project / "greet.rb").write_text(GREET)
    (project / "test_greet.rb").write_text(TEST_GREET)
    return project


def write_secret(path: Path, text: str) -> Path:
    fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    with os.fdopen(fd, "w") as handle:
        handle.write(text + "\n")
    return path


def stop(proc: subprocess.Popen | None, grace: float = 10.0) -> int | None:
    """Stops a process this test started, by its PID: SIGTERM, then SIGKILL after `grace` seconds."""
    if proc is None:
        return None
    if proc.poll() is None:
        proc.send_signal(signal.SIGTERM)
        try:
            proc.wait(timeout=grace)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait(timeout=10)
    return proc.returncode


# ---------------------------------------------------------------------------------------------------------------
# Fixtures


@pytest.fixture(scope="module")
def schemas() -> Schemas:
    return Schemas(PROTOCOL / "schema")


@pytest.fixture(scope="module")
def runtime_bin() -> str:
    explicit = os.environ.get("REINS_RUNTIME")
    if explicit:
        assert os.access(explicit, os.X_OK), f"REINS_RUNTIME={explicit} is not an executable"
        return explicit
    binary = REPO / "target" / "debug" / ("reins-runtime.exe" if os.name == "nt" else "reins-runtime")
    if not binary.exists():
        cargo = shutil.which("cargo")
        assert cargo, f"{binary} is missing and cargo is not on PATH to build it"
        subprocess.run([cargo, "build", "--quiet", "--bin", "reins-runtime"], cwd=REPO, check=True, timeout=3600)
    assert os.access(binary, os.X_OK), f"{binary} is not an executable"
    return str(binary)


# ---------------------------------------------------------------------------------------------------------------
# Checking what the workers send and receive, on a pipe and over HTTP alike


class WorkerTraffic:
    """Checks the messages between the runtime and the Ruby workers against the schemas (sections 6, 7, 11.6).

    `to_worker` takes what the runtime sends (a pipe line, or the request of a Lease), `from_worker` what a
    worker sends back (a pipe line, or the body of a delta or reply). Requests and replies are paired by id; a
    tool's value is checked against the output_schema the worker declared, a model's against ChatOutput.
    """

    def __init__(self, schemas: Schemas):
        self.schemas = schemas
        self.problems: list[str] = []
        self.output_schemas: dict[str, dict] = {}
        self.outstanding: dict[str, dict] = {}  # id -> request still waiting for its final reply
        self.answered: dict[str, dict] = {}  # id -> the last request with that id that got its final reply
        self.deltas: dict[str, list] = {}  # id -> stream items of the latest request with that id
        self.cancelled: list[str] = []
        self.counts: dict[str, int] = {}

    def _check(self, where: str, instance, file: str, definition: str) -> None:
        for error in self.schemas.errors(instance, file, definition):
            self.problems.append(f"{where}: {definition}: {error}")

    def _count(self, key: str) -> None:
        self.counts[key] = self.counts.get(key, 0) + 1

    def provides(self, where: str, provides: dict) -> None:
        for tool in provides.get("tools", []):
            self._check(f"{where} tool {tool.get('name')}", tool, COMMON, "ToolSpec")
            for member in ("input_schema", "output_schema", "effects", "idempotent"):
                if member not in tool:
                    self.problems.append(f"{where}: tool {tool.get('name')} does not declare {member}")
            self.output_schemas[tool["name"]] = tool.get("output_schema", {})

    def _request(self, where: str, message: dict) -> None:
        ident = message.get("id")
        if ident in self.outstanding:
            self.problems.append(f"{where}: {ident} is sent again while it is in flight")
        self.outstanding[ident] = message
        self.deltas[ident] = []

    def to_worker(self, where: str, message: dict) -> None:
        op = message.get("op")
        self._count(f"> {op}")
        if op == "hello":
            self._check(where, message, ADAPTER, "WorkerHelloRequest")
        elif op == "decide" or (op is None and "event" in message):
            self._check(where, message, CONTROLLER, "DecideRequest")
        elif op == "invoke":
            self._check(where, message, ADAPTER, "InvokeRequest")
            if message.get("capability", "").startswith("model:"):
                self._check(f"{where} args", message.get("args"), MODEL, "ChatRequest")
                if "options" in message:
                    self._check(f"{where} options", message["options"], ADAPTER, "ModelCallOptions")
        elif op == "cancel":
            self._check(where, message, ADAPTER, "CancelNotification")
            if self.outstanding.pop(message.get("id"), None) is not None:
                self.cancelled.append(message["id"])
            return
        else:
            self.problems.append(f"{where}: unexpected message to a worker: {json.dumps(message)[:200]}")
            return
        self._request(where, message)

    def from_worker(self, where: str, message: dict) -> None:
        ident = message.get("id")
        request = self.outstanding.get(ident)
        if request is None:
            if ident in self.answered:
                self.problems.append(f"{where}: a message for {ident} after its final reply")
            elif ident in self.cancelled:
                self.problems.append(f"{where}: a message for {ident} after it was cancelled")
            else:
                self.problems.append(f"{where}: {ident!r} answers no request")
            return
        op = request.get("op", "decide")
        if "delta" in message:
            self._count(f"< delta {op}")
            self._check(where, message, ADAPTER, "InvokeDelta")
            if op != "invoke":
                self.problems.append(f"{where}: a stream item for a {op} request")
            elif request["capability"].startswith("model:"):
                self._check(f"{where} delta", message["delta"], MODEL, "ChatDelta")
            self.deltas[ident].append(message["delta"])
            return
        del self.outstanding[ident]
        self.answered[ident] = request
        if "error" in message:
            self._count(f"< error {op}")
            self._check(where, message, COMMON, "ErrorReply")
        elif op == "hello":
            self._count("< hello")
            self._check(where, message, ADAPTER, "WorkerHelloReply")
            self.provides(where, message.get("result", {}).get("provides", {}))
        elif op == "decide":
            self._count("< decide")
            self._check(where, message, CONTROLLER, "DecideReply")
        elif op == "invoke":
            self._count("< invoke")
            self._check(where, message, ADAPTER, "InvokeReply")
            capability = request["capability"]
            if capability.startswith("model:"):
                self._check(f"{where} value", message.get("value"), MODEL, "ChatOutput")
            else:
                schema = self.output_schemas.get(capability.removeprefix("tool:"))
                if schema is None:
                    self.problems.append(f"{where}: no output_schema known for {capability}")
                else:
                    for error in self.schemas.errors_against(message.get("value"), schema):
                        self.problems.append(f"{where}: value of {capability}: {error}")
        else:
            self.problems.append(f"{where}: a reply to {op}")

    def unanswered(self) -> list[str]:
        return sorted(self.outstanding)


def check_pipe_log(path: Path, traffic: WorkerTraffic) -> int:
    """Checks a pipe_tap.py log: every line framed as section 2.1 asks, then the message itself."""
    count = 0
    for number, raw in enumerate(path.read_bytes().split(b"\n")[:-1], start=1):
        where = f"{path.name}:{number}"
        direction, line = raw[:1], raw[1:] + b"\n"
        if line.startswith(b"~"):
            traffic.problems.append(f"{where}: a line without its line feed")
            continue
        try:
            message = strict_line(line)
        except Malformed as error:
            traffic.problems.append(f"{where}: malformed line: {error}")
            continue
        count += 1
        if direction == b">":
            traffic.to_worker(where, message)
        elif direction == b"<":
            traffic.from_worker(where, message)
        else:
            traffic.problems.append(f"{where}: unknown direction {direction!r}")
    return count


# ---------------------------------------------------------------------------------------------------------------
# A JSON Lines peer over a child's pipes


class Pipe:
    def __init__(self, argv: list[str], env: dict | None = None, cwd: str | None = None):
        self.proc = subprocess.Popen(argv, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                                     env=env, cwd=cwd)
        self.lines: queue.Queue = queue.Queue()
        self.received: list[bytes] = []
        self.stderr = bytearray()
        threading.Thread(target=self._read_out, daemon=True).start()
        threading.Thread(target=self._read_err, daemon=True).start()
        self.held: list[dict] = []

    def _read_out(self) -> None:
        for line in self.proc.stdout:
            self.received.append(line)
            self.lines.put(line)
        self.lines.put(None)

    def _read_err(self) -> None:
        for chunk in iter(lambda: self.proc.stderr.read1(65536), b""):
            self.stderr.extend(chunk)

    def send(self, message) -> None:
        data = message if isinstance(message, bytes) else (json.dumps(message) + "\n").encode()
        self.proc.stdin.write(data)
        self.proc.stdin.flush()

    def next(self, timeout: float = 30.0) -> dict:
        line = self.lines.get(timeout=timeout)
        if line is None:
            raise EOFError(f"the peer closed its output; stderr: {bytes(self.stderr).decode(errors='replace')[-2000:]}")
        return strict_line(line)

    def reply(self, ident: str, timeout: float = 30.0) -> tuple[dict, list[dict]]:
        """Waits for the final reply to `ident`; returns it and the stream items for it that came first."""
        items = []
        deadline = time.monotonic() + timeout
        for held in list(self.held):
            if held.get("id") == ident:
                self.held.remove(held)
                if "delta" in held:
                    items.append(held)
                else:
                    return held, items
        while True:
            message = self.next(max(deadline - time.monotonic(), 0.01))
            if message.get("id") == ident and "op" not in message:
                if "delta" in message:
                    items.append(message)
                    continue
                return message, items
            self.held.append(message)

    def silent(self, seconds: float) -> bool:
        try:
            line = self.lines.get(timeout=seconds)
        except queue.Empty:
            return True
        self.lines.put(line)
        return False

    def close(self, timeout: float = 15.0) -> int:
        try:
            self.proc.stdin.close()
        except BrokenPipeError:
            pass
        try:
            return self.proc.wait(timeout=timeout)
        except subprocess.TimeoutExpired:
            return stop(self.proc)


def ruby_worker(name: str, *extra: str) -> Pipe:
    return Pipe([RUBY, str(RUBY_DIR / f"{name}.rb"), *extra, "--stdio"])


def handshake(pipe: Pipe, traffic: WorkerTraffic, capabilities=None) -> dict:
    hello = {"v": 1, "id": "hello", "op": "hello", "protocol": {"min": 1, "max": 1},
             "runtime": {"name": "test_raw", "version": "1"},
             "capabilities": capabilities or ["model", "tool", "finish", "fail", "emit", "verify"]}
    traffic.to_worker("hello", hello)
    pipe.send(hello)
    reply, _ = pipe.reply("hello")
    traffic.from_worker("hello reply", reply)
    return reply


def handles(root: Path, grants: list[str]) -> dict:
    return {"workspace": {"id": "ws_1", "kind": "disposable", "root": str(root), "revision": "rev_" + "0" * 64,
                          "grants": grants}}


# ---------------------------------------------------------------------------------------------------------------
# 1. The validator agrees with the specification's fixtures


def test_validator_agrees_with_every_fixture(schemas):
    fixtures = PROTOCOL / "fixtures"
    manifest = json.loads((fixtures / "MANIFEST.json").read_text())
    checked = 0
    disagreements = []
    for entry in manifest["definitions"]:
        file = Path(entry["schema"]).name
        folder = file.removesuffix(".schema.json")
        for verdict in ("valid", "invalid"):
            paths = sorted((fixtures / verdict / folder / entry["definition"]).glob("*.json"))
            assert len(paths) == entry[verdict], f"{verdict}/{folder}/{entry['definition']}: count differs from MANIFEST"
            for path in paths:
                checked += 1
                errors = schemas.errors(json.loads(path.read_text()), file, entry["definition"])
                if bool(errors) != (verdict == "invalid"):
                    disagreements.append(f"{path.relative_to(fixtures)}: {errors[:1]}")
    assert not disagreements, disagreements
    malformed = sorted((fixtures / "malformed").glob("*.raw"))
    assert malformed
    for path in malformed:
        with pytest.raises(Malformed):
            strict_line(path.read_bytes())
    assert checked > 600


# ---------------------------------------------------------------------------------------------------------------
# 2. The Ruby workers alone on their pipes


def test_tool_worker_on_its_pipe(schemas, tmp_path):
    root = make_project(tmp_path)
    outside = tmp_path / "outside.txt"
    outside.write_text("not yours\n")
    (root / "escape.rb").symlink_to(outside)
    (root / "slow_test.rb").write_text(
        'File.write("pid", Process.pid.to_s)\n$stdout.sync = true\nputs "started"\nsleep 30\n')
    traffic = WorkerTraffic(schemas)
    pipe = ruby_worker("tool")
    calls = iter(range(1, 1000))

    def call(tool: str, args: dict, grants=("fs.read", "fs.write", "exec"), deadline_ms=30000, **extra) -> dict:
        ident = f"call_{next(calls)}"
        message = {"v": 1, "id": ident, "op": "invoke", "capability": f"tool:{tool}", "run": "r1", "args": args,
                   "deadline_ms": deadline_ms, "effect": f"r1/{ident}", "handles": handles(root, list(grants)),
                   **extra}
        traffic.to_worker(ident, message)
        pipe.send(message)
        reply, items = pipe.reply(ident)
        for item in items:
            traffic.from_worker(f"{ident} delta", item)
        traffic.from_worker(ident, reply)
        return reply

    try:
        hello = handshake(pipe, traffic)
        names = [tool["name"] for tool in hello["result"]["provides"]["tools"]]
        assert names == ["file.read", "file.write", "ruby.test"]
        assert all(tool["idempotent"] is True for tool in hello["result"]["provides"]["tools"])

        read = call("file.read", {"path": "greet.rb"})
        assert read["value"]["content"] == GREET and read["value"]["sha256"] == sha256(GREET.encode())
        assert call("file.read", {"path": "greet.rb"}) == {**read, "id": "call_2"}, "the same call, the same value"

        for path, reason in [("../outside.txt", "'..'"), ("/etc/hostname", "absolute"), ("escape.rb", "outside"),
                             ("a\u0000b", "NUL")]:
            refused = call("file.read", {"path": path})
            assert refused["error"]["code"] == "validation_failed", refused
            assert refused["error"]["data"]["path"] == "/path" and reason in refused["error"]["data"]["reason"]
        assert call("file.read", {"path": "missing.rb"})["error"]["code"] == "not_found"
        assert call("file.write", {"path": "escape.rb", "content": "x", "base_sha256": None})["error"]["code"] == \
            "validation_failed"
        assert outside.read_text() == "not yours\n"

        no_grant = call("file.write", {"path": "greet.rb", "content": FIX_2, "base_sha256": sha256(GREET.encode())},
                        grants=("fs.read",))
        assert no_grant["error"]["code"] == "tool_failed" and no_grant["error"]["data"]["missing"] == ["fs.write"]
        no_root = call("file.read", {"path": "greet.rb"}, handles={})
        assert no_root["error"]["code"] == "tool_failed" and no_root["error"]["data"]["missing"] == ["workspace"]

        stale = call("file.write", {"path": "greet.rb", "content": FIX_2, "base_sha256": sha256(b"something else")})
        assert stale["error"]["code"] == "stale_revision" and stale["error"]["data"]["paths"] == ["greet.rb"]
        written = call("file.write", {"path": "greet.rb", "content": FIX_2, "base_sha256": sha256(GREET.encode())})
        assert written["value"] == {"path": "greet.rb", "sha256": sha256(FIX_2.encode()),
                                    "bytes": len(FIX_2.encode()), "changed": True}
        again = call("file.write", {"path": "greet.rb", "content": FIX_2, "base_sha256": sha256(GREET.encode())})
        assert again["value"]["changed"] is False, "repeating a write is harmless (it is declared idempotent)"
        assert (root / "greet.rb").read_text() == FIX_2

        test = call("ruby.test", {"path": "test_greet.rb"})
        assert test["value"]["passed"] is True and test["value"]["exit_status"] == 0
        assert test["evidence"] == [{"name": "tests", "passed": True, "summary": test["value"]["summary"],
                                     "data": {"script": "test_greet.rb", "exit_status": 0,
                                              "duration_ms": test["value"]["duration_ms"]}}]
        assert traffic.deltas[test["id"]] == [{"stream": "output", "text": "3 of 3 checks passed\n"}]
        assert call("ruby.test", {"path": "test_greet.rb"}, grants=("fs.read",))["error"]["data"]["missing"] == ["exec"]

        timed = call("ruby.test", {"path": "slow_test.rb"}, deadline_ms=1500)
        assert timed["value"]["timed_out"] is True and timed["value"]["passed"] is False
        pid = int((root / "pid").read_text())
        assert not Path(f"/proc/{pid}").exists() or "zombie" in Path(f"/proc/{pid}/status").read_text().lower()

        # Cancellation (section 7.5): no reply at all, and the test process is gone.
        (root / "pid").unlink()
        slow = {"v": 1, "id": "call_slow", "op": "invoke", "capability": "tool:ruby.test", "run": "r1",
                "args": {"path": "slow_test.rb"}, "deadline_ms": 30000, "effect": "r1/slow",
                "handles": handles(root, ["fs.read", "exec"])}
        traffic.to_worker("slow", slow)
        pipe.send(slow)
        first = pipe.next(10)
        assert first["id"] == "call_slow" and "delta" in first
        traffic.from_worker("slow delta", first)
        pid = int((root / "pid").read_text())
        cancel = {"v": 1, "op": "cancel", "id": "call_slow"}
        traffic.to_worker("cancel", cancel)
        pipe.send(cancel)
        assert pipe.silent(1.5), "a cancelled call is not answered"
        assert not Path(f"/proc/{pid}/cmdline").exists() or not Path(f"/proc/{pid}/cmdline").read_bytes()

        # Malformed and unexpected input (sections 2.6, 2.7): answered where an id can be read, never fatal.
        replies = {}
        for ident, raw in [
            ("bad_v", {"v": 2, "id": "bad_v", "op": "invoke"}),
            ("bad_op", {"v": 1, "id": "bad_op", "op": "summon"}),
            ("no_op", {"v": 1, "id": "no_op", "args": {}}),
            ("big", {"v": 1, "id": "big", "op": "invoke", "capability": "tool:file.read", "run": "r1",
                     "args": {"path": "greet.rb", "n": 2**60}, "deadline_ms": 1000, "effect": "r1/big",
                     "handles": handles(root, ["fs.read"])}),
            ("other_tool", {"v": 1, "id": "other_tool", "op": "invoke", "capability": "tool:shell.run", "run": "r1",
                            "args": {}, "deadline_ms": 1000, "effect": "r1/x"}),
            ("no_controller", {"v": 1, "id": "no_controller", "op": "decide", "run": "r1", "input": {},
                               "state": {}, "event": {"type": "start"}}),
        ]:
            pipe.send(raw)
            replies[ident], _ = pipe.reply(ident, timeout=10)
            assert set(replies[ident]) == {"v", "id", "error"}
            for error in schemas.errors(replies[ident], COMMON, "ErrorReply"):
                traffic.problems.append(f"{ident}: {error}")
        assert replies["bad_v"]["error"]["code"] == "unsupported_version"
        assert replies["bad_op"]["error"]["code"] == "unsupported_op"
        assert replies["no_op"]["error"]["code"] == "invalid_message"
        assert replies["big"]["error"]["code"] == "invalid_message"
        assert replies["other_tool"]["error"]["code"] == "unsupported_capability"
        assert replies["no_controller"]["error"]["code"] == "not_found"
        for raw in [b"not json\n", b"\xef\xbb\xbf{\"v\":1}\n", b'{"v":1,"id":"d","id":"e","op":"hello"}\n',
                    b"[1,2]\n", b"\xff\xfe\n", b'{"v":1,"op":"event"}\n', b"\n"]:
            pipe.send(raw)
        assert pipe.silent(0.5), "lines without a readable id are not answered"
        assert call("file.read", {"path": "test_greet.rb"})["value"]["content"] == TEST_GREET, "still serving"
    finally:
        code = pipe.close()
    assert code == 0, bytes(pipe.stderr).decode(errors="replace")
    assert traffic.problems == [], traffic.problems
    assert traffic.unanswered() == []
    for line in pipe.received:
        assert line.endswith(b"\n") and b"\n" not in line[:-1] and b"\r" not in line


def test_controller_and_model_workers_on_their_pipes(schemas, tmp_path):
    script = tmp_path / "turns.json"
    script.write_text(json.dumps(turns()))
    traffic = WorkerTraffic(schemas)
    controller = ruby_worker("controller")
    model = ruby_worker("model", "--script", str(script))
    try:
        assert handshake(controller, traffic)["result"]["capabilities"] == ["model", "tool", "finish", "fail",
                                                                              "verify", "emit"]
        handshake(model, traffic, ["model", "tool", "finish", "fail"])

        def decide(ident, state, event, task=TASK, **extra):
            message = {"v": 1, "id": ident, "op": "decide", "run": "r1", "input": task, "state": state,
                       "event": event, **extra}
            traffic.to_worker(ident, message)
            controller.send(message)
            reply, _ = controller.reply(ident)
            traffic.from_worker(ident, reply)
            return reply

        start = decide("r1/0", {}, {"type": "start"})
        assert start["action"] == {"type": "tool", "name": "file.read", "args": {"path": "greet.rb"}}
        assert decide("r1/0", {}, {"type": "start"}) == start, "the same request, the same reply (section 6.6)"
        read_value = {"path": "greet.rb", "encoding": "utf8", "content": GREET, "bytes": len(GREET),
                      "sha256": sha256(GREET.encode())}
        ask = decide("r1/1", start["state"], {"type": "tool", "name": "file.read", "value": read_value})
        assert ask["action"]["type"] == "model" and ask["action"]["name"] == "coder"

        chat = {"v": 1, "id": "call_m", "op": "invoke", "capability": "model:ruby-scripted", "run": "r1",
                "args": ask["action"]["args"], "deadline_ms": 10000, "effect": "r1/1", "options": {"role": "coder"}}
        traffic.to_worker("model", chat)
        model.send(chat)
        answer, items = model.reply("call_m")
        for item in items:
            traffic.from_worker("model delta", item)
        traffic.from_worker("model", answer)
        assert "".join(item["delta"]["text"] for item in items) == answer["value"]["text"]

        write = decide("r1/2", ask["state"], {"type": "model", "name": "coder", "value": answer["value"]})
        assert write["action"] == {"type": "tool", "name": "file.write",
                                   "args": {"path": "greet.rb", "content": FIX_1,
                                            "base_sha256": sha256(GREET.encode())}}

        denied = decide("r1/3", write["state"], {"type": "tool", "name": "file.write",
                                                 "error": {"code": "denied", "message": "the host denied it"}})
        assert denied["action"]["type"] == "fail" and denied["action"]["error"]["code"] == "blocked"
        assert denied["action"]["error"]["data"]["cause"]["code"] == "denied"

        bad = decide("r2/0", {}, {"type": "start"}, task={"file": "greet.rb"})
        assert bad["action"]["error"]["code"] == "x_invalid_input"
        other = decide("r3/0", {}, {"type": "start"}, controller="someone.else")
        assert other["error"]["code"] == "not_found"

        past_script = dict(chat, id="call_m2", args={**chat["args"], "messages": [
            {"role": "user", "content": "1"}, {"role": "assistant", "content": "2"},
            {"role": "user", "content": "3"}, {"role": "assistant", "content": "4"}, {"role": "user", "content": "5"}]})
        traffic.to_worker("model 2", past_script)
        model.send(past_script)
        failed, _ = model.reply("call_m2")
        traffic.from_worker("model 2", failed)
        assert failed["error"]["code"] == "model_failed"
    finally:
        assert controller.close() == 0
        assert model.close() == 0
    assert traffic.problems == [], traffic.problems
    assert traffic.unanswered() == []


def test_a_cancelled_model_stream_stops_on_its_pipe(schemas, tmp_path):
    """Section 7.5 for a model: a cancel in the middle of a stream stops the deltas and the call is never
    answered; the worker goes on serving the next call."""
    script = tmp_path / "turns.json"
    script.write_text(json.dumps(turns(delay_ms=3000)))
    traffic = WorkerTraffic(schemas)
    model = ruby_worker("model", "--script", str(script))
    try:
        handshake(model, traffic, ["model", "tool", "finish", "fail"])
        chat = {"v": 1, "id": "call_slow", "op": "invoke", "capability": "model:ruby-scripted", "run": "r1",
                "args": {"system": "You fix Ruby.", "messages": [{"role": "user", "content": TASK["task"]}]},
                "deadline_ms": 10000, "effect": "r1/1", "options": {"role": "coder"}}
        traffic.to_worker("slow model", chat)
        model.send(chat)
        first = model.next(10)
        assert first["id"] == "call_slow" and "delta" in first, first
        traffic.from_worker("slow model delta", first)
        cancel = {"v": 1, "op": "cancel", "id": "call_slow"}
        traffic.to_worker("cancel", cancel)
        model.send(cancel)
        # Without the cancel, the next of its four deltas would come within 0.75 s.
        assert model.silent(1.5), "a cancelled stream stops and its call is not answered"

        again = dict(chat, id="call_next", args={**chat["args"], "messages": [
            {"role": "user", "content": TASK["task"]}, {"role": "assistant", "content": "first"},
            {"role": "user", "content": "again"}]})
        traffic.to_worker("next model", again)
        model.send(again)
        answer, items = model.reply("call_next")
        for item in items:
            traffic.from_worker("next model delta", item)
        traffic.from_worker("next model", answer)
        assert answer["value"]["text"].startswith("Treat an empty name"), answer
    finally:
        assert model.close() == 0
    assert traffic.problems == [], traffic.problems
    assert traffic.unanswered() == []


# ---------------------------------------------------------------------------------------------------------------
# 3. A run over stdio: the runtime starts the Ruby workers; a JSON Lines host written here drives it


class StdioHost:
    """A minimal host of sections 8 and 10 on the runtime's pipe; checks every line the runtime sends."""

    def __init__(self, pipe: Pipe, schemas: Schemas):
        self.pipe = pipe
        self.schemas = schemas
        self.problems: list[str] = []
        self.sent: dict[str, str] = {}
        self.counter = 0

    def check(self, message: dict) -> None:
        if message.get("op") == "event":
            definition = "EventNotification"
            for error in self.schemas.errors(message["event"], EVENTS, "Event"):
                self.problems.append(f"event {message['event'].get('type')}: Event: {error}")
        elif message.get("op") == "end":
            definition = "EndNotification"
        elif "error" in message:
            definition = None
            for error in self.schemas.errors(message, COMMON, "ErrorReply"):
                self.problems.append(f"{message.get('id')}: ErrorReply: {error}")
        else:
            op = self.sent.get(message.get("id"))
            definition = {"hello": "HostHelloReply"}.get(op, f"{(op or 'unknown').capitalize()}Reply")
        if definition:
            for error in self.schemas.errors(message, HOST, definition):
                self.problems.append(f"{message.get('id') or message.get('op')}: {definition}: {error}")

    def request(self, op: str, params: dict, timeout: float = 30.0) -> dict:
        self.counter += 1
        ident = f"h{self.counter}"
        self.sent[ident] = op
        message = {"v": 1, "id": ident, "op": op, "params": params}
        definition = {"hello": "HostHelloRequest"}.get(op, f"{op.capitalize()}Request")
        for error in self.schemas.errors(message, HOST, definition):
            self.problems.append(f"the test's own {op}: {error}")
        self.pipe.send(message)
        reply, _ = self.pipe.reply(ident, timeout)
        self.check(reply)
        return reply

    def follow(self, run: str, decision: str, timeout: float = 60.0) -> list[dict]:
        """Subscribes, answers every approval with `decision`, returns the events up to the subscription's end."""
        sub = self.request("subscribe", {"run": run, "after": 0})["result"]["sub"]
        events = []
        deadline = time.monotonic() + timeout
        while True:
            if self.pipe.held:
                message = self.pipe.held.pop(0)
            else:
                message = self.pipe.next(max(deadline - time.monotonic(), 0.01))
            if "op" not in message:
                self.check(message)
                continue
            self.check(message)
            if message.get("sub") != sub:
                continue
            if message["op"] == "end":
                return events
            event = message["event"]
            events.append(event)
            if event["type"] == "approval.requested":
                self.request("resolve", {"run": run, "request": event["id"],
                                         "response": {"decision": decision, "reason": "decided by test_raw"}})

    def artifact(self, run: str, ref: str, limit: int) -> bytes:
        """Reads an artifact in chunks of `limit` bytes; checks the joined bytes against the descriptor."""
        data, offset = b"", 0
        while True:
            result = self.request("artifact", {"run": run, "ref": ref, "offset": offset, "limit": limit})["result"]
            chunk = result["content"].encode() if result["encoding"] == "utf8" else base64.b64decode(result["content"])
            assert result["offset"] == offset and result["next"] == offset + len(chunk), result
            data += chunk
            offset = result["next"]
            if result["eof"]:
                assert len(data) == result["artifact"]["bytes"] and sha256(data) == result["artifact"]["digest"]
                return data


def test_stdio_run_with_ruby_workers(schemas, runtime_bin, tmp_path):
    project = make_project(tmp_path)
    script = tmp_path / "turns.json"
    script.write_text(json.dumps(turns()))
    logs = tmp_path / "logs"
    logs.mkdir()

    def worker(name: str, *extra: str) -> dict:
        return {"command": [sys.executable, "-I", str(PIPE_TAP), str(logs / f"{name}.log"), "--",
                            RUBY, str(RUBY_DIR / f"{name}.rb"), *extra, "--stdio"]}

    config = run_config({"ruby-controller": worker("controller"), "ruby-tools": worker("tool"),
                         "ruby-model": worker("model", "--script", str(script))})
    task = {"input": TASK, "workspace": {"kind": "disposable", "root": str(project),
                                         "grants": ["fs.read", "fs.write", "exec"]}}
    pipe = Pipe([runtime_bin, "--store", "memory", "--state-dir", str(tmp_path / "state"), "--log"])
    host = StdioHost(pipe, schemas)
    try:
        hello = host.request("hello", {"protocol": {"min": 1, "max": 1}, "host": {"name": "test_raw", "version": "1"},
                                       "capabilities": ["model", "tool", "finish", "fail", "emit", "verify"]})
        assert hello["result"]["protocol"] == 1

        started = host.request("start", {"run": "stdio-allow", "task": task, "config": config})
        assert started["result"]["run"] == "stdio-allow", started
        events = host.follow("stdio-allow", "allow")
        result = host.request("result", {"run": "stdio-allow"})["result"]

        assert result["status"] == "completed", result
        assert result["output"] == {"file": "greet.rb", "sha256": sha256(FIX_2.encode()), "attempts": 2,
                                    "test": "test_greet.rb: exit 0; 3 of 3 checks passed"}
        assert [e["passed"] for e in result["evidence"]] == [True]
        assert result["evidence"][0]["revision"] == result["diffs"][0]["revision"], "evidence of the candidate"
        assert result["diffs"][0]["files"] == [{"path": "greet.rb", "change": "modified"}]
        whole = host.artifact("stdio-allow", result["diffs"][0]["ref"], 1048576)
        for limit in (1, 7, 61):
            assert host.artifact("stdio-allow", result["diffs"][0]["ref"], limit) == whole
        diff = whole.decode()
        assert '+  name = "world" if name.nil? || name.empty?' in diff and '-  "Hello, " + name + "!"' in diff
        assert "+# Greets someone (grüßt jemanden) \U0001F44B." in diff
        assert (project / "greet.rb").read_text() == GREET, "a disposable workspace leaves the project alone"

        types = [event["type"] for event in events]
        assert types.count("approval.requested") == 2 and types.count("approval.resolved") == 2
        assert [e.get("paths") for e in events if e["type"] == "approval.requested"] == [["greet.rb"]] * 2
        assert [e["data"] for e in events if e["type"] == "custom"] == [{"attempt": 1, "passed": False},
                                                                         {"attempt": 2, "passed": True}]
        assert "model.delta" in types and "tool.progress" in types, "worker stream items reach the host"
        assert types[-1] == "run.completed"
        assert result["usage"]["input_tokens"] > 0 and result["usage"]["steps"] == 8

        host.request("start", {"run": "stdio-deny", "task": task, "config": config})
        events = host.follow("stdio-deny", "deny")
        failed = host.request("result", {"run": "stdio-deny"})["result"]
        assert failed["status"] == "failed" and failed["error"]["code"] == "blocked"
        assert failed["error"]["data"]["cause"]["code"] == "denied"
        assert [e["type"] for e in events][-1] == "run.failed"

        # An application-defined code of a tool reaches the controller unchanged (section 4.4).
        big = tmp_path / "big"
        big.mkdir()
        (big / "greet.rb").write_bytes(b"# " + b"x" * (1024 * 1024 + 1) + b"\n")
        host.request("start", {"run": "stdio-big", "config": config,
                               "task": dict(task, workspace=dict(task["workspace"], root=str(big)))})
        host.follow("stdio-big", "deny")
        too_big = host.request("result", {"run": "stdio-big"})["result"]
        assert too_big["status"] == "failed" and too_big["error"]["data"]["cause"]["code"] == "x_file_too_large"
    finally:
        code = pipe.close(timeout=30)
    assert code == 0, bytes(pipe.stderr).decode(errors="replace")[-3000:]
    assert host.problems == [], host.problems

    traffic = WorkerTraffic(schemas)
    lines = {name: check_pipe_log(logs / f"{name}.log", traffic) for name in ("controller", "tool", "model")}
    assert traffic.problems == [], traffic.problems
    assert traffic.unanswered() == []
    assert all(count > 3 for count in lines.values()), lines
    assert traffic.counts["< decide"] == 8 + 4 + 2 and traffic.counts["< invoke"] == 7 + 2, traffic.counts
    assert traffic.counts["< error invoke"] == 1, traffic.counts
    assert traffic.counts["< delta invoke"] >= 4, traffic.counts


# ---------------------------------------------------------------------------------------------------------------
# 4. The same over HTTP: remote Ruby workers and host.sh, through a recording proxy


class RecordingProxy:
    """A reverse proxy in front of the runtime's HTTP endpoint that records every exchange.

    It records method, target, body and status of requests and answers, and which known principal a request
    authenticated as, but never the Authorization header itself.
    """

    def __init__(self, upstream: str, tokens: dict[str, str]):
        self.upstream = upstream
        self.tokens = tokens
        self.records: list[dict] = []
        self.lock = threading.Lock()
        proxy = self

        class Handler(http.server.BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, *args):  # quiet
                pass

            def _forward(self):
                length = self.headers.get("Content-Length")
                if self.headers.get("Transfer-Encoding"):
                    body = b""
                    while True:
                        size = int(self.rfile.readline().split(b";")[0], 16)
                        chunk = self.rfile.read(size + 2)[:-2] if size else b""
                        if not size:
                            self.rfile.readline()
                            break
                        body += chunk
                else:
                    body = self.rfile.read(int(length)) if length else b""
                auth = self.headers.get("Authorization")
                who = next((name for name, token in proxy.tokens.items() if auth == f"Bearer {token}"), auth and "?")
                headers = {k: v for k, v in self.headers.items()
                           if k.lower() not in ("host", "connection", "keep-alive", "transfer-encoding",
                                                "content-length")}
                host, port = proxy.upstream.split(":")
                connection = http.client.HTTPConnection(host, int(port), timeout=120)
                try:
                    connection.request(self.command, self.path, body=body if (body or length) else None,
                                       headers=headers)
                    response = connection.getresponse()
                    answer = response.read()
                    answer_headers = [(k, v) for k, v in response.getheaders()
                                      if k.lower() not in ("transfer-encoding", "connection", "content-length")]
                    status = response.status
                finally:
                    connection.close()
                with proxy.lock:
                    proxy.records.append({"method": self.command, "target": self.path, "who": who,
                                          "body": body, "had_length": length is not None, "status": status,
                                          "headers": {k.lower(): v for k, v in answer_headers}, "answer": answer})
                try:
                    self.send_response(status)
                    for key, value in answer_headers:
                        self.send_header(key, value)
                    self.send_header("Content-Length", str(len(answer)))
                    self.end_headers()
                    self.wfile.write(answer)
                except (BrokenPipeError, ConnectionResetError):
                    # A worker stopped while its lease poll waited; the runtime's late answer has no reader.
                    with proxy.lock:
                        proxy.records[-1]["undelivered"] = True

            do_GET = do_POST = _forward

        self.server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.server.daemon_threads = True
        self.url = f"http://127.0.0.1:{self.server.server_address[1]}"
        threading.Thread(target=self.server.serve_forever, daemon=True).start()

    def close(self):
        self.server.shutdown()
        self.server.server_close()


def check_http(records: list[dict], schemas: Schemas, traffic: WorkerTraffic) -> tuple[list[str], dict]:
    """Checks every recorded exchange against the bodies sections 11.4 and 11.6 name."""
    problems: list[str] = []
    counts: dict[str, int] = {}
    leases: dict[str, dict] = {}

    def check(where, instance, file, definition):
        for error in schemas.errors(instance, file, definition):
            problems.append(f"{where}: {definition}: {error}")

    for number, record in enumerate(records):
        target = record["target"].split("?")[0]
        parts = target.strip("/").split("/")
        where = f"#{number} {record['method']} {target} {record['status']}"
        body = None
        if record["body"]:
            try:
                body = strict_loads(record["body"])
            except Malformed as error:
                problems.append(f"{where}: request body is not JSON: {error}")
                continue
        answer = None
        if record["status"] != 204:
            if not record["headers"].get("content-type", "").startswith("application/json"):
                problems.append(f"{where}: answer is not application/json")
                continue
            answer = strict_loads(record["answer"])
        elif record["answer"]:
            problems.append(f"{where}: a 204 with a body")
        if record["status"] >= 400:
            check(where, answer, COMMON, "ErrorBody")
        if parts[:2] == ["v1", "workers"]:
            kind = parts[-1] if len(parts) in (4, 6) else "?"
            counts[kind] = counts.get(kind, 0) + 1
            if record["who"] != "workers":
                problems.append(f"{where}: sent as {record['who']}")
            if kind == "hello":
                check(where, body, ADAPTER, "WorkerAnnouncement")
                traffic.provides(where, body.get("provides", {}))
                if record["status"] == 200:
                    check(f"{where} answer", answer, HOST, "HostHelloResult")
            elif kind == "lease":
                if body is not None:
                    check(where, body, ADAPTER, "LeaseParams")
                if record["status"] == 200:
                    check(f"{where} answer", answer, ADAPTER, "Lease")
                    leases[answer["lease"]] = answer["request"]
                    traffic.to_worker(where, answer["request"])
            elif kind in ("delta", "renew", "reply"):
                lease = leases.get(parts[4])
                if lease is None:
                    problems.append(f"{where}: lease {parts[4]} was never granted")
                    continue
                if kind == "renew":
                    if body is not None:
                        check(where, body, COMMON, "Empty")
                    if record["status"] == 200:
                        check(f"{where} answer", answer, ADAPTER, "LeaseRenewal")
                else:
                    if body.get("id") != lease["id"]:
                        problems.append(f"{where}: id {body.get('id')} for a lease of {lease['id']}")
                    traffic.from_worker(where, body)
                    if record["status"] == 200:
                        check(f"{where} answer", answer, COMMON, "Empty")
                    else:
                        problems.append(f"{where}: refused: {answer}")
            else:
                problems.append(f"{where}: unknown worker route")
        elif parts[:2] == ["v1", "runs"]:
            kind = "start" if len(parts) == 2 else parts[3] if len(parts) > 3 else "?"
            counts[kind] = counts.get(kind, 0) + 1
            if record["who"] != "host":
                problems.append(f"{where}: sent as {record['who']}")
            if kind == "start":
                check(where, body, HOST, "StartParams")
                if record["status"] == 200:
                    check(f"{where} answer", answer, HOST, "StartResult")
            elif kind == "events":
                check(f"{where} answer", answer, HOST, "EventsResult")
                for event in answer.get("events", []):
                    check(f"{where} event {event.get('type')}", event, EVENTS, "Event")
            elif kind == "requests":
                check(where, body, HOST, "ResolveBody")
                if record["status"] == 200:
                    check(f"{where} answer", answer, HOST, "ResolveResult")
            elif kind == "result":
                check(f"{where} answer", answer, HOST, "ResultResult")
            elif kind == "artifacts":
                check(f"{where} answer", answer, HOST, "ArtifactResult")
            else:
                problems.append(f"{where}: unexpected host route")
        else:
            problems.append(f"{where}: unexpected route")
    return problems, counts


class TokenWatch:
    """Looks for the tokens in every process's command line, and in the environment of curl and jq."""

    def __init__(self, tokens: list[str], environ_of_all: bool):
        self.tokens = [token.encode() for token in tokens]
        self.environ_of_all = environ_of_all
        self.hits: list[str] = []
        self.scans = 0
        self.done = threading.Event()
        self.thread = threading.Thread(target=self._run, daemon=True)
        self.thread.start()

    def _read(self, path: str) -> bytes:
        try:
            with open(path, "rb") as handle:
                return handle.read()
        except OSError:
            return b""

    def _run(self):
        own = str(os.getpid())
        while not self.done.is_set():
            for pid in os.listdir("/proc"):
                if not pid.isdigit() or pid == own:
                    continue
                comm = self._read(f"/proc/{pid}/comm").strip().decode(errors="replace")
                places = [("cmdline", self._read(f"/proc/{pid}/cmdline"))]
                if self.environ_of_all or comm in ("curl", "jq"):
                    places.append(("environ", self._read(f"/proc/{pid}/environ")))
                for place, data in places:
                    if any(token in data for token in self.tokens):
                        self.hits.append(f"{comm} ({pid}) {place}")
            self.scans += 1
            time.sleep(0.01)

    def stop(self) -> list[str]:
        self.done.set()
        self.thread.join(timeout=10)
        return self.hits


def wait_for(predicate, timeout: float, what: str):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        value = predicate()
        if value:
            return value
        time.sleep(0.05)
    raise AssertionError(f"timed out waiting for {what}")


def test_http_run_with_remote_ruby_workers_and_host_sh(schemas, runtime_bin, tmp_path):
    assert shutil.which("jq"), "host.sh needs jq"
    project = make_project(tmp_path)
    script = tmp_path / "turns.json"
    script.write_text(json.dumps(turns(delay_ms=2500)))
    tokens = {"host": secrets.token_urlsafe(32), "workers": secrets.token_urlsafe(32)}
    host_token = write_secret(tmp_path / "host.token", tokens["host"])
    worker_token = write_secret(tmp_path / "workers.token", tokens["workers"])
    address = tmp_path / "address"
    settings = tmp_path / "settings.json"
    settings.write_text(json.dumps({
        "store": "memory",
        "state_dir": str(tmp_path / "state"),
        "http": {
            "listen": "127.0.0.1:0",
            "address_file": str(address),
            "lease_ms": 2000,  # short, so that the model's 2.5 s turn has to renew its lease
            "principals": {
                "raw-host": {"tokens": [{"file": str(host_token)}], "host": True},
                "raw-workers": {"tokens": [{"file": str(worker_token)}],
                                "workers": ["ruby-controller", "ruby-tools", "ruby-model"]},
            },
        },
    }))
    logs = {name: tmp_path / f"{name}.err" for name in ("runtime", "ruby-controller", "ruby-tools", "ruby-model")}
    runtime = proxy = None
    workers: list[subprocess.Popen] = []
    try:
        runtime = subprocess.Popen([runtime_bin, "--settings", str(settings), "--log"], stdin=subprocess.DEVNULL,
                                   stdout=subprocess.DEVNULL, stderr=logs["runtime"].open("wb"))
        upstream = wait_for(lambda: address.exists() and address.read_text().strip(), 30, "the address file")
        proxy = RecordingProxy(upstream, tokens)
        for name, file, extra in [("ruby-controller", "controller", []), ("ruby-tools", "tool", []),
                                  ("ruby-model", "model", ["--script", str(script)])]:
            workers.append(subprocess.Popen(
                [RUBY, str(RUBY_DIR / f"{file}.rb"), *extra, "--http", proxy.url, "--worker", name,
                 "--token-file", str(worker_token)],
                stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=logs[name].open("wb")))
        for name in ("ruby-controller", "ruby-tools", "ruby-model"):
            wait_for(lambda: b"announced as" in logs[name].read_bytes(), 30, f"{name} to announce")

        start = tmp_path / "start.json"
        start.write_text(json.dumps({
            "task": {"input": TASK, "workspace": {"kind": "disposable", "root": str(project),
                                                  "grants": ["fs.read", "fs.write", "exec"]}},
            "config": run_config({name: {"kind": "remote"} for name in ("ruby-controller", "ruby-tools",
                                                                         "ruby-model")}),
        }))

        def host_sh(run: str, decision: str, env: dict, watch_environ: bool):
            events, diff = tmp_path / f"{run}.events", tmp_path / f"{run}.diff"
            watch = TokenWatch(list(tokens.values()), environ_of_all=watch_environ)
            try:
                done = subprocess.run(["sh", str(HOST_SH), "--url", proxy.url, "--start", str(start), "--run", run,
                                       "--decision", decision, "--events-out", str(events), "--diff-out", str(diff),
                                       "--chunk-bytes", "7"],
                                      env=env, capture_output=True, timeout=120)
            finally:
                hits = watch.stop()
            assert hits == [], f"a token was visible: {hits}"
            assert watch.scans > 3
            return done, events, diff

        base_env = {k: v for k, v in os.environ.items() if not k.startswith("REINS_")}
        allowed, events, diff = host_sh("http-allow", "allow", dict(base_env, REINS_TOKEN_FILE=str(host_token)),
                                        watch_environ=True)
        assert allowed.returncode == 0, allowed.stderr.decode(errors="replace")
        result = json.loads(allowed.stdout)
        assert result["status"] == "completed" and result["output"]["attempts"] == 2
        assert result["output"]["sha256"] == sha256(FIX_2.encode())
        assert result["evidence"][0]["revision"] == result["diffs"][0]["revision"]
        assert diff.read_bytes() and sha256(diff.read_bytes()) == result["diffs"][0]["digest"]
        assert '+  name = "world" if name.nil? || name.empty?' in diff.read_text(encoding="utf-8")
        types = [json.loads(line)["type"] for line in events.read_text().splitlines()]
        assert types.count("approval.resolved") == 2 and types[-1] == "run.completed"
        assert (project / "greet.rb").read_text() == GREET

        again, _, _ = host_sh("http-allow", "allow", dict(base_env, REINS_TOKEN_FILE=str(host_token)),
                              watch_environ=True)
        assert again.returncode == 0 and json_equal(json.loads(again.stdout), result), "start can be repeated"

        # The variable REINS_TOKEN instead of a file: neither curl nor jq inherits it.
        denied, events, _ = host_sh("http-deny", "deny", dict(base_env, REINS_TOKEN=tokens["host"]),
                                    watch_environ=False)
        assert denied.returncode == 1, denied.stderr.decode(errors="replace")
        failure = json.loads(denied.stdout)
        assert failure["status"] == "failed" and failure["error"]["code"] == "blocked"
        assert json.loads(events.read_text().splitlines()[-1])["type"] == "run.failed"
    finally:
        codes = [stop(worker) for worker in workers]
        runtime_code = stop(runtime)
        if proxy:
            proxy.close()
    assert codes == [0, 0, 0], {name: logs[name].read_text() for name in logs}
    assert runtime_code == 0, logs["runtime"].read_text()

    traffic = WorkerTraffic(schemas)
    problems, counts = check_http(proxy.records, schemas, traffic)
    assert problems == [], problems
    assert traffic.problems == [], traffic.problems
    assert traffic.unanswered() == [], traffic.unanswered()
    assert counts["hello"] == 3 and counts["renew"] >= 2 and counts["delta"] >= 4, counts
    assert traffic.counts["< decide"] == 8 + 4 and traffic.counts["< invoke"] == 7 + 2, traffic.counts
    assert traffic.counts["< delta invoke"] >= 4, traffic.counts
    assert all(record["status"] in (200, 204, 409) for record in proxy.records), \
        [(r["target"], r["status"]) for r in proxy.records if r["status"] not in (200, 204, 409)]

    everything = b"".join(record["body"] + record["answer"] + record["target"].encode() for record in proxy.records)
    everything += b"".join(path.read_bytes() for path in logs.values())
    everything += allowed.stdout + allowed.stderr + denied.stdout + denied.stderr
    for token in tokens.values():
        assert token.encode() not in everything, "a token was written somewhere"


def test_host_sh_refuses_tokens_on_the_command_line_and_reports_transport_failures(tmp_path):
    env = {k: v for k, v in os.environ.items() if not k.startswith("REINS_")}
    start = tmp_path / "start.json"
    start.write_text("{}")
    argv = ["sh", str(HOST_SH), "--url", "http://127.0.0.1:9", "--start", str(start)]
    token = secrets.token_urlsafe(32)

    on_argv = subprocess.run(argv + ["--token", token], env=env, capture_output=True, timeout=30)
    assert on_argv.returncode == 2 and token.encode() not in on_argv.stderr
    missing = subprocess.run(argv, env=env, capture_output=True, timeout=30)
    assert missing.returncode == 2 and b"REINS_TOKEN" in missing.stderr
    short = subprocess.run(argv, env=dict(env, REINS_TOKEN="too-short"), capture_output=True, timeout=30)
    assert short.returncode == 2
    if shutil.which("jq"):
        # Port 9 (discard) on loopback: nothing listens there in a test environment, so curl fails to connect.
        refused = subprocess.run(argv + ["--attempts", "2"], env=dict(env, REINS_TOKEN=token), capture_output=True,
                                 timeout=120)
        assert refused.returncode == 4, refused.stderr.decode(errors="replace")
        assert token.encode() not in refused.stderr + refused.stdout
