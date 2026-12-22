"""The Python runner of the compatibility suite (conformance/README.md).

It plays each scenario of ``conformance/scenarios`` through the public API of the ``reins`` package:
``reins.aio.connect`` for transport ``runtime``, ``reins.aio.attach`` over a socket pair for transport
``fake`` (the other end plays the scenario's transcript), and a plain subprocess for transport ``raw``. What
the scenario's host serves is served with the binding's own handler types (controllers, ``reins.Tool``,
model providers and policies), and every handler records what it saw for the ``calls`` steps.

Over HTTP (``run_scenario(..., http=True)``) the runtime serves its HTTP endpoint only, with the runner's
principals (tests/http_runtime.py); the host is a client of ``reins.aio.connect_http`` that serves the
host's controllers, tools and models as the remote worker ``conformance-host``, steps that name another
``principal`` go through clients of their own, and the scenario's ``remote_workers`` are processes that
serve over the endpoint (conformance/README.md, "Transports").
"""

from __future__ import annotations

import asyncio
import atexit
import base64
import json
import os
import socket
import subprocess
import sys
import tempfile
import time
import shutil
from pathlib import Path
from typing import Any, Callable

import reins
from reins import aio

from http_runtime import HttpRuntime, Principal, new_token
from conformance_patterns import (
    NO_SOURCE,
    ScenarioError,
    as_int,
    check,
    equal,
    expand,
    pointer,
    short,
)

DEFAULT_TIMEOUT = 10.0
#: Bounds every host operation.
CALL_TIMEOUT = 30.0
#: Lines of 16 MiB and more pass through the raw and fake streams.
STREAM_LIMIT = 1 << 26

FINAL = ("completed", "failed", "cancelled")

#: The remote worker name the host announces over HTTP.
HOST_WORKER = "conformance-host"
#: What the host offers in hello when the scenario's host lists no capabilities: all of version 1 up to deadline
#: (conformance/README.md, "The host"), without run_info and the host capabilities of revision 1.4.
DEFAULT_CAPABILITIES = [
    "model", "tool", "finish", "fail", "input", "checkpoint", "signal", "emit", "children", "verify", "workspaces",
    "budget", "deadline",
]
#: The kinds of items a host provides (protocol section 8.15).
KINDS = ("controllers", "tools", "models", "policies", "context_builders", "observers")
#: The endpoint's principals other than the host, by the scenario's name for them ("unknown" has none: its
#: token is in no settings).
PRINCIPALS = {
    "restricted": "conformance-restricted",
    "limited": "conformance-limited",
    "tenant": "conformance-tenant",
    "unknown": "",
}


def timeout_of(step: dict[str, Any]) -> float:
    if "timeout_ms" in step:
        return as_int(step["timeout_ms"], "timeout_ms") / 1000.0
    return DEFAULT_TIMEOUT


def known_failure(doc: dict[str, Any], runner: str) -> bool:
    """Whether the scenario is marked expected_failure for the runner."""
    known = doc.get("expected_failure")
    if not isinstance(known, dict):
        return False
    runners = known.get("runners")
    return runners is None or runner in runners


REPO = Path(__file__).resolve().parents[3]

#: The longest the build of the Go test workers may take.
GO_BUILD_TIMEOUT = 600.0
#: The longest a ``hold`` reply waits for its ``release`` (or a cancellation) before it gives up with
#: ``deadline_exceeded``: a bound, so that a scenario that never releases it leaves no handler behind for long.
HOLD_LIMIT = 120.0

_gobin_lock: asyncio.Lock | None = None
_gobin: tuple[str | None, str | None] | None = None  # (the directory, what went wrong)


async def go_test_workers() -> str:
    """The directory of the Go test workers (``controller``, ``texttool`` and ``remote``), built once per runner
    process with ``go -C {repo}/bindings/go build -o <dir>/ ./worker/internal/testworkers/...`` by the ``go``
    on PATH, into a temporary directory removed when the process exits. A build that fails fails every scenario
    that names ``{gobin}``, with what ``go`` said."""
    global _gobin_lock, _gobin
    if _gobin_lock is None:
        _gobin_lock = asyncio.Lock()
    async with _gobin_lock:
        if _gobin is None:
            _gobin = await asyncio.to_thread(_build_go_test_workers)
    directory, problem = _gobin
    if directory is None:
        raise Problem(problem or "{gobin}: the Go test workers were not built")
    return directory


def _build_go_test_workers() -> tuple[str | None, str | None]:
    go = shutil.which("go")
    if go is None:
        return None, "the scenario needs a Go toolchain for {gobin}, and there is no go on PATH"
    directory = tempfile.mkdtemp(prefix="reins-conformance-gobin-")
    atexit.register(shutil.rmtree, directory, True)
    try:
        # A trailing separator makes -o a directory for every package of the pattern.
        built = subprocess.run(
            [go, "-C", str(REPO / "bindings" / "go"), "build", "-o", directory + os.sep, "./worker/internal/testworkers/..."],
            stdin=subprocess.DEVNULL, capture_output=True, timeout=GO_BUILD_TIMEOUT,
        )
    except (OSError, subprocess.TimeoutExpired) as exc:
        return None, f"{{gobin}}: running go: {exc}"
    if built.returncode != 0:
        said = built.stderr.decode("utf-8", "replace").strip()
        return None, f"{{gobin}}: go build of the Go test workers failed (status {built.returncode}): {said}"
    return directory, None


def placeholders(doc: dict[str, Any], tmp: str, gobin: str | None = None) -> dict[str, str]:
    """The values of the placeholders a scenario uses: ``{tmp}`` (the scenario directory), ``{repo}`` (the
    repository's root), the interpreters ``{python}`` (the one running this runner) and ``{node}`` (found
    on PATH only when the scenario names it), and ``{gobin}`` (the Go test workers, :func:`go_test_workers`)."""
    values = {"{tmp}": tmp, "{repo}": str(REPO), "{python}": sys.executable}
    text = json.dumps(doc)
    if "{node}" in text:
        node = shutil.which("node")
        if node is None:
            raise Problem("the scenario needs a Node.js 22.18 or later for {node}, and there is no node on PATH")
        values["{node}"] = os.path.abspath(node)
    if "{gobin}" in text:
        if gobin is None:
            raise Problem("the scenario names {gobin}, and the Go test workers were not built")
        values["{gobin}"] = gobin
    return values


def missing_programs(doc: Any, values: dict[str, str]) -> list[str]:
    """The programs and scripts that the scenario's worker commands name (``config.workers`` and
    ``remote_workers``) and that do not exist: an absolute executable, and every argument in the repository or in
    ``{gobin}``, sorted."""
    roots = [values["{repo}"]] + ([values["{gobin}"]] if "{gobin}" in values else [])
    missing: set[str] = set()

    def walk(value: Any) -> None:
        if isinstance(value, dict):
            command = value.get("command")
            if isinstance(command, list) and command and all(isinstance(item, str) for item in command):
                for index, item in enumerate(command):
                    named = os.path.isabs(item) and (index == 0 or any(item.startswith(root + os.sep) for root in roots))
                    # Windows: the runtime finds a program named without its ``.exe`` too.
                    if named and not os.path.exists(item) and not (os.name == "nt" and os.path.exists(item + ".exe")):
                        missing.add(item)
            for member in value.values():
                walk(member)
        elif isinstance(value, list):
            for member in value:
                walk(member)

    walk(doc.get("steps", []))
    walk(doc.get("remote_workers", {}))
    return sorted(missing)


