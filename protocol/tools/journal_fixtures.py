#!/usr/bin/env python3
"""Write the script journal fixtures of protocol/fixtures/journal (README.md, sections 6.8 and 14).

    python3 protocol/tools/journal_fixtures.py          # rewrite the files
    python3 protocol/tools/journal_fixtures.py --check  # exit 1 when a file would change

The fixtures are conversations with a script controller that runs the reference script
`journal-echo` (section 6.8.8). This file plays both sides: a runtime that answers each proposed
action with a chosen event, and a script controller that follows section 6.8. It is a third
reading of that section, next to the Rust reference (`core/src/script.rs`) and the bindings, which
replay the files in their own tests; `validate.py` checks the files independently of this one.
After the files change, run `validate.py --write-manifest` to record their digests.
"""

from __future__ import annotations

import argparse
import copy
import hashlib
import json
import re
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from validate import canonical_json  # noqa: E402

JOURNAL = Path(__file__).resolve().parent.parent / "fixtures" / "journal"
DEFAULT_LIMIT = 1_048_576
NAME = re.compile(r"^[A-Za-z0-9_][A-Za-z0-9_.-]{0,127}$")
ID = re.compile(r"^[!-~]{1,200}$")
DIGEST = re.compile(r"^sha256:[0-9a-f]{64}$")
ENTRY_TYPES = ("model", "tool", "input", "checkpoint", "spawn", "join")
CHILD_MEMBERS = {"key", "controller", "input", "budget", "grants"}
BUDGET_COUNTS = ("max_steps", "max_tokens", "max_elapsed_ms", "max_concurrency")
EFFECT_CLASSES = ("fs.read", "fs.write", "exec", "net", "model")
DEFAULT_MCP_ROUNDS, MAX_MCP_ROUNDS = 8, 64


def digest(value) -> str:
    return "sha256:" + hashlib.sha256(canonical_json(value).encode("utf-8")).hexdigest()


def size(value) -> int:
    return len(canonical_json(value).encode("utf-8"))


class Failure(Exception):
    """A decide error: code internal with data.reason."""

    def __init__(self, reason: str, **data):
        super().__init__(reason)
        self.data = {"reason": reason, **data}


class Suspend(Exception):
    pass


# --------------------------------------------------------------------------- args digest (6.8.4)


def child_spec(value) -> bool:
    """Is `value` a child specification (section 6.4, ChildSpec)?"""
    if not isinstance(value, dict) or set(value) - CHILD_MEMBERS or "input" not in value:
        return False
    if not isinstance(value.get("key"), str) or not NAME.match(value["key"]):
        return False
    if "controller" in value and not (isinstance(value["controller"], str) and NAME.match(value["controller"])):
        return False
    if "budget" in value and not budget(value["budget"]):
        return False
    grants = value.get("grants", [])
    return isinstance(grants, list) and all(grant in EFFECT_CLASSES for grant in grants) \
        and len(set(grants)) == len(grants)


def number(value) -> bool:
    return isinstance(value, (int, float)) and not isinstance(value, bool)


def budget(value) -> bool:
    """Is `value` a Budget (common.schema.json): counts of at least 1 and a cost of at least 0?"""
    if not isinstance(value, dict) or set(value) - {*BUDGET_COUNTS, "max_cost_usd"}:
        return False
    counts = all(number(value[name]) and value[name] == int(value[name]) and value[name] >= 1
                 for name in BUDGET_COUNTS if name in value)
    return counts and ("max_cost_usd" not in value or (number(value["max_cost_usd"]) and value["max_cost_usd"] >= 0))


def action_args(kind: str, *, name=None, args=None, workspace=None, prompt=None, schema=None, label=None,
                children=None, runs=None):
    """The object whose digest is `args` of an entry, or Failure(bad_arguments)."""
    if kind in ("model", "tool"):
        if name is None or not isinstance(name, str) or not NAME.match(name):
            raise Failure("bad_arguments")
        if args is None:
            args = {}
        if not isinstance(args, dict):
            raise Failure("bad_arguments")
        keyed = dict(args)
        if kind == "tool" and workspace is not None:
            if not isinstance(workspace, str) or not ID.match(workspace):
                raise Failure("bad_arguments")
            keyed["\u0000workspace"] = workspace
        return args, keyed
    if kind == "input":
        if not isinstance(prompt, str):
            raise Failure("bad_arguments")
        keyed = {"prompt": prompt}
        if schema is not None:
            if not isinstance(schema, (dict, bool)):
                raise Failure("bad_arguments")
            keyed["schema"] = schema
        return None, keyed
    if kind == "checkpoint":
        if label is not None and not isinstance(label, str):
            raise Failure("bad_arguments")
        return None, {"label": label}
    if kind == "spawn":
        if not isinstance(children, list) or not children or not all(child_spec(child) for child in children):
            raise Failure("bad_arguments")
        return None, {"children": children}
    if kind == "join":
        if runs is None:
            return None, {}
        if not isinstance(runs, list) or not runs or len(set(map(str, runs))) != len(runs) \
                or not all(isinstance(run, str) and ID.match(run) for run in runs):
            raise Failure("bad_arguments")
        return None, {"runs": runs}
    raise ValueError(kind)


# --------------------------------------------------------------------------- the script controller (6.8)


def absent_if_null(value: dict, *names) -> dict:
    return {k: v for k, v in value.items() if not (k in names and v is None)}


