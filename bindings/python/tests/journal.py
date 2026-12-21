"""Support of the cross-language script journal tests.

* The Python scripts ``repair``, ``probe``, ``echo``, ``unstable``, ``deferred``, ``children`` and ``mcp``, line
  for line the scripts of the Rust helper ``bindings/go/testdata/scriptjournal/src/main.rs`` and of the Go tests.
* The Rust helper, built from that source in ``target/reins-py-journal-check`` with a generated manifest
  (``cargo build --offline``), and the Go helper ``tests/gojournal`` (the Go binding's scripts), built in
  ``target/reins-py-journal-go``. Both read ``{"script", "request"}`` lines and write ``{"reply"}`` or
  ``{"error"}`` lines.
* The TypeScript helper ``bindings/typescript/test/journal-helper.ts`` (the TypeScript binding's scripts),
  run with node 22.18 or later when it is available.
* :func:`journal_scenario`: every language decides every request; all must agree exactly; the state that
  the next request carries is taken from each language in turn, verbatim, so each continues the others'
  journals.
"""

from __future__ import annotations

import json
import os
import shutil
import subprocess
from pathlib import Path
from typing import Any, Callable

import pytest

import reins
from reins import _json
from reins.served import MISSING, DecideCall

from conftest import ROOT, TESTS, validate_outbound

# --- the scripts -------------------------------------------------------------------------------------------


def field(value: Any, key: str) -> Any:
    """serde_json's ``value[key]``: null unless value is an object with that member."""
    return value.get(key) if isinstance(value, dict) else None


def as_i64(value: Any) -> int | None:
    """serde_json's ``as_i64``."""
    if isinstance(value, int) and not isinstance(value, bool) and -(1 << 63) <= value < (1 << 63):
        return value
    return None


def text_of(value: Any) -> str:
    """serde_json's ``as_str().unwrap_or("")``."""
    return value if isinstance(value, str) else ""


async def repair_script(ctx: reins.ScriptContext) -> reins.Outcome:
    task = field(ctx.task, "task")
    max_attempts = as_i64(field(ctx.task, "max_attempts"))
    if max_attempts is None:
        max_attempts = 1
    args: dict[str, Any] = {"task": task}
    attempt = 1
    while True:
        try:
            proposal = await ctx.model("coder", args)
        except reins.Error as error:
            return ctx.blocked("model action failed", {"cause": error})
        patch = field(proposal, "patch")
        try:
            report = await ctx.tool("check_patch", {"patch": patch})
        except reins.Error as error:
            return ctx.blocked("tool action failed", {"cause": error})
        if field(report.value, "passed") is True:
            return ctx.success({"patch": patch, "attempts": attempt})
        failure = field(report.value, "failure")
        if attempt < max_attempts:
            attempt += 1
            args = {"task": task, "feedback": failure}
            continue
        return ctx.blocked(f"check_patch still fails after {attempt} attempts", {"failure": failure})


async def probe_script(ctx: reins.ScriptContext) -> reins.Outcome:
    n = as_i64(field(ctx.task, "n"))
    if n is None:
        n = 1
    ctx.emit("x_begin", {"n": n})
    notes = []
    for i in range(n):
        ctx.emit("x_step", i)
        out = await ctx.model("coder", {"i": i, "ratio": 0.5, "text": "é <&>\U0001F600"})
        notes.append(field(out, "note"))
    ctx.emit("x_models_done")
    read = await ctx.tool("workspace.read", None)
    try:
        other = (await ctx.tool_in("ws_2", "workspace.read", {"path": "a.txt"})).value
    except reins.Error as error:
        other = {"code": error.code}
    await ctx.checkpoint("half")
    await ctx.checkpoint()
    answer = await ctx.input("which ending?")
    if answer == "blocked":
        return ctx.blocked("asked to stop", "a detail that is not an object")
    if answer == "workspace":
        return ctx.success_in("ws_2", {"notes": notes})
    if answer == "fail":
        return ctx.fail(reins.Error.from_json({"code": "x_probe", "message": "asked to fail", "retryable": False, "data": {}}))
    if answer == "tool error":
        await ctx.tool("missing", {})
    return ctx.success({"notes": notes, "read": read.value, "evidence": read.evidence, "other": other, "answer": answer})