def substitute(value: Any, values: dict[str, str]) -> Any:
    """Replace the placeholders in every string value."""
    if isinstance(value, str):
        for placeholder, replacement in values.items():
            value = value.replace(placeholder, replacement)
        return value
    if isinstance(value, list):
        return [substitute(item, values) for item in value]
    if isinstance(value, dict):
        return {key: substitute(item, values) for key, item in value.items()}
    return value


def wire(value: Any) -> Any:
    """A binding object (a record, an event, an error) in its wire form, as a JSON tree."""
    to_json = getattr(value, "to_json", None)
    tree = to_json() if callable(to_json) else value
    return json.loads(json.dumps(tree, ensure_ascii=False))


class Problem(Exception):
    """What the runner could not do (not a protocol error)."""


# --- the host ------------------------------------------------------------------------------------------------


class Record:
    def __init__(self, kind: str) -> None:
        self.kind = kind
        self.invoked = 0
        self.cancelled = 0
        self.requests: list[Any] = []

    def view(self) -> dict[str, Any]:
        view = {"invoked": self.invoked, "cancelled": self.cancelled, "requests": list(self.requests)}
        if self.kind == "observer":
            # The events of all the observer's batches in arrival order, however the runtime cut them.
            view["events"] = [event for request in self.requests for event in request.get("events", [])]
        return view


class Served:
    """A served handler with what it declares: a controller's ``capabilities`` or a model's ``features`` (revision
    1.4), which the binding provides after hello."""

    def __init__(self, handler: Callable[..., Any], **declared: Any):
        self.handler = handler
        for name, value in declared.items():
            setattr(self, name, value)

    def decide(self, call: Any) -> Any:
        return self.handler(call)

    def call(self, call: Any, delta: Any) -> Any:
        return self.handler(call, delta)


