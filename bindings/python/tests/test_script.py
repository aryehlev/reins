"""The Python script controller on its own: the plan's ``port_package`` API, and what only Python scripts
can do wrong. The journal format itself is checked against Rust and Go in test_script_journal.py."""

from __future__ import annotations

import asyncio
from typing import Any, Callable

import pytest

import reins
from reins import _json, _schema
from reins.served import DecideCall, Decision

Responder = Callable[[dict[str, Any]], dict[str, Any]]


def decide(script: reins.Script, state: Any, event: dict[str, Any], input: Any = None) -> Decision:
    """One decide request, with the state through its wire form."""
    state = _json.loads(_json.dumps_text(state))
    return script.decide_now(DecideCall.from_json({"id": "run_1/1", "run": "run_1", "input": input, "state": state, "event": event}))


def drive(script: reins.Script, input: Any, respond: Responder, steps: int = 30) -> list[Decision]:
    """Decide until the script finishes or fails; every action gets the event respond gives."""
    state: Any = {}
    event: dict[str, Any] = {"type": "start"}
    decisions = []
    for _ in range(steps):
        decision = decide(script, state, event, input)
        decisions.append(decision)
        reply = {"v": 1, "id": "run_1/1", "state": decision.state, "action": decision.action.to_json()}
        if decision.emit:
            reply["emit"] = [item.to_json() for item in decision.emit]
        _schema.default().check(_schema.definition("controller.schema.json", "DecideReply"), _json.loads(_json.dumps_text(reply)))
        if decision.action.type in ("finish", "fail"):
            return decisions
        state = decision.state
        event = respond(decision.action.to_json())
    raise AssertionError("the script did not end")


async def port_package(ctx: reins.ScriptContext, package: str) -> reins.Outcome:
    baseline = await ctx.tool("capture_go", package=package)
    feedback = None
    for attempt in range(3):
        patch = await ctx.model("editor").propose_patch(package=package, baseline=baseline, feedback=feedback)
        async with ctx.workspace.trial(patch) as trial:
            report = await trial.tool("parity", baseline=baseline)
            await ctx.emit("parity.checked", report.summary)
            if report.passed:
                return ctx.success(diff=trial.diff, evidence=report)
            feedback = report.smallest_mismatch
    return ctx.blocked(reason="parity_failed", evidence=feedback)


def port_responder(passes_on: int) -> tuple[Responder, list[dict[str, Any]]]:
    seen: list[dict[str, Any]] = []
    forks = [0]

    def respond(action: dict[str, Any]) -> dict[str, Any]:
        seen.append(action)
        name = action.get("name")
        if action["type"] == "model":
            attempt = sum(1 for item in seen if item["type"] == "model")
            return {
                "type": "model",
                "name": name,
                "value": {
                    "text": "",
                    "tool_calls": [{"id": f"c{attempt}", "name": "propose_patch", "args": {"patch": f"patch {attempt}"}}],
                    "stop": "tool_use",
                },
            }
        if name == "capture_go":
            return {"type": "tool", "name": name, "value": {"funcs": ["Upper", "Lower"]}}
        if name == "workspace.fork":
            forks[0] += 1
            return {"type": "tool", "name": name, "value": {"workspace": f"ws_{forks[0] + 1}"}}
        if name == "workspace.apply_patch":
            return {"type": "tool", "name": name, "value": {"applied": True}}
        if name == "parity":
            passed = forks[0] == passes_on
            value = {"passed": passed, "summary": f"attempt {forks[0]}", "smallest_mismatch": None if passed else f"Upper differs {forks[0]}"}
            evidence = [{"name": "parity", "passed": passed, "call": "c", "effect": "run_1/9", "tool": "parity", "workspace": action["workspace"], "revision": "rev_1"}]
            return {"type": "tool", "name": name, "value": value, "evidence": evidence}
        raise AssertionError(action)

    return respond, seen