async def echo_script(ctx: reins.ScriptContext) -> reins.Outcome:
    calls = field(ctx.task, "calls")
    results = []
    for call in calls if isinstance(calls, list) else []:
        kind = text_of(field(call, "kind"))
        name = text_of(field(call, "name"))
        args = field(call, "args")
        value: Any = None
        try:
            if kind == "model":
                value = await ctx.model(name, args)
            elif kind in ("tool", "tool_in"):
                if kind == "tool":
                    out = await ctx.tool(name, args)
                else:
                    out = await ctx.tool_in(text_of(field(call, "workspace")), name, args)
                value = {"value": out.value, "evidence": out.evidence}
            elif kind == "input":
                value = await ctx.input(text_of(field(call, "prompt")))
            elif kind == "checkpoint":
                label = field(call, "label")
                await ctx.checkpoint(label if isinstance(label, str) else None)
            elif kind == "emit":
                ctx.emit(name, call["data"] if isinstance(call, dict) and "data" in call else MISSING)
            else:
                return ctx.blocked(f"unknown kind {kind}", None)
        except reins.Error as error:
            results.append({"error": error})
            continue
        results.append({"ok": value})
    return ctx.success({"results": results})


#: How many times the unstable script ran in this process (UNSTABLE_RUNS in the Rust helper).
unstable_runs = [0]


async def unstable_script(ctx: reins.ScriptContext) -> reins.Outcome:
    odd = unstable_runs[0] % 2 == 1
    unstable_runs[0] += 1
    mode = text_of(field(ctx.task, "mode"))
    if mode == "order" and odd:
        await ctx.tool("b", {"n": 2})
        await ctx.tool("a", {"n": 1})
    elif mode == "args" and odd:
        await ctx.tool("a", {"n": 1, "at": "second run"})
        await ctx.tool("b", {"n": 2})
    elif mode == "fewer" and odd:
        pass
    elif mode == "extra" and odd:
        await ctx.checkpoint("extra")
        await ctx.tool("a", {"n": 1})
        await ctx.tool("b", {"n": 2})
    else:
        await ctx.tool("a", {"n": 1})
        await ctx.tool("b", {"n": 2})
    return ctx.success(None)


async def deferred_script(ctx: reins.ScriptContext) -> reins.Outcome:
    """The deferred script of the Rust helper: two actions created first and awaited in the other order. An
    action is asked for when it is awaited, so ``b`` comes first; one never awaited is never asked for."""
    a = ctx.tool("a", {"n": 1})
    b = ctx.tool("b", {"n": 2})
    second = await b
    first = await a
    ctx.tool("never", {})
    return ctx.success({"a": first.value, "b": second.value})


async def children_script(ctx: reins.ScriptContext) -> reins.Outcome:
    """The children script of the Rust helper: spawn the task's children, join the first, then the rest."""
    specs = field(ctx.task, "children")
    try:
        spawned = await ctx.spawn(specs if isinstance(specs, list) else [])
    except reins.Error as error:
        return ctx.blocked("the spawn failed", {"cause": error})
    try:
        first: Any = {"ok": await ctx.join([spawned[0].run])}
    except reins.Error as error:
        first = {"error": error}
    try:
        rest = await ctx.join()
    except reins.Error as error:
        return ctx.blocked("the join failed", {"cause": error})
    return ctx.success({"spawned": spawned, "first": first, "rest": rest})