class Host:
    """Serves what a scenario's ``host`` describes and records what each handler saw for the whole
    scenario, across restarts."""

    def __init__(self, spec: dict[str, Any] | None):
        self.spec = spec or {}
        self.records: dict[tuple[str, str], Record] = {}
        self.problems: list[str] = []
        self._changed = asyncio.Event()
        #: The holds a ``release`` step named, kept across restarts.
        self.released: set[str] = set()

    def problem(self, text: str) -> None:
        self.problems.append(text)

    def first_problem(self) -> str | None:
        return self.problems[0] if self.problems else None

    def _record(self, kind: str, name: str) -> Record:
        return self.records.setdefault((kind, name), Record(kind))

    def _notify(self) -> None:
        self._changed.set()
        self._changed = asyncio.Event()

    def invoked(self, kind: str, name: str, request: Any) -> int:
        record = self._record(kind, name)
        record.invoked += 1
        record.requests.append(request)
        self._notify()
        return record.invoked - 1

    def count_cancel(self, kind: str, name: str) -> None:
        self._record(kind, name).cancelled += 1
        self._notify()

    def release(self, hold: str) -> None:
        """The step ``release``: every reply waiting on ``hold`` goes, and every later one at once."""
        self.released.add(hold)
        self._notify()

    async def hold(self, hold: str) -> bool:
        """Wait until ``hold`` is released (True), or for :data:`HOLD_LIMIT` (False). A cancellation of the
        handler ends the wait with :class:`asyncio.CancelledError`."""
        deadline = time.monotonic() + HOLD_LIMIT
        while hold not in self.released:
            changed = self._changed
            left = deadline - time.monotonic()
            if left <= 0:
                return False
            try:
                await asyncio.wait_for(changed.wait(), left)
            except (asyncio.TimeoutError, TimeoutError):
                pass
        return True

    def view(self, kind: str, name: str) -> dict[str, Any]:
        return wire(self._record(kind, name).view())

    async def wait(self, kind: str, name: str, expect: Any, timeout: float) -> Any:
        deadline = time.monotonic() + timeout
        while True:
            changed = self._changed
            view = self.view(kind, name)
            problem = check(expect, view)
            if problem is None:
                return view
            left = deadline - time.monotonic()
            if left <= 0:
                raise Problem(f"the {kind} {name} did not reach the expected calls within {timeout}s: {problem}")
            try:
                await asyncio.wait_for(changed.wait(), left)
            except (asyncio.TimeoutError, TimeoutError):
                pass

    def section(self, name: str) -> dict[str, Any]:
        section = self.spec.get(name)
        return section if isinstance(section, dict) else {}

    def options(self) -> dict[str, Any]:
        """The keyword arguments of ``aio.connect``, ``aio.attach`` and ``aio.connect_http`` that serve the host."""
        options: dict[str, Any] = {}
        capabilities = self.spec.get("capabilities")
        options["capabilities"] = list(capabilities) if isinstance(capabilities, list) else list(DEFAULT_CAPABILITIES)
        controllers = self.section("controllers")
        if controllers:
            served_controllers: dict[str, Any] = {}
            for name in sorted(controllers):
                decide = self._controller(name, controllers[name])
                declared = controllers[name].get("capabilities")
                served_controllers[name] = Served(decide, capabilities=list(declared)) if isinstance(declared, list) else decide
            options["controllers"] = served_controllers
        tools = self.section("tools")
        if tools:
            served = []
            for name in sorted(tools):
                spec = tools[name]
                tool_spec = reins.ToolSpec(
                    name=name,
                    description=str(spec.get("description", "")),
                    input_schema=spec["input_schema"],
                    output_schema=spec.get("output_schema"),
                    effects=list(spec.get("effects", [])),
                    idempotent=bool(spec.get("idempotent", False)),
                    isolation=spec.get("isolation"),
                )
                served.append(reins.Tool(tool_spec, self._tool(name, spec)))
            options["tools"] = served
        models = self.section("models")
        if models:
            served_models: dict[str, Any] = {}
            for name in sorted(models):
                generate = self._model(name, models[name])
                features = models[name].get("features")
                served_models[name] = Served(generate, features=list(features)) if isinstance(features, list) else generate
            options["models"] = served_models
        policies = self.section("policies")
        if policies:
            options["policies"] = {name: self._policy(name, policies[name]) for name in sorted(policies)}
        builders = self.section("context_builders")
        if builders:
            options["context_builders"] = {name: self._context_builder(name, builders[name]) for name in sorted(builders)}
        observers = self.section("observers")
        if observers:
            options["observers"] = {name: self._observer(name, observers[name]) for name in sorted(observers)}
        deferred = self.section("deferred")
        if deferred:
            options["deferred"] = {kind: list(names) for kind, names in deferred.items() if kind in KINDS}
        return options

    def _controller(self, name: str, spec: dict[str, Any]) -> Callable[[reins.DecideCall], Any]:
        decisions = spec.get("decisions", [])

        async def decide(call: reins.DecideCall) -> reins.Decision:
            request = wire(call)
            request.pop("v", None)
            request.pop("op", None)
            self.invoked("controller", name, request)
            state = request.get("state") if isinstance(request.get("state"), dict) else {}
            step = state.get("step", 0)
            if not isinstance(step, int) or isinstance(step, bool) or step < 0 or step >= len(decisions):
                self.problem(f"the controller {name} has no decision {short(step)}; the request was {short(request)}")
                raise reins.Error(reins.Code.INTERNAL, f"the scenario has no decision {short(step)}")
            decision = decisions[step]
            if "expect" in decision:
                problem = check(decision["expect"], request)
                if problem is not None:
                    self.problem(f"decide request {step} of {name} does not match: {problem}")
                    raise reins.Error(reins.Code.INTERNAL, f"unexpected decide request: {problem}")
            if "error" in decision:
                raise reins.Error.from_json(decision["error"])
            next_state = {"step": step + 1}
            next_state.update(decision.get("state", {}))
            try:
                action = reins.Action.from_json(expand(decision["action"], {}, request))
                action.to_json()
                emit = [reins.EmitItem.from_json(item) for item in expand(decision.get("emit", []), {}, request)]
            except (ScenarioError, TypeError, ValueError, KeyError) as exc:
                self.problem(f"decision {step} of {name}: the binding cannot express it: {exc}")
                raise reins.Error(reins.Code.INTERNAL, str(exc)) from None
            return reins.Decision(action, state=next_state, emit=emit)

        return decide

    @staticmethod
    def _reply(spec: dict[str, Any], index: int) -> dict[str, Any]:
        replies = spec.get("replies", [])
        return replies[min(index, len(replies) - 1)]

    async def _answer(self, kind: str, name: str, reply: dict[str, Any], request: Any, call: Any, progress: Any,
                      before: Callable[[], Any] | None = None) -> tuple[Any, list[Any]]:
        for delta in reply.get("progress", []):
            try:
                progress(expand(delta, {}, request))
            except ScenarioError as exc:
                self.problem(f"{kind} {name}: {exc}")
        if before is not None:
            await before()
        if reply.get("block"):
            await self._block(kind, name, call)
        if isinstance(reply.get("hold"), str):
            # Over HTTP the invocation is a lease of the host's remote worker, which keeps it (and this
            # handler) alive while it waits, across a restart of the runtime too (durable_leases).
            try:
                released = await self.hold(reply["hold"])
            except asyncio.CancelledError:
                if call.cancelled.is_set():
                    self.count_cancel(kind, name)
                raise
            if not released:
                raise reins.Error(reins.Code.DEADLINE_EXCEEDED, f"{kind} {name} was not released")
        if "error" in reply:
            raise reins.Error.from_json(reply["error"])
        try:
            value = expand(reply.get("value"), {}, request)
        except ScenarioError as exc:
            self.problem(f"{kind} {name}: {exc}")
            raise reins.Error(reins.Code.INTERNAL, str(exc)) from None
        evidence = [reins.Evidence.from_json(item) for item in reply.get("evidence", [])]
        return value, evidence

    async def _block(self, kind: str, name: str, call: Any) -> None:
        """Never answer: wait until the call is cancelled (counted) or its deadline passes, at most 60 s."""
        remaining = call.remaining() if hasattr(call, "remaining") else None
        try:
            await asyncio.sleep(min(60.0, 60.0 if remaining is None else remaining))
        except asyncio.CancelledError:
            # The binding cancels the handler for the runtime's cancel notification (call.cancelled is then
            # set), for the deadline, and when the connection ends.
            if call.cancelled.is_set():
                self.count_cancel(kind, name)
            raise
        raise reins.Error(reins.Code.DEADLINE_EXCEEDED, f"{kind} {name} was not cancelled")

    def _tool(self, name: str, spec: dict[str, Any]) -> Callable[..., Any]:
        puts = spec.get("puts")

        async def invoke(call: reins.ToolCall, progress: Any) -> reins.ToolResult:
            request: dict[str, Any] = {"args": wire(call.args)}
            if call.workspace is not None:
                request["workspace"] = wire(call.workspace)
            if isinstance(puts, list):
                request["puts"] = []
            index = self.invoked("tool", name, request)

            async def put_all() -> None:
                # Revision 1.4: each put of the tool, in order, after the progress items and before the reply or the
                # hold; the view (and its record) gains the references.
                for item in puts or []:
                    if call.artifacts is None:
                        self.problem(f"tool {name}: the binding gives the call no artifacts")
                        raise reins.Error(reins.Code.INTERNAL, "the call has no artifacts")
                    try:
                        ref = await call.artifacts.put(reins.ArtifactPut.from_json(item))
                    except reins.Error as exc:
                        self.problem(f"tool {name}: a put failed: {exc.code}: {exc.message}")
                        raise
                    request["puts"].append(wire(ref))
                    self._notify()

            value, evidence = await self._answer(
                "tool", name, self._reply(spec, index), request, call, progress, put_all if isinstance(puts, list) else None
            )
            return reins.ToolResult(value, evidence)

        return invoke

    def _context_builder(self, name: str, spec: dict[str, Any]) -> Callable[..., Any]:
        async def assemble(context: reins.ContextRequest) -> Any:
            args: dict[str, Any] = {"role": context.role, "args": wire(context.args)}
            if context.max_tokens is not None:
                args["max_tokens"] = context.max_tokens
            if context.max_bytes is not None:
                args["max_bytes"] = context.max_bytes
            request: dict[str, Any] = {"args": args}
            if context.options is not None:
                request["options"] = wire(context.options)
            if context.workspace is not None:
                request["workspace"] = wire(context.workspace)
            index = self.invoked("context_builder", name, request)
            value, _ = await self._answer("context_builder", name, self._reply(spec, index), request, context, lambda delta: None)
            return value

        return assemble

    def _observer(self, name: str, spec: dict[str, Any]) -> Callable[..., Any]:
        async def observe(batch: reins.ObserverBatch) -> None:
            request: dict[str, Any] = {"events": [wire(event) for event in batch.events]}
            if batch.dropped:
                request["dropped"] = batch.dropped
            index = self.invoked("observer", name, request)
            if spec.get("replies"):
                await self._answer("observer", name, self._reply(spec, index), request, batch, lambda delta: None)

        return observe

    def _model(self, name: str, spec: dict[str, Any]) -> Callable[..., Any]:
        async def generate(call: reins.ModelCall, delta: Any) -> Any:
            request = {"args": wire(call.args)}
            index = self.invoked("model", name, request)
            value, _ = await self._answer("model", name, self._reply(spec, index), request, call, delta)
            return value

        return generate

    def _policy(self, name: str, spec: dict[str, Any]) -> Callable[[reins.PolicyQuery], Any]:
        rules = spec.get("rules", [])

        async def decide(query: reins.PolicyQuery) -> reins.PolicyDecision:
            request = wire(query)
            self.invoked("policy", name, request)
            for rule in rules:
                if "when" in rule and check(rule["when"], request) is not None:
                    continue
                if rule.get("block"):
                    # A rule with block never answers: it waits for the runtime's cancel (counted) or for the
                    # query's deadline, as a block reply of a tool does.
                    await self._block("policy", name, query)
                return reins.PolicyDecision(rule["decision"], rule.get("reason"), rule.get("deadline_ms"))
            return reins.policy_deny("no rule of the scenario's policy matches")

        return decide


# --- the fake runtime ----------------------------------------------------------------------------------------