def test_the_port_package_script_of_the_plan() -> None:
    respond, seen = port_responder(passes_on=2)
    decisions = drive(reins.Script(port_package), {"package": "strings"}, respond)
    kinds = [(item["type"], item.get("name"), item.get("workspace")) for item in seen]
    assert kinds == [
        ("tool", "capture_go", None),
        ("model", "editor", None),
        ("tool", "workspace.fork", None),
        ("tool", "workspace.apply_patch", "ws_2"),
        ("tool", "parity", "ws_2"),
        ("model", "editor", None),
        ("tool", "workspace.fork", None),
        ("tool", "workspace.apply_patch", "ws_3"),
        ("tool", "parity", "ws_3"),
    ]
    assert seen[0]["args"] == {"package": "strings"}
    assert seen[3]["args"] == {"patch": "patch 1"}
    # A structured model request: one user message (the fields), one offered tool named after the method.
    request = seen[1]["args"]
    _schema.default().check(_schema.definition("model.schema.json", "ChatRequest"), request)
    assert [tool["name"] for tool in request["tools"]] == ["propose_patch"]
    assert _json.loads(request["messages"][0]["content"]) == {"baseline": {"funcs": ["Upper", "Lower"]}, "feedback": None, "package": "strings"}
    assert _json.loads(seen[5]["args"]["messages"][0]["content"])["feedback"] == "Upper differs 1"
    # Emits go out with the decision after the step that produced them, once.
    emitted = [[item.to_json() for item in decision.emit] for decision in decisions]
    assert emitted[5] == [{"name": "parity.checked", "data": "attempt 1"}]
    assert sum(len(items) for items in emitted) == 2
    last = decisions[-1].action.to_json()
    assert last == {
        "type": "finish",
        "output": {"diff": {"workspace": "ws_3"}, "evidence": {"passed": True, "summary": "attempt 2", "smallest_mismatch": None}},
        "workspace": "ws_3",
    }


def test_the_port_package_script_gives_up() -> None:
    respond, _ = port_responder(passes_on=99)
    decisions = drive(reins.Script(port_package), {"package": "strings"}, respond)
    assert decisions[-1].action.to_json() == {
        "type": "fail",
        "error": {"code": "blocked", "message": "parity_failed", "data": {"reason": "parity_failed", "evidence": "Upper differs 3"}},
    }


def test_a_model_that_does_not_call_the_method() -> None:
    async def script(ctx: reins.ScriptContext) -> reins.Outcome:
        answer = await ctx.model("editor").propose_patch(package="p")
        return ctx.success(answer)

    decisions = drive(reins.Script(script), {}, lambda action: {"type": "model", "name": "editor", "value": {"text": "no", "tool_calls": []}})
    error = decisions[-1].action.error
    assert error is not None and error.code == "blocked"
    assert error.message == "a script action failed: the model role editor did not call propose_patch"
    assert error.data == {"cause": {"code": "validation_failed", "message": "the model role editor did not call propose_patch"}}


def test_arguments_from_keywords_and_parameters_from_the_task() -> None:
    async def script(ctx: reins.ScriptContext, path: str, limit: int = 3) -> reins.Outcome:
        out = await ctx.tool("workspace.read", {"path": path}, limit=limit)
        role = await ctx.model("coder")
        return ctx.success(text=out.text, role=role, limit=limit)

    seen: list[dict[str, Any]] = []

    def respond(action: dict[str, Any]) -> dict[str, Any]:
        seen.append(action)
        return {"type": action["type"], "name": action["name"], "value": {"text": "hello"}}

    decisions = drive(reins.Script(script), {"path": "a.txt"}, respond)
    assert seen[0]["args"] == {"path": "a.txt", "limit": 3}
    assert seen[1]["args"] == {}
    assert decisions[-1].action.output == {"text": "hello", "role": {"text": "hello"}, "limit": 3}

    with pytest.raises(reins.Error) as missing:
        decide(reins.Script(script), {}, {"type": "start"}, {"other": 1})
    assert missing.value.code == "internal" and "path" in missing.value.message


