"""The script controller against the protocol's journal fixtures (specification sections 6.8 and 14): every
conversation of ``protocol/fixtures/journal`` that ``MANIFEST.json`` lists is replayed through
:class:`reins.Script` running the reference script ``journal-echo`` (section 6.8.8), one decide request at a
time, with no runtime. Every reply must equal the recorded one as a JSON value; every recorded error must
match by code and ``data``. The digests of ``args-digests.json`` are recomputed with
:func:`reins.script.action_digest`. This is the Python port of ``core/tests/script_fixtures.rs``."""

from __future__ import annotations

import json
from typing import Any

import pytest

import reins
from reins import _json
from reins.script import (
    DEFAULT_JOURNAL_LIMIT,
    DEFAULT_MCP_ROUNDS,
    MAX_JOURNAL_LIMIT,
    MIN_JOURNAL_LIMIT,
    ScriptErrorReason,
    action_digest,
    journal_size,
)
from reins.served import MISSING, DecideCall

from conftest import PROTOCOL, validate_outbound


def manifest_journal() -> dict[str, Any]:
    manifest = json.loads((PROTOCOL / "fixtures" / "MANIFEST.json").read_text(encoding="utf-8"))
    return manifest["journal"]


def conversations() -> list[tuple[str, dict[str, Any]]]:
    return [(file, entry) for file, entry in sorted(manifest_journal().items()) if entry.get("kind") != "args-digests"]


def text(step: Any, name: str) -> str:
    value = step.get(name) if isinstance(step, dict) else None
    return value if isinstance(value, str) else ""


def record(outcome: Any, failure: reins.Error | None, step: dict[str, Any], results: list[Any]) -> None:
    """What an action's outcome adds to the results of journal-echo, or the error to raise."""
    if failure is None:
        results.append(outcome)
    elif step.get("on_error") == "raise":
        raise failure
    else:
        results.append({"error": failure.to_json()})


async def journal_echo(ctx: reins.ScriptContext) -> reins.Outcome:
    """The reference script journal-echo (section 6.8.8)."""
    task = ctx.task
    steps = task.get("steps") if isinstance(task, dict) else None
    results: list[Any] = []
    for step in steps if isinstance(steps, list) else []:
        step = dict(step)
        args = step.get("args")
        kind = text(step, "do")
        outcome: Any = None
        failure: reins.Error | None = None
        if kind == "model":
            try:
                outcome = {"value": await ctx.model(text(step, "name"), args)}
            except reins.Error as error:
                failure = error
            record(outcome, failure, step, results)
        elif kind == "tool":
            workspace = step.get("workspace")
            try:
                if isinstance(workspace, str):
                    output = await ctx.tool_in(workspace, text(step, "name"), args)
                else:
                    output = await ctx.tool(text(step, "name"), args)
                outcome = {"value": output.value}
                if output.evidence is not None:
                    outcome["evidence"] = [item.to_json() for item in output.evidence]
            except reins.Error as error:
                failure = error
            record(outcome, failure, step, results)
        elif kind == "input":
            schema = step.get("schema")
            try:
                value = await (ctx.input(text(step, "prompt")) if schema is None else ctx.input(text(step, "prompt"), schema))
                outcome = {"value": value}
            except reins.Error as error:
                failure = error
            record(outcome, failure, step, results)
        elif kind == "checkpoint":
            label = step.get("label")
            try:
                await ctx.checkpoint(label if isinstance(label, str) else None)
                outcome = {"value": {}}
            except reins.Error as error:
                failure = error
            record(outcome, failure, step, results)
        elif kind == "spawn":
            children = step.get("children")
            try:
                spawned = await ctx.spawn(children if isinstance(children, list) else [])
                outcome = {"value": {"children": [child.to_json() for child in spawned]}}
            except reins.Error as error:
                failure = error
            record(outcome, failure, step, results)
        elif kind == "join":
            runs = step.get("runs")
            try:
                joined = await ctx.join(runs)
                outcome = {"value": {"children": [child.to_json() for child in joined]}}
            except reins.Error as error:
                failure = error
            record(outcome, failure, step, results)
        elif kind == "mcp_call":
            rounds = step.get("max_rounds", DEFAULT_MCP_ROUNDS)
            try:
                output = await ctx.mcp_call(text(step, "server"), text(step, "tool"), args, max_rounds=rounds)
                outcome = {"value": output.value}
                if output.evidence is not None:
                    outcome["evidence"] = [item.to_json() for item in output.evidence]
            except reins.Error as error:
                failure = error
            record(outcome, failure, step, results)
        elif kind == "emit":
            ctx.emit(text(step, "name"), step["value"] if "value" in step else MISSING)
        elif kind == "success":
            workspace = step.get("workspace")
            if isinstance(workspace, str):
                return ctx.success_in(workspace, step.get("output"))
            return ctx.success(step.get("output"))
        elif kind == "blocked":
            return ctx.blocked(text(step, "reason"), step.get("data"))
        elif kind == "fail":
            return ctx.fail(reins.Error.from_json(step["error"]))
        else:
            raise AssertionError(f"journal-echo has no step {kind!r}")
    return ctx.success({"results": results})