def entry_from_event(event: dict, args: str) -> dict:
    entry = {k: v for k, v in event.items() if v is not None or k == "value"}
    entry["args"] = args
    return entry


def check_state(state: dict):
    if set(state) - {"journal", "pending"}:
        raise Failure("bad_journal")
    journal = state.get("journal", [])
    if not isinstance(journal, list):
        raise Failure("bad_journal")
    for entry in journal:
        if not isinstance(entry, dict) or entry.get("type") not in ENTRY_TYPES or not isinstance(entry.get("args"), str) \
                or not DIGEST.match(entry["args"]):
            raise Failure("bad_journal")
    if "pending" in state:
        pending = state["pending"]
        if not isinstance(pending, dict) or pending.get("type") not in ENTRY_TYPES or not isinstance(pending.get("args"), str) \
                or not DIGEST.match(pending["args"]):
            raise Failure("bad_journal")
    return list(journal), state.get("pending")


class Context:
    """What `journal-echo` calls: the replay of section 6.8.1."""

    def __init__(self, journal: list):
        self.journal = journal
        self.cursor = 0
        self.emits: list[dict] = []
        self.requested = None

    def perform(self, kind: str, name, keyed: dict, action: dict):
        args = digest(keyed)
        if self.cursor < len(self.journal):
            entry = self.journal[self.cursor]
            if entry.get("type") != kind or entry.get("name") != name or entry.get("args") != args:
                raise Failure("not_deterministic", step=self.cursor)
            self.cursor += 1
            return entry
        pending = {"type": kind, "args": args}
        if name is not None:
            pending["name"] = name
        self.requested = (action, pending)
        raise Suspend()

    def emit(self, name, value, has_value: bool):
        if not isinstance(name, str) or not NAME.match(name):
            raise Failure("bad_arguments")
        if self.cursor == len(self.journal):
            item = {"name": name}
            if has_value:
                item["data"] = value
            self.emits.append(item)


class ActionError(Exception):
    def __init__(self, error: dict):
        super().__init__(error.get("message"))
        self.error = error


def act(ctx: Context, step: dict) -> dict:
    """Perform the action of one step: `{"value", "evidence"?}` or `{"error"}`."""
    do = step["do"]
    if do in ("model", "tool"):
        args, keyed = action_args(do, name=step.get("name"), args=step.get("args"), workspace=step.get("workspace"))
        action = {"type": do, "name": step["name"], "args": args}
        if do == "tool" and step.get("workspace") is not None:
            action["workspace"] = step["workspace"]
        name = step["name"]
    elif do == "input":
        _, keyed = action_args(do, prompt=step.get("prompt"), schema=step.get("schema"))
        action = {"type": "input", "prompt": step["prompt"]}
        if step.get("schema") is not None:
            action["schema"] = step["schema"]
        name = None
    elif do == "checkpoint":
        _, keyed = action_args(do, label=step.get("label"))
        action = {"type": "checkpoint"}
        if step.get("label") is not None:
            action["label"] = step["label"]
        name = None
    elif do == "spawn":
        _, keyed = action_args(do, children=step.get("children"))
        action = {"type": "spawn", "children": step["children"]}
        name = None
    else:
        _, keyed = action_args(do, runs=step.get("runs"))
        action = {"type": "join"}
        if step.get("runs") is not None:
            action["runs"] = step["runs"]
        name = None
    entry = ctx.perform(do, name, keyed, action)
    if "error" in entry:
        return {"error": absent_if_null(entry["error"], "retryable", "data")}
    result = {"value": entry.get("value")}
    evidence = entry.get("evidence")
    if do == "tool" and evidence is not None:
        result["evidence"] = [absent_if_null(item, "summary", "workspace", "revision") for item in evidence]
    return result


def utf16_order(key: str):
    return key.encode("utf-16-be")


def input_requests(data: dict):
    """The continuation and the requests of an `input_required` failure, or None when they are not readable."""
    continuation, requests = data.get("continuation"), data.get("input_requests")
    if not isinstance(continuation, str) or not isinstance(requests, dict) or not requests:
        return None
    for request in requests.values():
        if not isinstance(request, dict):
            return None
        if request.get("kind") == "elicitation":
            schema = request.get("schema")
            if not isinstance(request.get("prompt"), str) or not (schema is None or isinstance(schema, (dict, bool))):
                return None
        elif request.get("kind") == "sampling":
            role = request.get("role")
            if not isinstance(role, str) or not NAME.match(role) or not isinstance(request.get("request"), dict):
                return None
        else:
            return None
    return continuation, requests


def mcp_call(ctx: Context, step: dict) -> dict:
    """The input loop of a tool of an MCP server (section 6.8.8): the outcome that ends it."""
    server, rounds = step.get("server"), step.get("max_rounds")
    rounds = DEFAULT_MCP_ROUNDS if rounds is None else min(max(rounds, 1), MAX_MCP_ROUNDS)
    outcome = act(ctx, {"do": "tool", "name": f"mcp.{server}.{step.get('tool')}", "args": step.get("args")})
    answered = 0
    while True:
        error = outcome.get("error")
        data = error.get("data") if error is not None else None
        if error is None or error.get("code") != "tool_failed" or not isinstance(data, dict) \
                or data.get("reason") != "input_required":
            return outcome
        if answered == rounds:
            return {"error": {"code": "blocked",
                              "message": f"the MCP server {server} kept asking for input after {rounds} rounds"}}
        readable = input_requests(data)
        if readable is None:
            return outcome
        continuation, requests = readable
        responses = {}
        for key in sorted(requests, key=utf16_order):
            request = requests[key]
            if request["kind"] == "elicitation":
                answer = act(ctx, {"do": "input", "prompt": request["prompt"], "schema": request.get("schema")})
            else:
                answer = act(ctx, {"do": "model", "name": request["role"], "args": request["request"]})
            if "error" in answer:
                return answer
            responses[key] = answer["value"]
        answered += 1
        outcome = act(ctx, {"do": "tool", "name": f"mcp.{server}",
                            "args": {"continuation": continuation, "responses": responses}})