def test_awaiting_something_other_than_the_context() -> None:
    async def script(ctx: reins.ScriptContext) -> reins.Outcome:
        await asyncio.sleep(0)
        return ctx.success(None)

    with pytest.raises(reins.Error) as failure:
        decide(reins.Script(script), {}, {"type": "start"})
    assert failure.value.code == "internal"
    assert failure.value.message == "the script awaited something other than its context; scripts may only await ctx calls"


def test_a_script_that_raises_or_returns_nothing() -> None:
    async def raises(ctx: reins.ScriptContext) -> reins.Outcome:
        raise ValueError("a script bug")

    async def returns_nothing(ctx: reins.ScriptContext) -> Any:
        return None

    with pytest.raises(reins.Error, match="the script raised ValueError: a script bug"):
        decide(reins.Script(raises), {}, {"type": "start"})
    with pytest.raises(reins.Error, match="the script returned no outcome"):
        decide(reins.Script(returns_nothing), {}, {"type": "start"})
    with pytest.raises(TypeError):
        reins.Script(lambda ctx: None)  # type: ignore[arg-type]


def test_a_suspension_cannot_be_caught_and_finally_blocks_add_nothing() -> None:
    log: list[str] = []

    async def script(ctx: reins.ScriptContext) -> reins.Outcome:
        try:
            await ctx.model("coder", {"n": 1})
        except Exception:  # noqa: BLE001 - the script tries to swallow the suspension
            log.append("caught")
            return ctx.success("swallowed")
        finally:
            ctx.emit("x_finally")
            log.append("finally")
        return ctx.success("done")

    decision = decide(reins.Script(script), {}, {"type": "start"})
    assert decision.action.type == "model" and decision.emit == []
    assert log == ["finally"]


def test_finally_blocks_that_raise_while_the_script_is_suspended_are_ignored() -> None:
    # Suspending closes the coroutine: a finally block that reads the result of the suspended action, or
    # raises a reins.Error of its own, must not fail the decision. Rust drops a suspended future and
    # TypeScript never settles its promise, so the same script works there.
    async def reads_unbound(ctx: reins.ScriptContext) -> reins.Outcome:
        try:
            out = await ctx.tool("a", {})
        finally:
            ctx.emit("done", {"value": out.value})  # noqa: F821 - unbound while suspended
        return ctx.success(out.value)

    async def raises_error(ctx: reins.ScriptContext) -> reins.Outcome:
        try:
            out = await ctx.tool("a", {})
        finally:
            raise reins.Error("x_cleanup", "cleanup failed")
        return ctx.success(out.value)  # pragma: no cover - the finally block always raises

    async def awaits_in_finally(ctx: reins.ScriptContext) -> reins.Outcome:
        try:
            out = await ctx.tool("a", {})
        finally:
            await ctx.tool("b", {})
        return ctx.success(out.value)

    class Cleanup:
        async def __aenter__(self) -> "Cleanup":
            return self

        async def __aexit__(self, *exc: object) -> None:
            raise ValueError("the context manager's cleanup failed")

    async def exits_badly(ctx: reins.ScriptContext) -> reins.Outcome:
        async with Cleanup():
            out = await ctx.tool("a", {})
        return ctx.success(out.value)

    for script in (reads_unbound, raises_error, awaits_in_finally, exits_badly):
        decision = decide(reins.Script(script), {}, {"type": "start"})
        assert decision.action.to_json() == {"type": "tool", "name": "a", "args": {}}, script.__name__
        assert decision.emit == [], script.__name__
    # Once the action's outcome is journaled, the finally block runs for real: its emit is recorded.
    first = decide(reins.Script(reads_unbound), {}, {"type": "start"})
    second = decide(reins.Script(reads_unbound), first.state, {"type": "tool", "name": "a", "value": 7})
    assert second.action.to_json() == {"type": "finish", "output": 7}
    assert [(item.name, item.data) for item in second.emit] == [("done", {"value": 7})]
    # A reins.Error raised by a finally block once the script really ends is still its outcome: blocked.
    ended = decide(reins.Script(raises_error), first.state, {"type": "tool", "name": "a", "value": 7})
    assert ended.action.to_json()["error"]["code"] == "blocked"