def canonical(value: Any) -> str:
    return _json.canonical(value)


def reply_of(request: dict[str, Any], decision: reins.Decision) -> dict[str, Any]:
    reply: dict[str, Any] = {"v": 1, "id": request["id"], "state": decision.state, "action": decision.action.to_json()}
    if decision.emit:
        reply["emit"] = [item.to_json() for item in decision.emit]
    return reply


def replay(file: str, limit: int | None) -> int:
    """Replay one conversation; the number of request lines checked."""
    controller = reins.Script(journal_echo) if limit is None else reins.Script(journal_echo, journal_limit=limit)
    lines = (PROTOCOL / file).read_text(encoding="utf-8").splitlines()
    checked = 0
    for index, line in enumerate(lines):
        at = f"{file}:{index + 1}"
        pair = _json.parse_line(line.encode("utf-8"))
        request = pair["request"]
        call = DecideCall.from_json(request)
        try:
            decision = controller.decide_now(call)
        except reins.Error as error:
            assert "error" in pair, f"{at}: expected a reply, failed with {error!r}"
            expected = pair["error"]
            assert error.code == expected["code"], f"{at}: {error!r}"
            assert canonical(error.data) == canonical(expected["data"]), (
                f"{at}: the error data differs from the fixture: {error!r}"
            )
            assert error.message, f"{at}: the error has no message"
            assert ScriptErrorReason.of(error) == expected["data"]["reason"], at
        else:
            assert "reply" in pair, f"{at}: expected an error, decided {decision!r}"
            reply = reply_of(request, decision)
            assert canonical(reply) == canonical(pair["reply"]), (
                f"{at}: the reply differs from the fixture\n got:  {canonical(reply)}\n want: {canonical(pair['reply'])}"
            )
            validate_outbound(_json.dumps(reply), worker=True)
        checked += 1
    return checked


@pytest.mark.parametrize("file,entry", conversations(), ids=[file.rsplit("/", 1)[-1] for file, _ in conversations()])
def test_the_script_controller_replays_the_journal_conversation(file: str, entry: dict[str, Any]) -> None:
    assert entry["script"] == "journal-echo", file
    checked = replay(file, entry.get("journal_limit"))
    assert checked == entry["pairs"], f"{file}: the number of request lines differs from MANIFEST.json"


def test_every_journal_conversation_is_replayed() -> None:
    # 26 since the spawn, join and mcp_call conversations of revision 1.4 (section 6.8.9), 27 with the structured
    # call (echo-structured.jsonl).
    assert len(conversations()) >= 27, f"only {len(conversations())} journal conversations"


def test_action_digests_match_the_fixture() -> None:
    files = [file for file, entry in manifest_journal().items() if entry.get("kind") == "args-digests"]
    assert len(files) == 1, files
    cases = _json.loads((PROTOCOL / files[0]).read_bytes())
    assert len(cases) >= 19  # case 19 is the structured call
    for case in cases:
        action = dict(case)
        expected = action.pop("digest")
        assert action_digest(action) == expected, case


def test_the_children_digests_of_the_fixture_are_what_the_script_asks_with() -> None:
    """The spawn and join cases of args-digests.json, asked for through ctx.spawn and ctx.join: the pending
    args of the decision is the fixture's digest (section 6.8.4)."""
    files = [file for file, entry in manifest_journal().items() if entry.get("kind") == "args-digests"]
    cases = [case for case in _json.loads((PROTOCOL / files[0]).read_bytes()) if case["type"] in ("spawn", "join")]
    assert len(cases) >= 4
    for case in cases:

        async def asks(ctx: reins.ScriptContext, case: dict[str, Any] = case) -> reins.Outcome:
            if case["type"] == "spawn":
                await ctx.spawn(case["children"])
            else:
                await ctx.join(case.get("runs"))
            return ctx.success(None)

        decision = reins.Script(asks).decide_now(start([]))
        assert decision.state["pending"] == {"type": case["type"], "args": case["digest"]}, case