def journal_echo(ctx: Context, task):
    """The reference script of section 6.8.8. Returns the ending action."""
    results = []
    for step in task["steps"]:
        do = step["do"]
        if do in ENTRY_TYPES or do == "mcp_call":
            result = mcp_call(ctx, step) if do == "mcp_call" else act(ctx, step)
            if "error" in result and step.get("on_error", "record") == "raise":
                raise ActionError(result["error"])
            results.append(result)
        elif do == "emit":
            ctx.emit(step.get("name"), step.get("value"), "value" in step)
        elif do == "success":
            action = {"type": "finish", "output": step["output"]}
            if step.get("workspace") is not None:
                if not ID.match(step["workspace"]):
                    raise Failure("bad_arguments")
                action["workspace"] = step["workspace"]
            return action
        elif do == "blocked":
            error = {"code": "blocked", "message": step["reason"]}
            data = step.get("data")
            if isinstance(data, dict):
                error["data"] = data
            elif data is not None:
                error["data"] = {"detail": data}
            return {"type": "fail", "error": error}
        elif do == "fail":
            return {"type": "fail", "error": step["error"]}
        else:
            raise ValueError(do)
    return {"type": "finish", "output": {"results": results}}


def decide(request: dict, limit: int):
    """A reply, or raises Failure."""
    state, event = request["state"], request["event"]
    journal, pending = check_state(state)
    if event["type"] == "start":
        if pending is not None:
            raise Failure("unexpected_event")
    elif pending is not None:
        if event["type"] != pending["type"] or event.get("name") != pending.get("name"):
            raise Failure("unexpected_event")
        journal.append(entry_from_event(event, pending["args"]))
    elif event["type"] == "finish" and "error" in event:
        return reply(request, {"journal": journal}, {"type": "fail", "error": event["error"]}, [], limit)
    else:
        raise Failure("unexpected_event")

    ctx = Context(journal)
    try:
        action = journal_echo(ctx, request["input"])
    except Suspend:
        action, new_pending = ctx.requested
        return reply(request, {"journal": journal, "pending": new_pending}, action, ctx.emits, limit)
    except ActionError as raised:
        action = {"type": "fail", "error": {"code": "blocked", "message": f"a script action failed: {raised.error['message']}",
                                            "data": {"cause": raised.error}}}
    if ctx.cursor < len(journal):
        raise Failure("not_deterministic", step=ctx.cursor)
    return reply(request, {"journal": journal}, action, ctx.emits, limit)


def reply(request: dict, state: dict, action: dict, emits: list, limit: int) -> dict:
    measured = size(state)
    if measured > limit:
        raise Failure("journal_limit", limit=limit, size=measured)
    out = {"v": 1, "id": request["id"], "state": state, "action": action}
    if emits:
        out["emit"] = emits
    return out


# --------------------------------------------------------------------------- conversations


class Run:
    """One run: requests built from the previous reply, events chosen by the caller."""

    def __init__(self, name: str, steps: list, limit: int = DEFAULT_LIMIT):
        self.name, self.input, self.limit = name, {"steps": steps}, limit
        self.revision = 0
        self.state: dict = {}
        self.lines: list[dict] = []

    def send(self, event: dict, state: dict | None = None):
        request = {"v": 1, "op": "decide", "id": f"{self.name}/{self.revision}", "run": self.name, "input": self.input,
                   "state": copy.deepcopy(self.state if state is None else state), "event": event}
        try:
            answer = decide(copy.deepcopy(request), self.limit)
        except Failure as failure:
            self.lines.append({"request": request, "error": {"code": "internal", "data": failure.data}})
            return None
        self.lines.append({"request": request, "reply": answer})
        self.revision += 1
        self.state = answer["state"]
        return answer


START = {"type": "start"}


def model(name, value=None, error=None):
    event = {"type": "model", "name": name}
    event.update({"error": error} if error is not None else {"value": value})
    return event


def tool(name, value=None, error=None, evidence=None):
    event = {"type": "tool", "name": name}
    event.update({"error": error} if error is not None else {"value": value})
    if evidence is not None:
        event["evidence"] = evidence
    return event


def entry(kind, name, keyed, **outcome):
    made = {"type": kind}
    if name is not None:
        made["name"] = name
    made["args"] = digest(keyed)
    made.update(outcome)
    return made