async def mcp_script(ctx: reins.ScriptContext) -> reins.Outcome:
    """The mcp script of the Rust helper: ``mcp_call`` with the task's rounds (8 when it has none)."""
    rounds = field(ctx.task, "rounds")
    if not isinstance(rounds, int) or isinstance(rounds, bool) or not 0 <= rounds < (1 << 64):
        rounds = 8
    try:
        output = await ctx.mcp_call("tracker", "create_issue", field(ctx.task, "args"), max_rounds=rounds)
    except reins.Error as error:
        return ctx.success({"error": error})
    return ctx.success({"value": output.value, "evidence": output.evidence})


SCRIPTS: dict[str, Callable[..., Any]] = {
    "repair": repair_script,
    "probe": probe_script,
    "echo": echo_script,
    "unstable": unstable_script,
    "deferred": deferred_script,
    "children": children_script,
    "mcp": mcp_script,
}


# --- decisions ---------------------------------------------------------------------------------------------


class Decided:
    """A decision or an error from one language: the line it wrote and that line parsed."""

    def __init__(self, line: str):
        self.line = line
        self.tree = _json.parse_line(line.encode("utf-8"))

    @property
    def error(self) -> dict[str, Any] | None:
        return self.tree.get("error")

    @property
    def reply(self) -> dict[str, Any] | None:
        return self.tree.get("reply")

    def raw_state(self) -> str:
        """The state's text exactly as the language wrote it."""
        return raw_members(raw_members(self.line)["reply"])["state"]

    def action(self) -> dict[str, Any]:
        assert self.reply is not None, self.line
        return self.reply["action"]

    def __repr__(self) -> str:
        return self.line[:2000]


def raw_members(text: str) -> dict[str, str]:
    """The members of a JSON object, each as the exact text it has in ``text``."""
    decoder = json.JSONDecoder()
    position = text.index("{") + 1
    members: dict[str, str] = {}

    def skip(at: int) -> int:
        while text[at] in " \t\r\n":
            at += 1
        return at

    position = skip(position)
    if text[position] == "}":
        return members
    while True:
        key, position = decoder.raw_decode(text, skip(position))
        position = skip(position)
        assert text[position] == ":"
        start = skip(position + 1)
        _, end = decoder.raw_decode(text, start)
        members[key] = text[start:end]
        position = skip(end)
        if text[position] == "}":
            return members
        assert text[position] == ","
        position += 1


def request_line(id: str, input: str, state: str, event: str) -> str:
    """A decide request as the runtime sends it, from the texts of its parts."""
    return (
        '{"v":1,"op":"decide","id":' + json.dumps(id) + ',"run":"run","input":' + input + ',"state":' + state
        + ',"event":' + event + "}"
    )


def python_decide(script: str, request: str) -> Decided:
    """The Python script's decision, in the helpers' form; a reply must validate as a DecideReply."""
    message = _json.parse_line(request.encode("utf-8"))
    call = DecideCall.from_json(message)
    try:
        decision = reins.Script(SCRIPTS[script]).decide_now(call)
    except reins.Error as error:
        return Decided(_json.dumps_text({"error": error.to_json()}))
    reply: dict[str, Any] = {"v": 1, "id": message["id"], "state": decision.state, "action": decision.action.to_json()}
    if decision.emit:
        reply["emit"] = [item.to_json() for item in decision.emit]
    text = _json.dumps_text(reply)
    validate_outbound(text.encode("utf-8"), worker=True)
    return Decided('{"reply":' + text + "}")


def _same(a: Any, b: Any) -> bool:
    return _json.equal(a, b)


def same_decision(a: Decided, b: Decided) -> bool:
    if (a.error is None) != (b.error is None) or (a.reply is None) != (b.reply is None):
        return False
    if a.error is not None:
        assert b.error is not None
        return (
            a.error.get("code") == b.error.get("code")
            and a.error.get("message") == b.error.get("message")
            and _same(a.error.get("data"), b.error.get("data"))
        )
    assert a.reply is not None and b.reply is not None
    return all(_same(a.reply.get(key), b.reply.get(key)) for key in ("state", "action", "emit"))


# --- the helpers -------------------------------------------------------------------------------------------