class FakeRuntime:
    """Plays a transcript on the runtime's side of a connection made with ``aio.attach``."""

    def __init__(self, transcript: list[dict[str, Any]], reader: asyncio.StreamReader, writer: asyncio.StreamWriter):
        self.reader = reader
        self.writer = writer
        self.error: str | None = None
        self.done = asyncio.Event()
        self.task = asyncio.get_running_loop().create_task(self._play(transcript))

    def _fail(self, text: str) -> None:
        self.error = text
        self.done.set()
        self.close_output()

    async def _play(self, transcript: list[dict[str, Any]]) -> None:
        last: Any = NO_SOURCE
        unmatched: list[Any] = []
        for index, item in enumerate(transcript):
            if "recv" in item:
                wanted = item["recv"]
                found = False
                for position, message in enumerate(unmatched):
                    if check(wanted, message) is None:
                        last = message
                        del unmatched[position]
                        found = True
                        break
                while not found:
                    try:
                        line = await self.reader.readline()
                    except (ConnectionError, OSError, ValueError) as exc:
                        line = b""
                        self.error = f"reading failed: {exc}"
                    if not line:
                        self._fail(
                            f"fake transcript item {index}: the binding ended the connection without a message like "
                            f"{short(wanted)}; unmatched: {short(unmatched)}"
                        )
                        await self._drain()
                        return
                    try:
                        message = json.loads(line)
                    except ValueError as exc:
                        self._fail(f"fake transcript item {index}: the binding sent a line that is not JSON ({exc}): {line!r}")
                        await self._drain()
                        return
                    if check(wanted, message) is None:
                        last = message
                        found = True
                    else:
                        unmatched.append(message)
                continue
            if "send" in item:
                try:
                    data = json.dumps(expand(item["send"], {}, last), ensure_ascii=False, separators=(",", ":")).encode("utf-8")
                except ScenarioError as exc:
                    self._fail(f"fake transcript item {index}: {exc}")
                    await self._drain()
                    return
            else:
                data = item["send_line"].encode("utf-8")
            try:
                self.writer.write(data + b"\n")
                await self.writer.drain()
            except (ConnectionError, OSError, RuntimeError) as exc:
                # RuntimeError: the runner already closed the fake's output (the scenario ended).
                self._fail(f"fake transcript item {index}: the fake runtime could not write: {exc}")
                await self._drain()
                return
        self.done.set()
        await self._drain()

    async def _drain(self) -> None:
        try:
            while await self.reader.read(1 << 16):
                pass
        except (ConnectionError, OSError):
            pass

    async def wait(self, timeout: float) -> None:
        try:
            await asyncio.wait_for(self.done.wait(), timeout)
        except (asyncio.TimeoutError, TimeoutError):
            raise Problem(f"the fake runtime's transcript did not end within {timeout}s") from None
        if self.error is not None:
            raise Problem(self.error)

    def failure(self) -> str | None:
        return self.error if self.done.is_set() else None

    def close_output(self) -> None:
        try:
            if self.writer.can_write_eof():
                self.writer.write_eof()
            else:
                self.writer.close()
        except (OSError, RuntimeError):
            pass

    async def join(self) -> None:
        try:
            await asyncio.wait_for(asyncio.shield(self.task), 5)
        except (asyncio.TimeoutError, TimeoutError):
            self.task.cancel()
        self.writer.close()


# --- the raw connection --------------------------------------------------------------------------------------


class RawConnection:
    """A runtime process whose lines the runner writes and reads itself."""

    def __init__(self, process: asyncio.subprocess.Process):
        self.process = process
        self.lines: asyncio.Queue[tuple[str, Any]] = asyncio.Queue()
        self.buffer: list[Any] = []
        self.eof = False
        self.stderr = bytearray()
        #: Whether a write met a runtime that no longer reads its input.
        self.input_broken = False
        self._reader = asyncio.get_running_loop().create_task(self._read())
        self._errors = asyncio.get_running_loop().create_task(self._read_stderr())

    @classmethod
    async def start(cls, runtime: str, args: list[str], cwd: str) -> "RawConnection":
        process = await asyncio.create_subprocess_exec(
            runtime,
            *args,
            cwd=cwd,
            stdin=asyncio.subprocess.PIPE,
            stdout=asyncio.subprocess.PIPE,
            stderr=asyncio.subprocess.PIPE,
            limit=STREAM_LIMIT,
        )
        return cls(process)

    async def _read(self) -> None:
        assert self.process.stdout is not None
        while True:
            line = await self.process.stdout.readline()
            if not line:
                await self.lines.put(("end", None))
                return
            text = line.decode("utf-8", "replace").rstrip("\r\n")
            try:
                message = json.loads(text)
            except ValueError:
                message = None
            if isinstance(message, dict):
                await self.lines.put(("message", message))
            else:
                await self.lines.put(("malformed", text))

    async def _read_stderr(self) -> None:
        assert self.process.stderr is not None
        while True:
            chunk = await self.process.stderr.read(1 << 16)
            if not chunk:
                return
            self.stderr += chunk

    async def write(self, data: bytes) -> None:
        assert self.process.stdin is not None
        try:
            self.process.stdin.write(data)
            await self.process.stdin.drain()
        except (BrokenPipeError, ConnectionResetError):
            # The runtime stopped reading, as it does after a connection fault (conformance/README.md: "the
            # runtime stops reading and exits 0"), before it read all of this (a line of 16 MiB and one byte,
            # say). What it did not read is dropped; the next step (closed, receive) says whether that was right.
            self.input_broken = True
        except (ConnectionError, OSError) as exc:
            raise Problem(f"writing to the runtime: {exc}") from None

    def close_input(self) -> None:
        assert self.process.stdin is not None
        if not self.process.stdin.is_closing():
            self.process.stdin.close()

    async def receive(self, wanted: Any, timeout: float) -> Any:
        for index, message in enumerate(self.buffer):
            if check(wanted, message) is None:
                del self.buffer[index]
                return message
        deadline = time.monotonic() + timeout
        while True:
            if self.eof:
                raise Problem(f"the runtime ended its output without a message like {short(wanted)}")
            try:
                kind, item = await asyncio.wait_for(self.lines.get(), max(0.0, deadline - time.monotonic()))
            except (asyncio.TimeoutError, TimeoutError):
                raise Problem(f"no message like {short(wanted)} within {timeout}s") from None
            if kind == "end":
                self.eof = True
            elif kind == "malformed":
                raise Problem(f"the runtime wrote a line that is not a message: {item}")
            elif check(wanted, item) is None:
                return item
            else:
                self.buffer.append(item)

    async def closed(self, timeout: float) -> int:
        deadline = time.monotonic() + timeout
        while not self.eof:
            try:
                kind, item = await asyncio.wait_for(self.lines.get(), max(0.0, deadline - time.monotonic()))
            except (asyncio.TimeoutError, TimeoutError):
                raise Problem("the runtime did not end its output") from None
            if kind == "end":
                self.eof = True
            elif kind == "malformed":
                raise Problem(f"the runtime wrote a line that is not a message: {item}")
            else:
                self.buffer.append(item)
        return await self.exit_code(max(0.0, deadline - time.monotonic()))

    async def exit_code(self, timeout: float) -> int:
        try:
            return await asyncio.wait_for(self.process.wait(), timeout)
        except (asyncio.TimeoutError, TimeoutError):
            self.process.kill()
            await self.process.wait()
            raise Problem(f"the runtime did not exit within {timeout}s and was killed") from None

    async def close(self) -> None:
        self.close_input()
        try:
            await self.exit_code(DEFAULT_TIMEOUT)
        finally:
            for task in (self._reader, self._errors):
                try:
                    await asyncio.wait_for(task, 2)
                except (asyncio.TimeoutError, TimeoutError, asyncio.CancelledError):
                    task.cancel()