def fixtures() -> dict[str, tuple[list[dict], dict]]:
    """name -> (lines, extra manifest members)."""
    files: dict[str, tuple[list[dict], dict]] = {}

    run = Run("echo-model-tool", [
        {"do": "model", "name": "plan", "args": {"task": "Rename the function parse to read."}},
        {"do": "tool", "name": "fs.read", "args": {"path": "src/lib.rs"}},
        {"do": "success", "output": {"done": True}},
    ])
    run.send(START)
    run.send(model("plan", {"steps": ["read", "edit"]}))
    run.send(tool("fs.read", {"text": "pub fn parse() {}\n"}))
    files["echo-model-tool-success"] = (run.lines, {})

    run = Run("echo-emits", [
        {"do": "emit", "name": "echo.before", "value": 1},
        {"do": "model", "name": "plan", "args": {}},
        {"do": "emit", "name": "echo.between", "value": {"k": "v"}},
        {"do": "emit", "name": "echo.between-again", "value": [1, 2]},
        {"do": "tool", "name": "check", "args": {}},
        {"do": "emit", "name": "echo.after"},
    ])
    run.send(START)
    run.send(model("plan", "a plan"))
    run.send(tool("check", {"passed": True}))
    files["echo-emits"] = (run.lines, {})

    run = Run("echo-workspace", [
        {"do": "tool", "name": "fs.write", "args": {"path": "a.txt", "text": "hi\n"}, "workspace": "ws_2"},
        {"do": "tool", "name": "fs.list", "workspace": "ws_2"},
        {"do": "success", "output": {"ok": True}, "workspace": "ws_2"},
    ])
    run.send(START)
    run.send(tool("fs.write", {"written": True}))
    run.send(tool("fs.list", {"files": ["a.txt"]}))
    files["echo-named-workspace"] = (run.lines, {})

    run = Run("echo-input", [
        {"do": "checkpoint", "label": "before-question"},
        {"do": "input", "prompt": "Which ending?", "schema": {"type": "string", "enum": ["happy", "sad"]}},
        {"do": "checkpoint"},
        {"do": "input", "prompt": "Anything else?"},
    ])
    run.send(START)
    run.send({"type": "checkpoint", "value": {}})
    run.send({"type": "input", "value": "happy"})
    run.send({"type": "checkpoint", "value": {}})
    run.send({"type": "input", "value": None})
    files["echo-input-checkpoint"] = (run.lines, {})

    run = Run("echo-null-args", [
        {"do": "model", "name": "plan"},
        {"do": "tool", "name": "fs.list", "args": None},
        {"do": "model", "name": "plan", "args": {}},
    ])
    run.send(START)
    run.send(model("plan", None))
    run.send(tool("fs.list", []))
    run.send(model("plan", {"again": True}))
    files["echo-null-args"] = (run.lines, {})

    evidence = [{
        "name": "tests", "passed": True, "summary": "12 passed", "data": {"passed": 12},
        "call": "echo-errors/1/call", "effect": "echo-errors/1", "tool": "check", "workspace": "ws_1", "revision": "rev_3",
    }]
    run = Run("echo-errors", [
        {"do": "tool", "name": "fs.read", "args": {"path": "missing.txt"}},
        {"do": "tool", "name": "check", "args": {"suite": "unit"}, "on_error": "record"},
        {"do": "input", "prompt": "Continue?"},
    ])
    run.send(START)
    run.send(tool("fs.read", error={"code": "tool_failed", "message": "no such file", "retryable": False,
                                    "data": {"path": "missing.txt"}}))
    run.send(tool("check", {"passed": True}, evidence=evidence))
    run.send({"type": "input", "error": {"code": "request_expired", "message": "nobody answered"}})
    files["echo-error-recorded"] = (run.lines, {})

    run = Run("echo-raised", [
        {"do": "model", "name": "plan", "args": {}, "on_error": "raise"},
        {"do": "success", "output": "unreachable"},
    ])
    run.send(START)
    run.send(model("plan", error={"code": "model_failed", "message": "provider unavailable", "retryable": True}))
    files["echo-error-raised"] = (run.lines, {})

    run = Run("echo-gate", [
        {"do": "tool", "name": "check", "args": {}},
        {"do": "success", "output": {"ok": True}},
    ])
    run.send(START)
    run.send(tool("check", {"passed": False}))
    run.send({"type": "finish", "error": {"code": "verification_failed", "message": "required evidence is missing",
                                          "data": {"missing": ["tests"]}}})
    files["echo-gate-rejected"] = (run.lines, {})

    lines = []
    for name, steps in [
        ("echo-blocked-detail", [{"do": "blocked", "reason": "no tests to run", "data": "the suite is empty"}]),
        ("echo-blocked-object", [{"do": "blocked", "reason": "no tests to run", "data": {"suite": "unit"}}]),
        ("echo-blocked-bare", [{"do": "blocked", "reason": "no tests to run"}]),
        ("echo-fail", [{"do": "fail", "error": {"code": "x_echo_gave_up", "message": "gave up", "data": {"tries": 3}}}]),
        ("echo-success-in", [{"do": "emit", "name": "echo.done"}, {"do": "success", "output": [1, "two"], "workspace": "ws_2"}]),
    ]:
        run = Run(name, steps)
        run.send(START)
        lines += run.lines
    files["echo-endings"] = (lines, {})

    run = Run("echo-numbers", [
        {"do": "tool", "name": "echo", "args": {"half": 0.5, "big": 1e21, "small": 1e-7, "zero": -0.0, "one": 1.0,
                                                "text": "\u00e9\u2028<&>\U0001F600", "\ue000": 1, "\U0001F600": 2, "a": [3, 2, 1]}},
        {"do": "model", "name": "plan", "args": {"control": "\u0000\u001f\t\n\"\\/\u007f"}},
    ])
    run.send(START)
    run.send(tool("echo", {"x": 1e-7, "y": 100.0}))
    run.send(model("plan", "\U0001F600"))
    files["echo-numbers-unicode"] = (run.lines, {})

    # The JCS length of the state is exactly the limit (accepted) or one more (refused). The value
    # holds 1.0, which RFC 8785 writes as 1 and serde_json as 1.0, so the serde_json length differs.
    limit = 2048
    for name, extra in (("echo-limit-exact", 0), ("echo-limit-over", 1)):
        steps = [{"do": "model", "name": "plan", "args": {}}, {"do": "checkpoint", "label": "measured"}]
        probe = Run(name, steps, limit=10**9)
        probe.send(START)
        probe.send(model("plan", {"one": 1.0, "pad": ""}))
        base = size(probe.state)
        run = Run(name, steps, limit=limit)
        run.send(START)
        run.send(model("plan", {"one": 1.0, "pad": "x" * (limit - base + extra)}))
        files[name] = (run.lines, {"journal_limit": limit})

    # Tampered conversations: the state of the last request is not what the previous reply wrote.
    steps = [{"do": "model", "name": "plan", "args": {"v": 1}}, {"do": "tool", "name": "check", "args": {}}]
    run = Run("bad-drift", steps)
    run.send(START)
    run.send(model("plan", "p"))
    state = copy.deepcopy(run.state)
    state["journal"][0]["args"] = digest({"v": 2})
    run.send(tool("check", {"passed": True}), state=state)
    files["bad-not-deterministic"] = (run.lines, {})

    run = Run("bad-shorter", [{"do": "model", "name": "plan", "args": {}}])
    run.send(START)
    state = {"journal": [entry("model", "plan", {}, value="p")],
             "pending": {"type": "tool", "name": "check", "args": digest({})}}
    run.send(tool("check", {"passed": True}), state=state)
    files["bad-script-shorter"] = (run.lines, {})

    run = Run("bad-start", [{"do": "model", "name": "plan", "args": {}}])
    run.send(START)
    run.send(START)
    files["bad-start-with-pending"] = (run.lines, {})

    run = Run("bad-no-pending", [{"do": "success", "output": {"ok": True}}])
    run.send(START)
    run.send(model("plan", "late"))
    files["bad-event-without-pending"] = (run.lines, {})

    run = Run("bad-mismatch", [{"do": "model", "name": "plan", "args": {}}])
    run.send(START)
    run.send(tool("plan", {"passed": True}))
    run.send(model("coder", "p"))
    files["bad-event-mismatch"] = (run.lines, {})

    run = Run("bad-shape", [{"do": "model", "name": "plan", "args": {}}])
    run.send(START)
    run.send(model("plan", "p"), state={"journal": {"0": entry("model", "plan", {}, value="p")}})
    run.send(model("plan", "p"), state={"journal": ["not an entry"], "pending": run.state["pending"]})
    run.send(model("plan", "p"), state={"journal": [], "pending": {"type": "model", "name": "plan", "args": "sha256:00"}})
    run.send(model("plan", "p"), state={"journal": [], "pending": {"type": "finish", "args": digest({})}})
    files["bad-journal-shape"] = (run.lines, {})

    run = Run("bad-extra", [{"do": "model", "name": "plan", "args": {}}])
    run.send(START)
    state = copy.deepcopy(run.state)
    state["notes"] = "kept by mistake"
    run.send(model("plan", "p"), state=state)
    files["bad-extra-member"] = (run.lines, {})

    lines = []
    for name, steps in [
        ("echo-args-string", [{"do": "tool", "name": "fs.read", "args": "src/lib.rs"}]),
        ("echo-args-array", [{"do": "model", "name": "plan", "args": [1]}]),
        ("echo-bad-name", [{"do": "model", "name": "not a name", "args": {}}]),
        ("echo-bad-workspace", [{"do": "tool", "name": "fs.read", "args": {}, "workspace": "not a workspace"}]),
        ("echo-bad-emit", [{"do": "emit", "name": ".hidden"}]),
    ]:
        run = Run(name, steps)
        run.send(START)
        lines += run.lines
    files["echo-bad-arguments"] = (lines, {})
    files.update(children_fixtures())
    files.update(mcp_fixtures())
    files.update(structured_fixtures())
    files.update(helper_fixtures())
    return files