# --- the limits and reasons around the fixtures ---------------------------------------------------------------


def test_the_journal_helpers_are_exported_by_the_package() -> None:
    assert reins.action_digest is action_digest and reins.journal_size is journal_size
    assert reins.ScriptErrorReason is ScriptErrorReason
    assert (reins.DEFAULT_JOURNAL_LIMIT, reins.MIN_JOURNAL_LIMIT, reins.MAX_JOURNAL_LIMIT) == (1 << 20, 1 << 10, 8 << 20)


def test_the_journal_bound_is_clamped() -> None:
    assert reins.Script(journal_echo).journal_limit == DEFAULT_JOURNAL_LIMIT == 1 << 20
    assert reins.Script(journal_echo, journal_limit=1).journal_limit == MIN_JOURNAL_LIMIT == 1024
    assert reins.Script(journal_echo, journal_limit=1 << 40).journal_limit == MAX_JOURNAL_LIMIT == 8 << 20
    assert reins.Script(journal_echo).with_journal_limit(-5).journal_limit == MIN_JOURNAL_LIMIT
    assert reins.Script(journal_echo).with_journal_limit(4096).journal_limit == 4096


def test_the_journal_size_is_the_rfc_8785_length() -> None:
    # serde_json would write 1.0 as "1.0" and keep the member order; RFC 8785 writes "1" and sorts.
    state = {"journal": [{"type": "model", "name": "m", "value": {"b": 1.0, "a": "é"}, "args": "sha256:" + "0" * 64}]}
    assert journal_size(state) == len(_json.canonical(state).encode("utf-8"))
    assert journal_size(state) < len(_json.serde_text(state).encode("utf-8"))


def start(steps: list[Any]) -> DecideCall:
    return DecideCall.from_json(
        {"v": 1, "op": "decide", "id": "r/0", "run": "r", "input": {"steps": steps}, "state": {}, "event": {"type": "start"}}
    )


def test_an_action_the_script_cannot_describe_is_not_an_error_it_can_catch() -> None:
    caught: list[Any] = []

    async def stubborn(ctx: reins.ScriptContext) -> reins.Outcome:
        try:
            await ctx.tool("fs.read", "src/lib.rs")
        except reins.Error as error:
            caught.append(error)
            return ctx.success("caught")
        return ctx.success("unreachable")

    with pytest.raises(reins.Error) as raised:
        reins.Script(stubborn).decide_now(start([]))
    assert ScriptErrorReason.of(raised.value) == "bad_arguments"
    assert caught == []


def test_an_ending_the_script_cannot_describe_fails_the_decision_even_when_caught() -> None:
    async def stubborn(ctx: reins.ScriptContext) -> reins.Outcome:
        try:
            return ctx.success_in("not a workspace", {})
        except reins.Error:
            return ctx.success("caught")

    with pytest.raises(reins.Error) as raised:
        reins.Script(stubborn).decide_now(start([]))
    assert ScriptErrorReason.of(raised.value) == "bad_arguments"


def test_an_input_schema_must_be_an_object_or_a_boolean() -> None:
    async def asks(ctx: reins.ScriptContext) -> reins.Outcome:
        await ctx.input("which?", ["not", "a", "schema"])
        return ctx.success(None)

    with pytest.raises(reins.Error) as raised:
        reins.Script(asks).decide_now(start([]))
    assert ScriptErrorReason.of(raised.value) == "bad_arguments"
    assert "expected a JSON object or a boolean" in raised.value.message

    async def asks_false(ctx: reins.ScriptContext) -> reins.Outcome:
        await ctx.input("which?", False)
        return ctx.success(None)

    decision = reins.Script(asks_false).decide_now(start([]))
    assert decision.action.to_json() == {"type": "input", "prompt": "which?", "schema": False}
    assert decision.state["pending"]["args"] == _json.args_hash({"prompt": "which?", "schema": False})