# --- the runner ----------------------------------------------------------------------------------------------


class Outcome:
    def __init__(self, value: Any = None, failure: Any = None, none: bool = False):
        self.value = value
        self.failure = failure
        self.none = none


async def outcome_of(call: Any) -> Outcome:
    """Await a binding call: its wire result, or the protocol error it failed with."""
    try:
        value = await asyncio.wait_for(call, CALL_TIMEOUT)
    except reins.Error as exc:
        return Outcome(failure=wire(exc))
    return Outcome(value=wire(value))


def task_of(value: Any) -> reins.Task:
    """The binding's Task for a task in wire form."""
    if not isinstance(value, dict):
        raise Problem(f"the binding cannot express the task {short(value)}")
    unknown = set(value) - {"input", "workspace", "controller"}
    if unknown:
        raise Problem(f"the binding cannot express the task members {sorted(unknown)}")
    workspace = value.get("workspace")
    return reins.Task(
        input=value.get("input"),
        workspace=reins.WorkspaceSpec.from_json(workspace) if isinstance(workspace, dict) else workspace,
        controller=value.get("controller"),
    )


def response_of(value: Any) -> reins.Response:
    """The binding's Response for a response in wire form."""
    if not isinstance(value, dict):
        raise Problem(f"the binding cannot express the response {short(value)}")
    identity = value.get("identity")
    if "decision" in value:
        if value["decision"] == reins.ALLOW:
            return reins.allow(reason=value.get("reason"), identity=identity)
        if value["decision"] == reins.DENY:
            return reins.deny(reason=value.get("reason"), identity=identity)
        raise Problem(f"the binding cannot express the decision {short(value['decision'])}")
    if "value" in value:
        return reins.value(value["value"], identity=identity)
    raise Problem(f"the binding cannot express the response {short(value)}")


class Collector:
    """The events of a background subscription (a ``subscribe`` step with ``background``), read as they
    arrive until a ``collect`` step takes them."""

    def __init__(self, subscription: aio.Subscription):
        self.subscription = subscription
        self.durable: list[Any] = []
        self.ephemeral: list[Any] = []
        self.ended = False
        self.error: BaseException | None = None
        self.changed = asyncio.Event()
        self.task = asyncio.get_running_loop().create_task(self._run())

    async def _run(self) -> None:
        try:
            async for event in self.subscription:
                (self.ephemeral if event.is_ephemeral else self.durable).append(wire(event))
                self.changed.set()
            self.ended = self.subscription.ended
        except reins.Error as exc:
            self.error = exc
        finally:
            self.changed.set()

    async def close(self) -> None:
        try:
            await asyncio.wait_for(self.subscription.close(), 5)
        except (reins.Error, asyncio.TimeoutError, TimeoutError):
            pass
        self.task.cancel()
        await asyncio.gather(self.task, return_exceptions=True)


class RemoteWorker:
    """A remote worker process of a scenario: it gets the endpoint in ``$REINS_URL``, a file with the token
    of the principal ``conformance-workers`` in ``$REINS_TOKEN_FILE`` and its name in ``$REINS_WORKER``, and
    prints ``ready`` once announced."""

    def __init__(self, name: str, process: asyncio.subprocess.Process):
        self.name = name
        self.process = process
        self.stderr = bytearray()
        self._tasks: list[asyncio.Task[Any]] = []

    @classmethod
    async def start(cls, name: str, spec: dict[str, Any], server: HttpRuntime) -> "RemoteWorker":
        token_file = server.dir / f"worker-{name}.token"
        token_file.write_text(server.tokens["conformance-workers"] + "\n")
        token_file.chmod(0o600)
        env = dict(os.environ)
        env.update({"REINS_URL": server.endpoint, "REINS_TOKEN_FILE": str(token_file), "REINS_WORKER": name})
        env.update({key: str(value) for key, value in spec.get("env", {}).items()})
        command = [str(item) for item in spec["command"]]
        process = await asyncio.create_subprocess_exec(
            *command, env=env, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE
        )
        worker = cls(name, process)
        loop = asyncio.get_running_loop()
        worker._tasks.append(loop.create_task(worker._read_stderr()))
        try:
            await asyncio.wait_for(worker._ready(), 30)
        except (asyncio.TimeoutError, TimeoutError):
            await worker.stop()
            raise Problem(f"the remote worker {name} did not print ready within 30s: {worker.stderr.decode('utf-8', 'replace')}") from None
        except Problem:
            await worker.stop()
            raise
        worker._tasks.append(loop.create_task(worker._drain()))
        return worker

    async def _ready(self) -> None:
        assert self.process.stdout is not None
        while True:
            line = await self.process.stdout.readline()
            if not line:
                await asyncio.sleep(0.1)
                raise Problem(
                    f"the remote worker {self.name} ended its output without printing ready: "
                    f"{self.stderr.decode('utf-8', 'replace')}"
                )
            if line.strip() == b"ready":
                return

    async def _drain(self) -> None:
        assert self.process.stdout is not None
        while await self.process.stdout.read(1 << 16):
            pass

    async def _read_stderr(self) -> None:
        assert self.process.stderr is not None
        while True:
            chunk = await self.process.stderr.read(1 << 16)
            if not chunk:
                return
            self.stderr += chunk
            del self.stderr[: max(0, len(self.stderr) - 8192)]

    async def stop(self) -> None:
        """Kill the worker by its process ID; one that has already exited (as the Python worker does in a call
        of text.crash) is only reaped."""
        if self.process.returncode is None:
            try:
                self.process.kill()
            except ProcessLookupError:
                pass
        await self.process.wait()
        for task in self._tasks:
            task.cancel()
        await asyncio.gather(*self._tasks, return_exceptions=True)