def spawned(run: str, *keys) -> dict:
    """A `spawn` event: the children of the first decision of `run` (section 6.4: `<effect>/<key>`)."""
    return {"type": "spawn", "value": {"children": [{"key": key, "run": f"{run}/0/{key}"} for key in keys]}}


def children_fixtures() -> dict[str, tuple[list[dict], dict]]:
    """Section 6.8.9: `spawn` and `join` entries (revision 1.4, phase 3)."""
    files: dict[str, tuple[list[dict], dict]] = {}
    run = Run("echo-children", [
        {"do": "spawn", "children": [
            {"key": "lexer", "input": {"part": "lexer"}},
            {"key": "ast", "controller": "reviewer", "input": {"part": "ast"},
             "budget": {"max_steps": 20, "max_cost_usd": 0.5}, "grants": ["fs.read", "fs.write"]},
        ]},
        {"do": "join", "runs": ["echo-children/0/lexer"]},
        {"do": "join"},
    ])
    run.send(START)
    run.send(spawned("echo-children", "lexer", "ast"))
    run.send({"type": "join", "value": {"children": [{
        "key": "lexer", "run": "echo-children/0/lexer", "status": "completed", "output": {"tokens": 12},
        "diffs": [{"ref": "diff_4", "workspace": "ws_1", "base_revision": "rev_1", "revision": "rev_2", "bytes": 120,
                   "digest": digest({"diff": "lexer"}),
                   "files": [{"path": "lexer.py", "change": "modified"}, {"path": "tokens.py", "change": "added"}]}],
        "evidence": [{"name": "tests", "passed": True, "summary": "12 passed", "data": {"passed": 12},
                      "call": "call_2", "effect": "echo-children/0/lexer/1", "tool": "check", "workspace": "ws_1",
                      "revision": "rev_2"}],
    }]}})
    run.send({"type": "join", "value": {"children": [{
        "key": "ast", "run": "echo-children/0/ast", "status": "failed", "diffs": [], "evidence": [],
        "error": {"code": "budget_exceeded", "message": "the child used all 20 steps",
                  "data": {"limit": "max_steps", "max": 20, "used": 20}},
    }]}})
    files["echo-spawn-join"] = (run.lines, {})

    run = Run("echo-refused", [
        {"do": "spawn", "children": [{"key": "a", "input": 1}, {"key": "a", "input": 2}]},
        {"do": "join", "runs": ["elsewhere/0/x"]},
        {"do": "spawn", "children": [{"key": "b", "input": None}], "on_error": "raise"},
    ])
    run.send(START)
    run.send({"type": "spawn", "error": {"code": "validation_failed", "message": "two children have the key a",
                                         "data": {"stage": "input", "path": "/children/1/key", "reason": "duplicate_key"}}})
    run.send({"type": "join", "error": {"code": "validation_failed", "message": "elsewhere/0/x is not a child of this run",
                                        "data": {"stage": "input", "path": "/runs/0", "reason": "not_a_child"}}})
    run.send({"type": "spawn", "error": {"code": "validation_failed", "message": "a child would be 3 levels deep; the bound is 2",
                                         "data": {"stage": "input", "path": "", "reason": "fan_out",
                                                  "bound": "children.depth", "limit": 2, "size": 3}}})
    files["echo-spawn-join-refused"] = (run.lines, {})

    # Duplicate keys are the runtime's `duplicate_key`, not the script's bad_arguments (above).
    lines = []
    for name, steps in [
        ("echo-spawn-none", [{"do": "spawn", "children": []}]),
        ("echo-join-none", [{"do": "join", "runs": []}]),
        ("echo-join-twice", [{"do": "join", "runs": ["echo-join-twice/0/a", "echo-join-twice/0/a"]}]),
        # A child the schema of ChildSpec refuses (section 6.4): a budget member below its minimum,
        # or a side-effect class granted twice. Only values every binding's typed API can hold.
        ("echo-spawn-bad-budget", [{"do": "spawn", "children": [
            {"key": "a", "input": {}}, {"key": "b", "input": {}, "budget": {"max_cost_usd": -1}}]}]),
        ("echo-spawn-grant-twice", [{"do": "spawn", "children": [
            {"key": "a", "input": {}, "grants": ["net", "net"]}]}]),
    ]:
        run = Run(name, steps)
        run.send(START)
        lines += run.lines
    files["echo-spawn-join-bad-arguments"] = (lines, {})

    run = Run("bad-children", [
        {"do": "spawn", "children": [{"key": "a", "input": {"n": 1}}]},
        {"do": "join"},
    ])
    run.send(START)
    run.send(spawned("bad-children", "a"))
    state = copy.deepcopy(run.state)
    state["journal"][0]["args"] = digest({"children": [{"key": "a", "input": {"n": 2}}]})
    run.send({"type": "join", "value": {"children": []}}, state=state)
    files["bad-children-not-deterministic"] = (run.lines, {})
    return files