class Helper:
    """A helper process (ours: stopped by closing its input, or killed by its PID)."""

    def __init__(self, name: str, command: list[str]):
        self.name = name
        self.process = subprocess.Popen(
            command,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=None,
            text=True,
            encoding="utf-8",
            bufsize=1,
        )

    def decide(self, script: str, request: str) -> Decided:
        assert self.process.stdin is not None and self.process.stdout is not None
        self.process.stdin.write('{"script":' + json.dumps(script) + ',"request":' + request + "}\n")
        self.process.stdin.flush()
        line = self.process.stdout.readline()
        if not line:
            raise AssertionError(f"the {self.name} helper stopped (exit status {self.process.poll()})")
        return Decided(line.rstrip("\n"))

    def close(self) -> None:
        if self.process.stdin is not None:
            self.process.stdin.close()
        try:
            self.process.wait(timeout=30)
        except subprocess.TimeoutExpired:
            self.process.kill()
            self.process.wait()
        if self.process.stdout is not None:
            self.process.stdout.close()


_built: dict[str, str | None] = {}
_problems: dict[str, str] = {}


def _write_if_changed(path: Path, content: str) -> None:
    if path.exists() and path.read_text() == content:
        return
    path.write_text(content)


def rust_binary() -> str:
    """The Rust helper, built once per session; skips the test when cargo is not available."""
    if "rust" not in _built:
        _built["rust"] = None
        cargo = shutil.which("cargo")
        source = ROOT / "bindings" / "go" / "testdata" / "scriptjournal" / "src" / "main.rs"
        if cargo is None:
            _problems["rust"] = "cargo is not available: the cross-language journal test needs it to build the Rust script runner"
        elif not source.is_file() or not (ROOT / "core" / "Cargo.toml").is_file():
            _problems["rust"] = f"the Rust workspace or {source} is not there"
        else:
            directory = ROOT / "target" / "reins-py-journal-check"
            directory.mkdir(parents=True, exist_ok=True)
            manifest = (
                '[package]\nname = "reins-py-journal-check"\nversion = "0.0.0"\nedition = "2021"\npublish = false\n\n'
                "[workspace]\n\n"
                f'[[bin]]\nname = "reins-py-journal-check"\npath = {json.dumps(str(source))}\n\n'
                "[dependencies]\n"
                f"reins-core = {{ path = {json.dumps(str(ROOT / 'core'))} }}\n"
                f"reins-protocol = {{ path = {json.dumps(str(ROOT / 'protocol'))} }}\n"
                'serde_json = "1"\n'
            )
            _write_if_changed(directory / "Cargo.toml", manifest)
            if not (directory / "Cargo.lock").exists():
                shutil.copyfile(ROOT / "Cargo.lock", directory / "Cargo.lock")
            build = subprocess.run(
                [cargo, "build", "--quiet", "--offline", "--manifest-path", str(directory / "Cargo.toml")],
                env={**os.environ, "CARGO_TARGET_DIR": str(ROOT / "target")},
                capture_output=True,
                text=True,
            )
            if build.returncode != 0:
                raise AssertionError(f"building the Rust script runner failed:\n{build.stderr}")
            _built["rust"] = str(ROOT / "target" / "debug" / "reins-py-journal-check")
    if _built["rust"] is None:
        pytest.skip(_problems["rust"])
    return _built["rust"]  # type: ignore[return-value]