class Runner:
    def __init__(self, runtime: str, tmp: str, args: list[str], host: Host, *, http: bool = False,
                 remote: dict[str, Any] | None = None, http_lease_ms: int | None = None):
        self.runtime = runtime
        self.tmp = tmp
        self.args = args
        #: The setting http.lease_ms, over HTTP; the runtime's default when the scenario has none.
        self.http_lease_ms = http_lease_ms
        self.host = host
        self.saved: dict[str, Any] = {}
        self.client: aio.Client | None = None
        self.raw: RawConnection | None = None
        self.fake: FakeRuntime | None = None
        self.stderr: list[str] = []
        # Over HTTP: the runtime serving the endpoint, the clients of the other principals, the background
        # subscriptions and the remote worker processes.
        self.http = http
        self.remote = remote or {}
        self.server: HttpRuntime | None = None
        self.principals: dict[str, aio.Client] = {}
        self.background: dict[str, Collector] = {}
        self.workers: list[RemoteWorker] = []

    async def connect(self) -> aio.Client:
        if self.http:
            return await self.connect_http()
        return await asyncio.wait_for(
            aio.connect(
                self.runtime,
                args=self.args,
                cwd=self.tmp,
                stderr=self.stderr.append,
                **self.host.options(),
            ),
            CALL_TIMEOUT,
        )

    async def connect_http(self) -> aio.Client:
        if self.server is None:
            await self.start_server()
        assert self.server is not None
        # The remote worker serves the host's policies too: it announces them a second time once the response
        # lists the worker capability policies (protocol section 11.6, revision 1.4).
        options = self.host.options()
        return await asyncio.wait_for(
            aio.connect_http(self.server.endpoint, self.server.tokens["conformance-host"], worker=HOST_WORKER, **options),
            CALL_TIMEOUT,
        )

    async def start_server(self) -> None:
        """Start the runtime with the runner's principals, then the scenario's remote workers."""
        remote = sorted(self.remote)
        principals = [
            Principal("conformance-host", host=True, workers=[HOST_WORKER], act_for_others=True, process_workers=True),
            Principal("conformance-restricted", workers=["conformance-nobody"]),
            Principal("conformance-limited", host=True),
            Principal("conformance-tenant", host=True, runs="own"),
        ]
        if remote:
            principals.append(Principal("conformance-workers", workers=remote))
        settings = {"heartbeat_ms": 1000}
        if self.http_lease_ms is not None:
            settings["lease_ms"] = self.http_lease_ms
        server = HttpRuntime(
            runtime=self.runtime,
            dir=Path(self.tmp, ".http"),
            principals=principals,
            http=settings,
            args=self.args,
            cwd=self.tmp,
        )
        try:
            await asyncio.to_thread(server.start)
        except RuntimeError as exc:
            raise Problem(f"starting the runtime: {exc}") from None
        self.server = server
        for name in remote:
            self.workers.append(await RemoteWorker.start(name, self.remote[name], server))

    async def principal_client(self, principal: str) -> aio.Client:
        """The client of another principal of the endpoint."""
        if not self.http or self.server is None:
            raise Problem(f"the step names the principal {principal!r}, which exists only over HTTP")
        client = self.principals.get(principal)
        if client is not None:
            return client
        if principal not in PRINCIPALS:
            raise Problem(f"unknown principal {principal!r}")
        name = PRINCIPALS[principal]
        token = self.server.tokens[name] if name else new_token()
        client = await aio.connect_http(self.server.endpoint, token)
        self.principals[principal] = client
        return client

    async def start_fake(self, transcript: list[dict[str, Any]]) -> aio.Client:
        host_socket, fake_socket = socket.socketpair()
        fake_reader, fake_writer = await asyncio.open_connection(sock=fake_socket, limit=STREAM_LIMIT)
        self.fake = FakeRuntime(transcript, fake_reader, fake_writer)
        reader, writer = await asyncio.open_connection(sock=host_socket, limit=STREAM_LIMIT)
        try:
            return await asyncio.wait_for(aio.attach(reader, writer, shutdown_timeout=2.0, **self.host.options()), CALL_TIMEOUT)
        except BaseException:
            writer.close()
            raise

    async def play(self, doc: dict[str, Any]) -> None:
        transport = doc.get("transport")
        connect = doc.get("connect")
        connect_error: BaseException | None = None
        if transport == "raw":
            self.raw = await RawConnection.start(self.runtime, self.args, self.tmp)
        else:
            try:
                if transport == "fake":
                    self.client = await self.start_fake(doc.get("fake", []))
                else:
                    self.client = await self.connect()
            except (reins.Error, OSError, asyncio.TimeoutError, TimeoutError) as exc:
                connect_error = exc
            if connect_error is None and isinstance(connect, dict):
                raise Problem("connecting succeeded, but the scenario expects it to fail")
            if connect_error is not None and isinstance(connect, dict):
                if not isinstance(connect_error, reins.Error):
                    raise Problem(f"connecting failed without a protocol error: {connect_error!r}")
                problem = check(connect["error"], wire(connect_error))
                if problem is not None:
                    raise Problem(f"connecting failed differently: {problem}")
            elif connect_error is not None:
                raise Problem(f"connecting failed: {connect_error!r}")
        for index, raw_step in enumerate(doc.get("steps", [])):
            op = raw_step.get("op", "")
            try:
                await self.step(raw_step, op, transport == "raw")
            except (Problem, ScenarioError, reins.Error, OSError) as exc:
                text = f"step {index} ({op}): {exc}"
                if self.fake is not None and op != "transcript":
                    failure = self.fake.failure()
                    if failure is not None:
                        text += f"; {failure}"
                raise Problem(text) from None
            problem = self.host.first_problem()
            if problem is not None:
                raise Problem(f"after step {index} ({op}): {problem}")

    async def step(self, raw_step: dict[str, Any], op: str, raw: bool) -> None:
        step = expand(raw_step, self.saved)
        result = await (self.raw_step(op, step) if raw else self.binding_step(op, step))
        if result.none:
            return
        if "error" in step:
            if result.failure is None:
                raise Problem(f"expected an error like {short(step['error'])}, but the step succeeded: {short(result.value)}")
            problem = check(step["error"], result.failure)
            if problem is not None:
                raise Problem(f"the error does not match: {problem}; it was {short(result.failure)}")
            return
        if result.failure is not None:
            raise Problem(f"failed: {short(result.failure)}")
        if "expect" in step:
            problem = check(step["expect"], result.value)
            if problem is not None:
                raise Problem(f"{problem}; the outcome was {short(result.value)}")
        if "types" in step:
            events = result.value.get("events", []) if isinstance(result.value, dict) else []
            actual = [event.get("type") for event in events if event.get("ephemeral") is not True]
            if not equal(step["types"], actual):
                raise Problem(f"the event types are {short(actual)}, expected {short(step['types'])}")
        for name, path in step.get("save", {}).items():
            found, value = pointer(result.value, path)
            if not found:
                raise Problem(f"save {name}: the outcome has nothing at {path!r}")
            self.saved[name] = value

    def need_client(self) -> aio.Client:
        if self.client is None:
            raise Problem("there is no connection")
        return self.client

    async def binding_step(self, op: str, step: dict[str, Any]) -> Outcome:
        run = step.get("run", "")
        if op == "calls":
            view = await self.host.wait(step.get("kind", ""), step.get("name", ""), step.get("expect"), timeout_of(step))
            return Outcome(value=view)
        if op == "restart":
            await self.restart(step.get("mode", "close"))
            return Outcome(none=True)
        if op == "files":
            files: dict[str, Any] = {}
            for path in step.get("expect", {}):
                target = Path(self.tmp, *path.split("/"))
                files[path] = target.read_bytes().decode("utf-8") if target.exists() else None
            return Outcome(value=files)
        if op == "transcript":
            if self.fake is None:
                raise Problem("there is no fake runtime")
            await self.fake.wait(timeout_of(step))
            return Outcome(none=True)
        if op == "collect":
            return await self.collect(step)
        if op == "release":
            hold = step.get("hold")
            if not isinstance(hold, str):
                raise Problem("a release step names its hold")
            self.host.release(hold)
            return Outcome(none=True)
        client = self.need_client()
        if "principal" in step:
            client = await self.principal_client(str(step["principal"]))
        if op == "hello":
            hello = wire(client.hello)
            hello["negotiated"] = list(client.capabilities)
            return Outcome(value=hello)
        if op == "start":
            try:
                config = reins.RunConfig.from_json(step["config"])
            except (TypeError, ValueError, KeyError) as exc:
                raise Problem(f"the binding cannot express the configuration: {exc}") from None
            return await outcome_of(client.start(task_of(step.get("task", {})), config, run=run or None))
        if op == "events":
            limit = as_int(step["limit"], "limit") if "limit" in step else None
            wait = as_int(step["wait_ms"], "wait_ms") / 1000.0 if "wait_ms" in step else None
            return await outcome_of(client.events(run, as_int(step.get("after", 0), "after"), limit=limit, wait=wait))
        if op == "subscribe":
            if "background" in step:
                return await self.subscribe_background(client, run, str(step["background"]), step)
            return await self.subscribe(client, run, step)
        if op == "signal":
            return await outcome_of(client.signal(run, step.get("input")))
        if op == "resolve":
            return await outcome_of(client.resolve(run, str(step.get("request")), response_of(step.get("response"))))
        if op == "cancel":
            return await outcome_of(client.cancel(run, reason=step.get("reason")))
        if op == "resume":
            return await self.resume(client, run, step)
        if op == "result":
            wait = as_int(step["wait_ms"], "wait_ms") / 1000.0 if "wait_ms" in step else None
            return await outcome_of(client.result(run, wait=wait))
        if op == "artifact":
            offset = as_int(step["offset"], "offset") if "offset" in step else None
            limit = as_int(step["limit"], "limit") if "limit" in step else None
            return await outcome_of(client.artifact(run, str(step.get("ref")), offset=offset, limit=limit))
        if op == "read_artifact":
            try:
                data, descriptor = await asyncio.wait_for(client.read_artifact(run, str(step.get("ref"))), CALL_TIMEOUT)
            except reins.Error as exc:
                return Outcome(failure=wire(exc))
            members: dict[str, Any] = {"artifact": wire(descriptor), "size": len(data), "text": None}
            try:
                text = data.decode("utf-8")
            except UnicodeDecodeError:
                text = None
            if text is not None:
                members["text"] = text
                try:
                    members["json"] = json.loads(text)
                except ValueError:
                    pass
            return Outcome(value=members)
        if op == "await":
            return await self.await_(client, run, step)
        if op == "provide":
            return await self.provide(client, step)
        raise Problem(f"unknown step {op!r}")

    async def provide(self, client: aio.Client, step: dict[str, Any]) -> Outcome:
        """The step provide (revision 1.4): the named items of the host as hello and the provide that follows it
        would send them, and the names to withdraw, through the binding's provide (over HTTP the remote worker
        announces again)."""
        provides = step.get("provides")
        withdraw = step.get("withdraw")
        try:
            provision = client.provision_for(provides) if isinstance(provides, dict) else None
            withdrawal = reins.Withdrawal.from_json(withdraw) if isinstance(withdraw, dict) else None
        except (TypeError, ValueError, KeyError) as exc:
            raise Problem(f"the binding cannot express the provide: {exc}") from None
        except reins.Error as exc:
            return Outcome(failure=wire(exc))
        outcome = await outcome_of(client.provide(provision, withdrawal))
        if outcome.failure is None:
            outcome.value = {"provides": outcome.value}
        return outcome

    async def subscribe(self, client: aio.Client, run: str, step: dict[str, Any]) -> Outcome:
        count = as_int(step["count"], "count") if "count" in step else -1
        timeout = timeout_of(step)
        try:
            subscription = await asyncio.wait_for(client.subscribe(run, as_int(step.get("after", 0), "after")), CALL_TIMEOUT)
        except reins.Error as exc:
            return Outcome(failure=wire(exc))
        deadline = time.monotonic() + timeout
        durable: list[Any] = []
        ephemeral: list[Any] = []
        ended = False
        while count < 0 or len(durable) < count:
            try:
                event = await asyncio.wait_for(subscription.__anext__(), max(0.0, deadline - time.monotonic()))
            except StopAsyncIteration:
                if not subscription.ended:
                    raise Problem(f"the subscription closed without an end: {subscription.error}") from None
                ended = True
                break
            except (asyncio.TimeoutError, TimeoutError):
                await subscription.close()
                raise Problem(f"the subscription delivered {len(durable)} durable events and no end within {timeout}s") from None
            except reins.Error as exc:
                # Ended by the binding with an error (an invalid notification, a fault of the connection): the
                # step's outcome is that error.
                return Outcome(failure=wire(exc))
            (ephemeral if event.is_ephemeral else durable).append(wire(event))
        if not ended:
            try:
                await subscription.close()
            except reins.Error as exc:
                return Outcome(failure=wire(exc))
        return Outcome(value={"events": durable, "ephemeral": ephemeral, "ended": ended})

    async def subscribe_background(self, client: aio.Client, run: str, name: str, step: dict[str, Any]) -> Outcome:
        if name in self.background:
            raise Problem(f"a background subscription {name!r} is open already")
        try:
            subscription = await asyncio.wait_for(client.subscribe(run, as_int(step.get("after", 0), "after")), CALL_TIMEOUT)
        except reins.Error as exc:
            return Outcome(failure=wire(exc))
        self.background[name] = Collector(subscription)
        return Outcome(value={})

    async def collect(self, step: dict[str, Any]) -> Outcome:
        """The events a background subscription delivered: until ``count`` durable events, its end or its
        failure."""
        name = str(step.get("subscription"))
        collector = self.background.get(name)
        if collector is None:
            raise Problem(f"no background subscription {name!r}")
        count = as_int(step["count"], "count") if "count" in step else -1
        timeout = timeout_of(step)
        deadline = time.monotonic() + timeout
        while True:
            collector.changed.clear()
            if collector.task.done() or (count >= 0 and len(collector.durable) >= count):
                break
            left = deadline - time.monotonic()
            if left <= 0:
                raise Problem(
                    f"the subscription {name} delivered {len(collector.durable)} durable events and no end within {timeout}s"
                )
            try:
                await asyncio.wait_for(collector.changed.wait(), left)
            except (asyncio.TimeoutError, TimeoutError):
                pass
        ended = False
        if collector.task.done():
            ended = collector.ended
            if not ended and isinstance(collector.error, reins.Error):
                del self.background[name]
                return Outcome(failure=wire(collector.error))
        else:
            await collector.close()
        del self.background[name]
        return Outcome(value={"events": list(collector.durable), "ephemeral": list(collector.ephemeral), "ended": ended})

    async def resume(self, client: aio.Client, run: str, step: dict[str, Any]) -> Outcome:
        retry = as_int(step["retry_ms"], "retry_ms") / 1000.0 if "retry_ms" in step else 0.0
        deadline = time.monotonic() + retry
        while True:
            outcome = await outcome_of(client.resume(run))
            failure = outcome.failure
            owned = (
                isinstance(failure, dict)
                and failure.get("code") == reins.Code.CONFLICT
                and isinstance(failure.get("data"), dict)
                and failure["data"].get("reason") == "run_owned"
            )
            if not owned or time.monotonic() >= deadline:
                return outcome
            await asyncio.sleep(0.05)

    async def await_(self, client: aio.Client, run: str, step: dict[str, Any]) -> Outcome:
        timeout = timeout_of(step)
        deadline = time.monotonic() + timeout
        if "status" in step:
            status = step["status"]
            while True:
                wait = min(1.0, deadline - time.monotonic())
                try:
                    current = await asyncio.wait_for(client.result(run, wait=wait if wait > 0 else None), CALL_TIMEOUT)
                except reins.Error as exc:
                    raise Problem(f"result failed: {exc}") from None
                if current.status == status:
                    return Outcome(value=wire(current))
                if current.status in FINAL or time.monotonic() >= deadline:
                    raise Problem(f"the run did not become {status} (it is {current.status}): {short(wire(current))}")
                if current.status != reins.Status.RUNNING:
                    await asyncio.sleep(0.02)
        wanted = step.get("event")
        after = 0
        seen: list[Any] = []
        while True:
            wait = min(1.0, deadline - time.monotonic())
            try:
                page = await asyncio.wait_for(
                    client.events(run, after, limit=1000, wait=wait if wait > 0 else None), CALL_TIMEOUT
                )
            except reins.Error as exc:
                raise Problem(f"events failed: {exc}") from None
            for event in page.events:
                tree = wire(event)
                if check(wanted, tree) is None:
                    return Outcome(value=tree)
                seen.append(event.type)
            after = page.next
            if page.done or time.monotonic() >= deadline:
                raise Problem(f"no event matches {short(wanted)}; the run has {short(seen)}")

    async def restart(self, mode: str) -> None:
        if self.raw is not None:
            await self.raw.close()
            self.raw = await RawConnection.start(self.runtime, self.args, self.tmp)
            return
        if self.http:
            await self.restart_http(mode)
            return
        if self.client is None:
            raise Problem("there is no runtime to restart")
        client, self.client = self.client, None
        try:
            if mode == "kill":
                await client.kill()
            else:
                await client.close()
        except reins.Error as exc:
            raise Problem(f"stopping the runtime: {exc}") from None
        try:
            self.client = await self.connect()
        except reins.Error as exc:
            raise Problem(f"the new runtime: {exc}") from None

    async def restart_http(self, mode: str) -> None:
        """Stop the runtime (kill: SIGKILL; close: SIGTERM, which must end it with status 0) and start it again
        on the same address, store and arguments. The clients stay: they reconnect, and the host's remote
        worker announces itself again."""
        server = self.server
        if server is None:
            raise Problem("there is no runtime to restart")
        if mode == "kill":
            await asyncio.to_thread(server.kill)
        else:
            code = await asyncio.to_thread(server.stop)
            if code != 0:
                raise Problem(f"stopping the runtime: it exited with {code}: {server.stderr()[-2000:]}")
        try:
            await asyncio.to_thread(server.restart)
        except RuntimeError as exc:
            raise Problem(f"the new runtime: {exc}") from None

    async def raw_step(self, op: str, step: dict[str, Any]) -> Outcome:
        if op == "restart":
            await self.restart("close")
            return Outcome(none=True)
        raw = self.raw
        assert raw is not None
        if op == "send":
            if "line" in step:
                data = step["line"].encode("utf-8")
            elif "message" in step:
                data = json.dumps(step["message"], ensure_ascii=False, separators=(",", ":")).encode("utf-8")
            else:
                data = base64.b64decode(step.get("base64", ""), validate=True)
            if step.get("newline", True):
                data += b"\n"
            await raw.write(data)
            return Outcome(none=True)
        if op == "close_input":
            raw.close_input()
            return Outcome(none=True)
        if op == "receive":
            return Outcome(value=await raw.receive(step.get("match", {}), timeout_of(step)))
        if op == "closed":
            code = await raw.closed(timeout_of(step))
            if "exit_code" in step and code != as_int(step["exit_code"], "exit_code"):
                raise Problem(
                    f"the runtime exited with {code}, expected {step['exit_code']}: "
                    f"{raw.stderr.decode('utf-8', 'replace')}"
                )
            if raw.buffer:
                raise Problem(f"messages no step received: {short(raw.buffer)}")
            return Outcome(none=True)
        raise Problem(f"unknown raw step {op!r}")

    async def finish_http(self) -> str | None:
        first: str | None = None
        for name in list(self.background):
            await self.background.pop(name).close()
        for client in self.principals.values():
            try:
                await client.close()
            except reins.Error:
                pass
        for worker in self.workers:
            await worker.stop()
        if self.client is not None:
            client, self.client = self.client, None
            try:
                await client.close()
            except reins.Error as exc:
                first = f"closing the client: {exc}"
        if self.server is not None:
            try:
                code = await asyncio.to_thread(self.server.stop)
            except RuntimeError as exc:
                first = first or f"stopping the runtime: {exc}"
            else:
                if code != 0:
                    first = first or f"stopping the runtime: it exited with {code}: {self.server.stderr()[-2000:]}"
        return first

    async def finish(self) -> str | None:
        """Stop what the scenario started; the first problem in doing so."""
        if self.http:
            return await self.finish_http()
        first: str | None = None
        if self.fake is not None:
            self.fake.close_output()
        if self.client is not None:
            client, self.client = self.client, None
            try:
                await client.close()
            except reins.Error as exc:
                if self.fake is None:
                    first = f"closing the runtime: {exc}"
        if self.fake is not None:
            await self.fake.join()
        if self.raw is not None:
            raw, self.raw = self.raw, None
            try:
                await raw.close()
            except Problem as exc:
                first = first or str(exc)
        return first