CONTINUATION = "mc_" + "0" * 31


def input_required(rounds: int, requests: dict, continuation=None) -> dict:
    data = {"server": "tracker", "tool": "create_issue", "reason": "input_required", "expires_in_ms": 86_400_000,
            "input_requests": requests}
    if continuation is not False:
        data["continuation"] = continuation or f"{CONTINUATION}{rounds}"
    return tool("mcp.tracker.create_issue" if rounds == 1 else "mcp.tracker",
                error={"code": "tool_failed", "message": "the MCP tool create_issue of the server tracker needs input "
                       "before it can complete", "data": data})


def elicit(prompt: str) -> dict:
    return {"kind": "elicitation", "mode": "form", "prompt": f"The MCP server tracker asks: {prompt}",
            "schema": {"type": "object", "required": ["action"], "properties": {"action": {"enum": ["accept", "decline"]}}}}


def mcp_fixtures() -> dict[str, tuple[list[dict], dict]]:
    """Section 6.8.8, `mcp_call`: the input loop of a tool of an MCP server (revision 1.4, phase 3)."""
    files: dict[str, tuple[list[dict], dict]] = {}
    call = {"do": "mcp_call", "server": "tracker", "tool": "create_issue", "args": {"title": "Crash on start"}}
    run = Run("echo-mcp", [call])
    run.send(START)
    # The keys are answered in RFC 8785 order: "confirm" before "draft".
    run.send(input_required(1, {
        "draft": {"kind": "sampling", "role": "writer",
                  "request": {"messages": [{"role": "user", "content": "Describe the crash."}], "max_tokens": 256}},
        "confirm": elicit("Which project?"),
    }))
    run.send({"type": "input", "value": {"action": "accept", "content": {"project": "core"}}})
    run.send(model("writer", {"text": "The program stops before its first screen."}))
    # By UTF-16 code units U+1F600 (a surrogate pair from U+D83D) comes before U+E000.
    run.send(input_required(2, {"\ue000": elicit("File it now?"), "\U0001F600": elicit("Add a label?")}))
    run.send({"type": "input", "value": {"action": "accept"}})
    run.send({"type": "input", "value": {"action": "decline"}})
    run.send(tool("mcp.tracker", {"issue": 42}))
    files["echo-mcp-call"] = (run.lines, {})

    lines = []
    run = Run("echo-mcp-rounds", [{**call, "max_rounds": 2}])
    run.send(START)
    run.send(input_required(1, {"q": elicit("Which project?")}))
    run.send({"type": "input", "value": {"action": "accept"}})
    run.send(input_required(2, {"q": elicit("Which project, really?")}))
    run.send({"type": "input", "value": {"action": "accept"}})
    run.send(input_required(3, {"q": elicit("Which project, once more?")}))
    lines += run.lines
    run = Run("echo-mcp-unreadable", [call, {**call, "tool": "close_issue"}])
    run.send(START)
    run.send(input_required(1, {"q": elicit("Which project?")}, continuation=False))
    run.send(tool("mcp.tracker.close_issue", error={"code": "tool_failed", "message": "no such issue",
                                                    "data": {"reason": "not_found"}}))
    lines += run.lines
    run = Run("echo-mcp-input-error", [{**call, "on_error": "raise"}])
    run.send(START)
    run.send(input_required(1, {"q": elicit("Which project?")}))
    run.send({"type": "input", "error": {"code": "request_expired", "message": "nobody answered"}})
    lines += run.lines
    files["echo-mcp-call-ends"] = (lines, {})
    return files