@pytest.mark.parametrize(
    ("schema", "shown"),
    [
        ("caf\u00e9", r'"\"caf\u{e9}\""'),
        ("x" * 100, r'"\"' + "x" * 79 + '"\u2026'),
    ],
)
def test_a_bad_input_schema_is_shown_quoted_and_cut(schema: str, shown: str) -> None:
    async def asks(ctx: reins.ScriptContext) -> reins.Outcome:
        await ctx.input("which?", schema)
        return ctx.success(None)

    with pytest.raises(reins.Error) as raised:
        reins.Script(asks).decide_now(start([]))
    assert raised.value.message.endswith(
        f"the schema of an input: invalid JSON Schema {shown}: expected a JSON object or a boolean"
    )


def test_a_script_that_awaits_something_else_fails_with_awaited_outside() -> None:
    import asyncio

    async def sleeps(ctx: reins.ScriptContext) -> reins.Outcome:
        await asyncio.sleep(0)
        return ctx.success(None)

    with pytest.raises(reins.Error) as raised:
        reins.Script(sleeps).decide_now(start([]))
    assert ScriptErrorReason.of(raised.value) == "awaited_outside"


def test_a_pending_action_whose_args_is_not_a_digest_is_a_bad_journal() -> None:
    call = DecideCall.from_json(
        {
            "v": 1,
            "op": "decide",
            "id": "r/1",
            "run": "r",
            "input": {"steps": [{"do": "model", "name": "plan"}]},
            "state": {"journal": [], "pending": {"type": "model", "name": "plan", "args": {"not": "a digest"}}},
            "event": {"type": "model", "name": "plan", "value": "p"},
        }
    )
    with pytest.raises(reins.Error) as raised:
        reins.Script(journal_echo).decide_now(call)
    assert ScriptErrorReason.of(raised.value) == "bad_journal"


def test_a_tool_entry_with_a_null_name_is_not_deterministic_at_that_step() -> None:
    digest = _json.args_hash({})
    call = DecideCall.from_json(
        {
            "v": 1,
            "op": "decide",
            "id": "r/2",
            "run": "r",
            "input": {"steps": [{"do": "tool", "name": "check"}, {"do": "checkpoint"}]},
            "state": {"journal": [{"type": "tool", "name": None, "value": {}, "args": digest}]},
            "event": {"type": "start"},
        }
    )
    # A start with a journal and no pending action replays it: the null name is read as absent.
    with pytest.raises(reins.Error) as raised:
        reins.Script(journal_echo).decide_now(call)
    assert ScriptErrorReason.of(raised.value) == "not_deterministic"
    assert raised.value.data == {"reason": "not_deterministic", "step": 0}


def test_a_long_journal_replays_in_bounded_time() -> None:
    import time

    n = 70_000
    digest = _json.args_hash({"label": None})
    journal = [{"type": "checkpoint", "value": {}, "args": digest} for _ in range(n)]

    async def checkpoints(ctx: reins.ScriptContext) -> reins.Outcome:
        for _ in range(n):
            await ctx.checkpoint()
        await ctx.checkpoint()
        return ctx.success(None)

    call = DecideCall.from_json(
        {"v": 1, "op": "decide", "id": "r/3", "run": "r", "input": {}, "state": {"journal": journal}, "event": {"type": "start"}}
    )
    began = time.monotonic()
    decision = reins.Script(checkpoints, journal_limit=MAX_JOURNAL_LIMIT).decide_now(call)
    assert decision.action.type == "checkpoint"
    assert len(decision.state["journal"]) == n
    assert time.monotonic() - began < 30


@pytest.mark.parametrize(
    "state, named",
    [
        # Rust reads the state into a sorted map: with several stray members it names the first in code point
        # order, whatever order the state lists them in (the message was taken from the Rust helper).
        ({"\U0001F600": 1, "journal": [], "\uff21": 2, "x_more": 1, "a\u00e9": 0}, "a\u00e9"),
        ({"\U0001F600": 1, "journal": [], "\uff21": 2}, "\uff21"),
        ({"z": 1, "b": 2}, "b"),
    ],
)
def test_a_state_with_stray_members_names_the_first_in_code_point_order(state: dict[str, Any], named: str) -> None:
    call = DecideCall.from_json(
        {"v": 1, "op": "decide", "id": "r/3", "run": "r", "input": {"steps": []}, "state": state, "event": {"type": "start"}}
    )
    with pytest.raises(reins.Error) as raised:
        reins.Script(journal_echo).decide_now(call)
    assert raised.value.message == f"the script state has the member {_json.quote(named)}; it holds journal and pending only"
    assert raised.value.data == {"reason": "bad_journal"}