def go_binary() -> str:
    """The Go helper, built once per session; skips the test when go is not available."""
    if "go" not in _built:
        _built["go"] = None
        go = shutil.which("go") or ("/usr/local/go/bin/go" if Path("/usr/local/go/bin/go").is_file() else None)
        if go is None:
            _problems["go"] = "go is not available: the cross-language journal test needs it to build the Go script runner"
        elif not (ROOT / "bindings" / "go" / "go.mod").is_file():
            _problems["go"] = "the Go binding is not at bindings/go"
        else:
            output = ROOT / "target" / "reins-py-journal-go" / "reins-py-journal-go"
            build = subprocess.run(
                [go, "build", "-o", str(output), "."],
                cwd=TESTS / "gojournal",
                env={**os.environ, "GOTOOLCHAIN": "local", "GOPROXY": "off", "GOWORK": "off", "GOFLAGS": "-mod=readonly"},
                capture_output=True,
                text=True,
            )
            if build.returncode != 0:
                raise AssertionError(f"building the Go script runner failed:\n{build.stderr}")
            _built["go"] = str(output)
    if _built["go"] is None:
        pytest.skip(_problems["go"])
    return _built["go"]  # type: ignore[return-value]


_typescript: list[str] | None = None
_typescript_problem = ""


def typescript_command() -> list[str] | None:
    """The command of the TypeScript script runner (``bindings/typescript/test/journal-helper.ts``, the
    TypeScript binding's scripts), run with node 22.18 or later; None, with :data:`_typescript_problem`
    saying why, when there is none."""
    global _typescript, _typescript_problem
    if _typescript is None and not _typescript_problem:
        node = shutil.which("node")
        helper = ROOT / "bindings" / "typescript" / "test" / "journal-helper.ts"
        if node is None:
            _typescript_problem = "node is not available: the TypeScript script runner is left out of the journal tests"
        elif not helper.is_file():
            _typescript_problem = f"the TypeScript binding's journal helper {helper} is not there"
        else:
            check = subprocess.run(
                [node, "-e", "const [a, b] = process.versions.node.split('.').map(Number); process.exit(a > 22 || (a === 22 && b >= 18) ? 0 : 1)"],
                capture_output=True,
            )
            if check.returncode == 0:
                _typescript = [node, str(helper)]
            else:
                _typescript_problem = "node is older than 22.18, which runs TypeScript without a build step"
    return _typescript


class Languages:
    """The Rust helper, the Go helper, the Python scripts and (with node 22.18 or later) the TypeScript helper,
    deciding together."""

    def __init__(self) -> None:
        self.rust = Helper("Rust", [rust_binary()])
        self.go = Helper("Go", [go_binary()])
        command = typescript_command()
        self.typescript = None if command is None else Helper("TypeScript", command)

    def deciders(self) -> list[tuple[str, Callable[[str, str], Decided]]]:
        deciders = [("Rust", self.rust.decide), ("Go", self.go.decide), ("Python", python_decide)]
        if self.typescript is not None:
            deciders.append(("TypeScript", self.typescript.decide))
        return deciders

    def decide_all(self, script: str, request: str) -> list[tuple[str, Decided]]:
        """Every language's decision; fails unless all agree. Rust's comes first."""
        decided = [(name, decide(script, request)) for name, decide in self.deciders()]
        reference = decided[0][1]
        for name, other in decided[1:]:
            assert same_decision(reference, other), (
                f"{script}: Rust and {name} disagree on\n{request[:600]}\nRust:   {reference!r:.3000}\n{name}: {other!r:.3000}"
            )
        return decided

    def close(self) -> None:
        self.rust.close()
        self.go.close()
        if self.typescript is not None:
            self.typescript.close()


Responder = Callable[[int, dict[str, Any]], str]


def journal_scenario(languages: Languages, script: str, input: str, respond: Responder) -> list[Decided]:
    """Drive a script through decide requests. At every step all languages decide the same request and
    must agree exactly; the next request carries the state of Rust, Go, Python and TypeScript in turn,
    verbatim."""
    state = "{}"
    event = '{"type":"start"}'
    decisions: list[Decided] = []
    for step in range(40):
        request = request_line(f"run/{step}", input, state, event)
        decided = languages.decide_all(script, request)
        first = decided[0][1]
        decisions.append(first)
        if first.error is not None:
            return decisions
        action = first.action()
        if action["type"] in ("finish", "fail"):
            return decisions
        state = decided[step % len(decided)][1].raw_state()
        event = respond(step, action)
    raise AssertionError(f"{script} did not end")