def structured_request(fields, name: str, schema) -> dict:
    """The `args` of `ctx.structured(role, name, fields, schema)` (section 7.7, revision 1.4)."""
    return {"messages": [{"role": "user", "content": canonical_json(fields)}],
            "structured": {"name": name, "schema": schema}}


STRUCTURED_FIELDS = {"title": "Rename parse to read", "files": ["src/lib.rs", "src/main.rs"]}
STRUCTURED_SCHEMA = {
    "type": "object",
    "properties": {"risk": {"enum": ["low", "high"]}, "steps": {"type": "array", "items": {"type": "string"}}},
    "required": ["risk", "steps"],
}


def structured_fixtures() -> dict[str, tuple[list[dict], dict]]:
    """Section 6.8.3: a structured model call is an ordinary `model` entry (revision 1.4, phase 4)."""
    files: dict[str, tuple[list[dict], dict]] = {}
    request = structured_request(STRUCTURED_FIELDS, "plan", STRUCTURED_SCHEMA)
    run = Run("echo-structured", [
        {"do": "model", "name": "planner", "args": request},
        {"do": "model", "name": "reviewer", "args": structured_request({"risk": "low"}, "verdict", {"type": "boolean"})},
    ])
    run.send(START)
    run.send(model("planner", {"text": "", "tool_calls": [], "stop": "end",
                               "usage": {"input_tokens": 61, "output_tokens": 19},
                               "structured": {"risk": "low", "steps": ["rename", "test"]}}))
    run.send(model("reviewer", error={
        "code": "validation_failed", "message": "the role reviewer has no model with the feature structured",
        "data": {"stage": "input", "path": "/structured", "reason": "unsupported_feature", "feature": "structured"}}))
    files["echo-structured"] = (run.lines, {})
    return files


def ask_request(method: str, fields: dict) -> dict:
    """The `args` of the ask helper (`ctx.model(role).<method>(**fields)` in Python, `ctx.Ask(role, method,
    fields)` in Go, `ctx.model(role).ask(method, fields)` in TypeScript; section 6.8.3, the structured tool
    convention): one user message with the RFC 8785 JSON of the fields and one offered tool named after the
    method."""
    return {"messages": [{"role": "user", "content": canonical_json(fields)}],
            "tools": [{"name": method, "description": f"Answer the request by calling {method} with the result.",
                       "input_schema": {"type": "object"}}]}


ASK_FIELDS = {"title": "Rename parse to read", "files": ["src/lib.rs", "src/main.rs"], "budget": 3,
              "note": "na\u00efve \u2713 \U0001F600", "ratio": 0.5, "cmp": "a<b & c>d"}
TRIAL_PATCH = ("--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1 +1 @@\n-pub fn parse() {}\n+pub fn read() {}\n")
TRIAL_WORKSPACE = "ws_2"