def test_an_escaping_action_error_blocks_the_run() -> None:
    async def script(ctx: reins.ScriptContext) -> reins.Outcome:
        await ctx.tool("read", {})
        return ctx.success(None)

    script_controller = reins.Script(script)
    first = decide(script_controller, {}, {"type": "start"})
    failed = decide(
        script_controller,
        first.state,
        {"type": "tool", "name": "read", "error": {"code": "x_gone", "message": "gone", "data": {"path": "a"}}},
    )
    assert failed.action.to_json() == {
        "type": "fail",
        "error": {
            "code": "blocked",
            "message": "a script action failed: gone",
            "data": {"cause": {"code": "x_gone", "message": "gone", "data": {"path": "a"}}},
        },
    }
    assert failed.state["journal"][0]["args"] == _json.args_hash({})


def test_a_finish_the_gate_rejected() -> None:
    async def script(ctx: reins.ScriptContext) -> reins.Outcome:
        return ctx.success(None)

    decision = decide(
        reins.Script(script),
        {"journal": []},
        {"type": "finish", "error": {"code": "verification_failed", "message": "no evidence"}},
    )
    assert decision.action.to_json() == {"type": "fail", "error": {"code": "verification_failed", "message": "no evidence"}}
    assert decision.state == {"journal": []}


def test_the_journal_limit_and_capabilities() -> None:
    async def script(ctx: reins.ScriptContext) -> reins.Outcome:
        await ctx.model("coder", {"text": "x" * 2000})
        return ctx.success(None)

    # A bound below 1 KiB is raised to 1 KiB (section 6.8.7).
    small = reins.Script(script).with_journal_limit(100)
    assert small.journal_limit == 1024
    first = decide(small, {}, {"type": "start"})
    with pytest.raises(reins.Error, match=r"^internal: the script journal needs \d+ bytes, more than its limit of 1024 bytes$") as raised:
        decide(small, first.state, {"type": "model", "name": "coder", "value": "y" * 1100})
    assert raised.value.data is not None and raised.value.data["reason"] == "journal_limit"
    assert raised.value.data["limit"] == 1024 and raised.value.data["size"] > 1024
    assert reins.Script(script).capabilities == reins.SCRIPT_CAPABILITIES
    assert set(reins.SCRIPT_CAPABILITIES) == {
        "model", "tool", "finish", "fail", "emit", "input", "checkpoint", "workspaces", "children", "run_info"
    }


def test_decide_is_a_coroutine_for_the_connection() -> None:
    async def script(ctx: reins.ScriptContext) -> reins.Outcome:
        answer = await ctx.input("which?")
        await ctx.checkpoint("after")
        return ctx.blocked("asked", answer)

    controller = reins.Script(script)
    call = DecideCall.from_json({"id": "r/0", "run": "r", "input": None, "state": {}, "event": {"type": "start"}})
    first = asyncio.run(controller.decide(call))
    assert first.action.to_json() == {"type": "input", "prompt": "which?"}
    second = decide(controller, first.state, {"type": "input", "value": "no"})
    assert second.action.to_json() == {"type": "checkpoint", "label": "after"}
    third = decide(controller, second.state, {"type": "checkpoint", "value": {}})
    assert third.action.to_json() == {"type": "fail", "error": {"code": "blocked", "message": "asked", "data": {"detail": "no"}}}


def test_trial_patch_must_be_text() -> None:
    async def script(ctx: reins.ScriptContext) -> reins.Outcome:
        try:
            async with ctx.workspace.trial({"patch": 7}):
                pass
        except reins.Error as error:
            return ctx.blocked(error.message)
        return ctx.success(None)

    decisions = drive(reins.Script(script), {}, lambda action: {"type": "tool", "name": action["name"], "value": {"workspace": "ws_2"}})
    assert decisions[-1].action.error is not None
    assert decisions[-1].action.error.message == "a trial patch is the text of a diff or an object with a patch member"