async def run_scenario(doc: dict[str, Any], runtime: str, http: bool = False) -> str | None:
    """Play one scenario, over HTTP when ``http``: None when it passed, otherwise why it failed."""
    tmp = tempfile.mkdtemp(prefix="reins-conformance-")
    try:
        tmp = os.path.realpath(tmp)
        try:
            gobin = await go_test_workers() if "{gobin}" in json.dumps(doc) else None
            values = placeholders(doc, tmp, gobin)
        except Problem as exc:
            return str(exc)
        doc = substitute(doc, values)
        missing = missing_programs(doc, values)
        if missing:
            return f"the scenario's worker programs are missing: {', '.join(missing)}"
        for path, content in doc.get("files", {}).items():
            target = Path(tmp, *path.split("/"))
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_text(content, encoding="utf-8", newline="\n")
        args = list(doc.get("runtime", {}).get("args", []))
        host = Host(doc.get("host"))
        runner = Runner(runtime, tmp, args, host, http=http, remote=doc.get("remote_workers"),
                        http_lease_ms=doc.get("runtime", {}).get("http_lease_ms"))
        failure: str | None = None
        try:
            await runner.play(doc)
        except (Problem, ScenarioError) as exc:
            failure = str(exc)
        except Exception as exc:  # noqa: BLE001 - a crash of the runner fails the scenario
            failure = f"the runner failed: {exc!r}"
        finally:
            closing = await runner.finish()
        if failure is None:
            failure = closing
        if failure is None:
            failure = host.first_problem()
        return failure
    finally:
        shutil.rmtree(tmp, ignore_errors=True)