def helper_fixtures() -> dict[str, tuple[list[dict], dict]]:
    """The journal the script helpers write (section 6.8.3): an ask, then a trial that forks the run's workspace,
    applies a patch to the fork, runs a check there and is discarded. `journal-echo` plays the same actions, so
    every binding replays it, and each binding's helpers must write exactly these requests and digests."""
    files: dict[str, tuple[list[dict], dict]] = {}
    run = Run("echo-trial-ask", [
        {"do": "model", "name": "planner", "args": ask_request("plan", ASK_FIELDS)},
        {"do": "tool", "name": "workspace.fork", "args": {}},
        {"do": "tool", "name": "workspace.apply_patch", "args": {"patch": TRIAL_PATCH}, "workspace": TRIAL_WORKSPACE},
        {"do": "tool", "name": "check", "args": {}, "workspace": TRIAL_WORKSPACE},
        {"do": "tool", "name": "workspace.discard", "args": {}, "workspace": TRIAL_WORKSPACE},
    ])
    run.send(START)
    run.send(model("planner", {"text": "", "stop": "tool_use", "usage": {"input_tokens": 70, "output_tokens": 12},
                               "tool_calls": [{"id": "call_1", "name": "other", "args": {"wrong": True}},
                                              {"id": "call_2", "name": "plan", "args": {"steps": ["rename", "test"]}}]}))
    run.send(tool("workspace.fork", {"workspace": TRIAL_WORKSPACE}))
    run.send(tool("workspace.apply_patch", {"files": ["src/lib.rs"]}))
    run.send(tool("check", error={"code": "tool_failed", "message": "1 test failed", "data": {"reason": "check_failed"}}))
    run.send(tool("workspace.discard", {"discarded": TRIAL_WORKSPACE}))
    files["echo-trial-ask"] = (run.lines, {})
    return files


def args_digests() -> list[dict]:
    cases = [
        {"type": "model", "name": "plan", "args": None},
        {"type": "model", "name": "plan", "args": {}},
        {"type": "tool", "name": "fs.read", "args": {"path": "src/lib.rs"}},
        {"type": "tool", "name": "edit", "args": {"z": True, "a": {"b": [1, 2, {"c": None}], "": "empty"}}},
        {"type": "tool", "name": "echo", "args": {"half": 0.5, "big": 1e21, "small": 1e-7, "zero": -0.0, "one": 1.0, "n": -12}},
        {"type": "tool", "name": "echo", "args": {"text": "\u00e9\u2028<&>\U0001F600", "\ue000": 1, "\U0001F600": 2}},
        {"type": "model", "name": "plan", "args": {"control": "\u0000\u001f\b\f\t\n\r\"\\/\u007f"}},
        {"type": "tool", "name": "fs.write", "args": {"path": "a.txt"}, "workspace": "ws_2"},
        {"type": "tool", "name": "fs.list", "args": None, "workspace": "ws_1"},
        {"type": "input", "prompt": "Which ending?"},
        {"type": "input", "prompt": "Which ending?", "schema": {"type": "string", "enum": ["happy", "sad"]}},
        {"type": "input", "prompt": "", "schema": True},
        {"type": "checkpoint", "label": "after-plan"},
        {"type": "checkpoint"},
        {"type": "spawn", "children": [{"key": "lexer", "input": {"part": "lexer"}}]},
        {"type": "spawn", "children": [{"key": "ast", "controller": "reviewer", "input": None,
                                        "budget": {"max_steps": 20, "max_cost_usd": 0.5}, "grants": ["fs.read"]},
                                       {"key": "lexer", "input": [1, "\u00e9"]}]},
        {"type": "join", "runs": ["port/3/lexer", "port/3/ast"]},
        {"type": "join"},
        {"type": "model", "name": "planner", "args": structured_request(STRUCTURED_FIELDS, "plan", STRUCTURED_SCHEMA)},
        {"type": "model", "name": "planner", "args": ask_request("plan", ASK_FIELDS)},
        {"type": "model", "name": "planner", "args": ask_request("verdict", {})},
        {"type": "tool", "name": "workspace.fork", "args": {}},
        {"type": "tool", "name": "workspace.apply_patch", "args": {"patch": TRIAL_PATCH}, "workspace": TRIAL_WORKSPACE},
        {"type": "tool", "name": "workspace.discard", "args": {}, "workspace": TRIAL_WORKSPACE},
    ]
    for case in cases:
        kind = case["type"]
        _, keyed = action_args(kind, name=case.get("name"), args=case.get("args"), workspace=case.get("workspace"),
                               prompt=case.get("prompt"), schema=case.get("schema"), label=case.get("label"),
                               children=case.get("children"), runs=case.get("runs"))
        case["digest"] = digest(keyed)
    return cases


def render_lines(lines: list[dict]) -> str:
    return "".join(json.dumps(line, separators=(",", ":")) + "\n" for line in lines)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--check", action="store_true", help="report files that would change; write nothing")
    options = parser.parse_args()
    wanted = {f"{name}.jsonl": render_lines(lines) for name, (lines, _) in fixtures().items()}
    wanted["args-digests.json"] = "[\n" + ",\n".join("  " + json.dumps(case) for case in args_digests()) + "\n]\n"
    stale = sorted(name for name, text in wanted.items()
                   if not (JOURNAL / name).exists() or (JOURNAL / name).read_text(encoding="utf-8") != text)
    extra = sorted(path.name for path in JOURNAL.glob("*") if path.name not in wanted) if JOURNAL.exists() else []
    if options.check:
        for name in stale:
            print(f"fixtures/journal/{name} is out of date")
        for name in extra:
            print(f"fixtures/journal/{name} is not written by this tool")
        return 1 if stale or extra else 0
    JOURNAL.mkdir(parents=True, exist_ok=True)
    for name in stale:
        (JOURNAL / name).write_text(wanted[name], encoding="utf-8")
        print(f"wrote fixtures/journal/{name}")
    return 0


def manifest_entries() -> dict[str, dict]:
    """The extra members of each file's MANIFEST entry (`journal_limit`)."""
    return {f"{name}.jsonl": extra for name, (_, extra) in fixtures().items()}


if __name__ == "__main__":
    sys.exit(main())
