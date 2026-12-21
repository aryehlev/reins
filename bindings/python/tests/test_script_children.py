"""Child runs and MCP servers that ask for input in a script controller (sections 6.8.8 and 6.8.9): ctx.spawn,
ctx.join and ctx.mcp_call against hand-written events, with no runtime. The Python twin of
bindings/go/script_children_test.go; the shared journal fixtures are replayed by test_script_fixtures.py."""

from __future__ import annotations

from dataclasses import dataclass
from typing import Any, Callable

import pytest

import reins
from reins import _json
from reins.script import DEFAULT_MCP_ROUNDS, MAX_MCP_ROUNDS, ScriptErrorReason
from reins.served import DecideCall
from reins.types import Budget


@dataclass
class Step:
    """One decision of a played script: its action and state, or the error the decide call failed with."""

    action: dict[str, Any] | None = None
    state: dict[str, Any] | None = None
    error: reins.Error | None = None


Responder = Callable[[int, dict[str, Any]], str]


def play(script: reins.Script, respond: Responder, input: Any = None) -> list[Step]:
    """Decide until the script ends or a decide call fails; respond gives the event (its JSON text) that
    answers the action of each step."""
    state: Any = {}
    event: Any = {"type": "start"}
    steps: list[Step] = []
    for step in range(400):
        call = DecideCall.from_json(
            {"v": 1, "op": "decide", "id": f"r/{step}", "run": "r", "input": input if input is not None else {}, "state": state, "event": event}
        )
        try:
            decision = script.decide_now(call)
        except reins.Error as error:
            steps.append(Step(error=error))
            return steps
        action = _json.loads(_json.dumps(decision.action.to_json()))
        state = decision.state
        steps.append(Step(action=action, state=state))
        if action["type"] in ("finish", "fail"):
            return steps
        event = _json.loads(respond(step, action).encode("utf-8"))
    raise AssertionError("the script did not end in 400 decisions")


def pending_args(step: Step) -> str:
    assert step.state is not None
    return step.state["pending"]["args"]


def digest_of(value: Any) -> str:
    return _json.args_hash(value)


def finish_output(steps: list[Step]) -> Any:
    last = steps[-1]
    assert last.error is None and last.action is not None and last.action["type"] == "finish", last
    return last.action.get("output")


JOINED_TWO = (
    '{"type":"join","value":{"children":['
    '{"key":"lexer","run":"r/0/lexer","status":"completed","output":{"tokens":12345678901234567890},"diffs":[{"ref":"diff_4",'
    '"workspace":"ws_1","base_revision":"rev_1","revision":"rev_2","bytes":120,"files":[{"path":"lexer.py","change":"modified"}]}],'
    '"evidence":[{"name":"tests","passed":true,"call":"call_1","effect":"r/3","tool":"exec.run","workspace":"ws_1","revision":"rev_2"}]},'
    '{"key":"ast","run":"r/0/ast","status":"failed","error":{"code":"blocked","message":"no plan"},"diffs":[],"evidence":[]}]}}'
)


def test_a_script_spawns_and_joins_children() -> None:
    seen: dict[str, Any] = {}

    async def script(ctx: reins.ScriptContext) -> reins.Outcome:
        spawned = await ctx.spawn(
            [
                reins.ChildSpec(key="lexer", input={"part": "lexer"}, grants=[]),
                {"key": "ast", "controller": "reviewer", "input": [1, "\u00e9"], "budget": Budget(max_steps=20, max_cost_usd=0.5), "grants": ["fs.read"]},
            ]
        )
        seen["spawned"] = spawned
        # The refusal of a join is an error the script handles.
        try:
            await ctx.join([spawned[0].run])
        except reins.Error as error:
            seen["refused"] = error
        rest = await ctx.join()
        return ctx.success(rest=len(rest))

    def respond(step: int, action: dict[str, Any]) -> str:
        if step == 0:
            return '{"type":"spawn","value":{"children":[{"key":"lexer","run":"r/0/lexer"},{"key":"ast","run":"r/0/ast"}]}}'
        if step == 1:
            return '{"type":"join","error":{"code":"validation_failed","message":"later","data":{"reason":"not_a_child"}}}'
        return JOINED_TWO

    steps = play(reins.Script(script), respond)
    assert len(steps) == 4, steps
    # The spawn: an empty grants list is written (no grants), None is not (the parent's).
    children = [
        {"key": "lexer", "input": {"part": "lexer"}, "grants": []},
        {"key": "ast", "controller": "reviewer", "input": [1, "\u00e9"], "budget": {"max_steps": 20, "max_cost_usd": 0.5}, "grants": ["fs.read"]},
    ]
    assert steps[0].action == {"type": "spawn", "children": children}
    assert pending_args(steps[0]) == digest_of({"children": children})
    # The join of one run names it; its digest is over {"runs"}.
    assert steps[1].action == {"type": "join", "runs": ["r/0/lexer"]}
    assert pending_args(steps[1]) == digest_of({"runs": ["r/0/lexer"]})
    refused = seen["refused"]
    assert refused.code == reins.Code.VALIDATION_FAILED and refused.data == {"reason": "not_a_child"}
    assert steps[2].action == {"type": "join"} and finish_output(steps) == {"rest": 2}
    assert seen["spawned"] == [reins.SpawnedChild(key="lexer", run="r/0/lexer"), reins.SpawnedChild(key="ast", run="r/0/ast")]


def test_a_join_of_every_child_returns_the_results_as_recorded() -> None:
    seen: dict[str, Any] = {}

    async def script(ctx: reins.ScriptContext) -> reins.Outcome:
        await ctx.spawn([reins.ChildSpec(key="lexer")])
        joined = await ctx.join()
        seen["joined"] = joined
        return ctx.success(joined=joined)

    def respond(step: int, action: dict[str, Any]) -> str:
        if step == 0:
            # A child without input has the input null.
            assert action == {"type": "spawn", "children": [{"key": "lexer", "input": None}]}
            return '{"type":"spawn","value":{"children":[{"key":"lexer","run":"r/0/lexer"}]}}'
        assert "runs" not in action, action
        return JOINED_TWO

    steps = play(reins.Script(script), respond)
    assert pending_args(steps[1]) == digest_of({})
    lexer, ast = seen["joined"]
    assert isinstance(lexer, reins.ChildResult) and lexer.status == reins.Status.COMPLETED
    assert lexer.output == {"tokens": 12345678901234567890}
    assert lexer.diffs[0].bytes == 120 and lexer.diffs[0].files is not None and lexer.evidence[0].revision == "rev_2"
    assert ast.error is not None and ast.error.code == reins.Code.BLOCKED and ast.output is reins.MISSING
    # The output keeps the number exact.
    assert "12345678901234567890" in _json.dumps_text(finish_output(steps))


def unbounded() -> Any:
    return object()


@pytest.mark.parametrize(
    "call",
    [
        pytest.param(lambda ctx: ctx.spawn([]), id="spawn of an empty list"),
        pytest.param(lambda ctx: ctx.spawn(reins.ChildSpec(key="a")), id="spawn of a child that is not in a list"),
        pytest.param(lambda ctx: ctx.spawn("ab"), id="spawn of text"),
        pytest.param(lambda ctx: ctx.spawn([reins.ChildSpec(key="no spaces")]), id="a key that is not a name"),
        pytest.param(lambda ctx: ctx.spawn([reins.ChildSpec(key="a", controller=".hidden")]), id="a controller that is not a name"),
        pytest.param(lambda ctx: ctx.spawn([reins.ChildSpec(key="a", grants=["fs.everything"])]), id="a grant that is not an effect class"),
        pytest.param(lambda ctx: ctx.spawn([reins.ChildSpec(key="a", budget=Budget(max_cost_usd=-1))]), id="a negative cost"),
        pytest.param(lambda ctx: ctx.spawn([reins.ChildSpec(key="a", budget=Budget(max_steps=0))]), id="no steps"),
        pytest.param(lambda ctx: ctx.spawn([reins.ChildSpec(key="a", input=unbounded())]), id="an input that cannot be encoded"),
        pytest.param(lambda ctx: ctx.spawn([{"key": "a"}]), id="a child without input"),
        pytest.param(lambda ctx: ctx.spawn([{"key": "a", "input": 1, "task": "x"}]), id="a child with another member"),
        pytest.param(lambda ctx: ctx.spawn(["a"]), id="a child that is text"),
        pytest.param(lambda ctx: ctx.join([]), id="a join of an empty list"),
        pytest.param(lambda ctx: ctx.join("r/0/a"), id="a join of text"),
        pytest.param(lambda ctx: ctx.join(["r/0/a", "r/0/b", "r/0/a"]), id="a join that names a run twice"),
        pytest.param(lambda ctx: ctx.join(["r/0/a b"]), id="a join of a value that is not a run ID"),
        pytest.param(lambda ctx: ctx.join([7]), id="a join of a number"),
        pytest.param(lambda ctx: ctx.mcp_call("tracker", "create_issue", max_rounds="8"), id="rounds that are text"),
        pytest.param(lambda ctx: ctx.mcp_call("tracker", "create_issue", max_rounds=True), id="rounds that are a boolean"),
        pytest.param(lambda ctx: ctx.mcp_call("bad server", "create_issue"), id="a server that is not a name"),
    ],
)
def test_a_child_action_with_bad_arguments_fails_the_decide_call(call: Callable[[reins.ScriptContext], Any]) -> None:
    handled: list[reins.Error] = []

    async def script(ctx: reins.ScriptContext) -> reins.Outcome:
        try:
            await call(ctx)
        except reins.Error as error:
            handled.append(error)
        return ctx.success(None)

    steps = play(reins.Script(script), lambda step, action: "{}")
    last = steps[-1]
    assert last.error is not None and ScriptErrorReason.of(last.error) == ScriptErrorReason.BAD_ARGUMENTS, last
    assert len(steps) == 1


def spawn_one_and_join(key: str) -> reins.Script:
    async def script(ctx: reins.ScriptContext) -> reins.Outcome:
        await ctx.spawn([reins.ChildSpec(key=key, input={"n": 1})])
        await ctx.join()
        return ctx.success(None)

    return reins.Script(script)


SPAWN_DIGEST = _json.args_hash({"children": [{"key": "a", "input": {"n": 1}}]})
JOIN_DIGEST = _json.args_hash({})
SPAWNED_A = {"children": [{"key": "a", "run": "r/0/a"}]}
EMPTY_JOIN = {"type": "join", "value": {"children": []}}


def replay_children(script: reins.Script, journal: list[Any], pending: dict[str, Any], event: dict[str, Any]) -> reins.Decision:
    """Decide once with a journal and a pending action."""
    return script.decide_now(
        DecideCall.from_json(
            {"v": 1, "op": "decide", "id": "r/9", "run": "r", "input": {}, "state": {"journal": journal, "pending": pending}, "event": event}
        )
    )


def spawn_entry(value: Any) -> list[Any]:
    return [{"type": "spawn", "value": value, "args": SPAWN_DIGEST}]


PENDING_JOIN = {"type": "join", "args": JOIN_DIGEST}


def join_result(**extra: Any) -> dict[str, Any]:
    """A join event of one child; extra replaces or adds members of the child."""
    child = {
        "key": "a",
        "run": "r/0/a",
        "status": "completed",
        "diffs": [{"ref": "d", "workspace": "w", "base_revision": "r1", "revision": "r2", "bytes": None, "digest": None, "files": None}],
        "evidence": [
            {"name": "t", "passed": True, "call": "c", "effect": "e", "tool": "x", "summary": None, "workspace": None, "revision": None}
        ],
        **extra,
    }
    return {"type": "join", "value": {"children": [child]}}


def reason_of(call: Callable[[], Any]) -> str | None:
    try:
        call()
    except reins.Error as error:
        return ScriptErrorReason.of(error)
    return None


def test_child_entries_are_read_as_recorded() -> None:
    # A replay that spawns other children is not deterministic, at the spawn's step.
    with pytest.raises(reins.Error) as raised:
        replay_children(spawn_one_and_join("b"), spawn_entry(SPAWNED_A), PENDING_JOIN, EMPTY_JOIN)
    assert ScriptErrorReason.of(raised.value) == ScriptErrorReason.NOT_DETERMINISTIC and raised.value.data["step"] == 0
    # The same script replays the journal and ends.
    decision = replay_children(spawn_one_and_join("a"), spawn_entry(SPAWNED_A), PENDING_JOIN, EMPTY_JOIN)
    assert decision.action.type == "finish"
    # A spawn entry whose value is not the children of a spawn is a bad journal.
    for value in [{"children": [{"key": "a"}]}, {"children": "a"}, None, {"children": [], "more": 1}]:
        assert (
            reason_of(lambda: replay_children(spawn_one_and_join("a"), spawn_entry(value), PENDING_JOIN, EMPTY_JOIN))
            == ScriptErrorReason.BAD_JOURNAL
        ), value
    # A join value that is not the results of a join is a bad journal; null optional members inside one
    # count as absent.
    decision = replay_children(spawn_one_and_join("a"), spawn_entry(SPAWNED_A), PENDING_JOIN, join_result(error=None))
    assert decision.action.type == "finish"
    for event in [
        join_result(status="done"),
        join_result(run="has space"),
        {"type": "join", "value": {"children": [{"key": "a"}]}},
        {"type": "join", "value": {}},
    ]:
        assert (
            reason_of(lambda: replay_children(spawn_one_and_join("a"), spawn_entry(SPAWNED_A), PENDING_JOIN, event))
            == ScriptErrorReason.BAD_JOURNAL
        ), event
    # The journal keeps the event as it came: the null members are not removed from the entry.
    decision = replay_children(spawn_one_and_join("a"), spawn_entry(SPAWNED_A), PENDING_JOIN, join_result(error=None))
    assert decision.state["journal"][1]["value"]["children"][0]["diffs"][0]["bytes"] is None
    # A pending spawn and a spawn entry are recordable (section 6.8.2): the outcome completes it.
    decision = replay_children(
        spawn_one_and_join("a"), [], {"type": "spawn", "args": SPAWN_DIGEST}, {"type": "spawn", "value": SPAWNED_A}
    )
    assert decision.action.to_json() == {"type": "join"}
    # An entry of an unknown type is not.
    assert (
        reason_of(
            lambda: replay_children(
                spawn_one_and_join("a"), [{"type": "fork", "args": SPAWN_DIGEST}], PENDING_JOIN, EMPTY_JOIN
            )
        )
        == ScriptErrorReason.BAD_JOURNAL
    )


def test_the_script_capabilities_include_children() -> None:
    assert reins.Capability.CHILDREN in reins.SCRIPT_CAPABILITIES
    assert reins.DEFAULT_MCP_ROUNDS == DEFAULT_MCP_ROUNDS == 8 and reins.MAX_MCP_ROUNDS == MAX_MCP_ROUNDS == 64


def input_required(name: str, continuation: str, requests: str) -> str:
    """The event of an MCP tool that needs input; requests is the JSON object of data.input_requests."""
    return (
        '{"type":"tool","name":"' + name + '","error":{"code":"tool_failed","message":"needs input","data":'
        '{"reason":"input_required","continuation":"' + continuation + '","input_requests":' + requests + "}}}"
    )


def mcp_script(results: list[Any], **options: Any) -> reins.Script:
    async def script(ctx: reins.ScriptContext) -> reins.Outcome:
        try:
            outcome = await ctx.mcp_call("tracker", "create_issue", {"title": "t"}, **options)
        except reins.Error as error:
            results.append(error)
            return ctx.success(error=error)
        results.append(outcome)
        return ctx.success(value=outcome.value, evidence=outcome.evidence)

    return reins.Script(script)


def test_mcp_call_answers_the_requests_in_utf16_order() -> None:
    # U+1F600 is a surrogate pair (0xD83D 0xDE00) and sorts before U+E000 in UTF-16, after it in code points
    # and in UTF-8 bytes; "b" sorts after "B".
    requests = (
        '{"\\ue000":{"kind":"elicitation","prompt":"private use"},'
        '"\\ud83d\\ude00":{"kind":"elicitation","prompt":"emoji","schema":true},'
        '"b":{"kind":"sampling","role":"writer","request":{"n":1}},'
        '"B":{"kind":"elicitation","prompt":"upper","schema":null}}'
    )
    asked: list[str] = []
    results: list[Any] = []

    def respond(step: int, action: dict[str, Any]) -> str:
        if action["type"] == "tool":
            if action["name"] == "mcp.tracker.create_issue":
                assert action["args"] == {"title": "t"}
                return input_required("mcp.tracker.create_issue", "mc_1", requests)
            assert action["name"] == "mcp.tracker", action
            assert action["args"] == {
                "continuation": "mc_1",
                "responses": {"B": "upper!", "b": {"text": "drafted"}, "\ue000": "private use!", "\U0001f600": "emoji!"},
            }
            return (
                '{"type":"tool","name":"mcp.tracker","value":{"issue":42},"evidence":[{"name":"filed","passed":true,'
                '"call":"c","effect":"e","tool":"mcp.tracker"}]}'
            )
        if action["type"] == "input":
            asked.append(action["prompt"])
            assert ("schema" in action) == (action["prompt"] == "emoji"), action
            return '{"type":"input","value":' + _json.dumps_text(action["prompt"] + "!") + "}"
        assert action["type"] == "model" and action["args"] == {"n": 1}, action
        asked.append("model " + action["name"])
        return '{"type":"model","name":"writer","value":{"text":"drafted"}}'

    steps = play(mcp_script(results), respond)
    assert asked == ["upper", "model writer", "emoji", "private use"]
    output = finish_output(steps)
    assert output["value"] == {"issue": 42} and output["evidence"][0]["name"] == "filed"


@pytest.mark.parametrize("asked,answered", [(0, 1), (-3, 1), (1, 1), (3, 3), (MAX_MCP_ROUNDS + 1, MAX_MCP_ROUNDS), (None, DEFAULT_MCP_ROUNDS)])
def test_mcp_call_rounds_are_bounded(asked: int | None, answered: int) -> None:
    results: list[Any] = []
    companions = [0]

    def respond(step: int, action: dict[str, Any]) -> str:
        if action["type"] == "tool":
            if action["name"] == "mcp.tracker":
                companions[0] += 1
            return input_required(action["name"], f"mc_{step}", '{"q":{"kind":"elicitation","prompt":"again?"}}')
        assert action["type"] == "input", action
        return '{"type":"input","value":"yes"}'

    options = {} if asked is None else {"max_rounds": asked}
    finish_output(play(mcp_script(results, **options), respond))
    failure = results[-1]
    assert isinstance(failure, reins.Error) and failure.code == reins.Code.BLOCKED and failure.data is None
    assert failure.message == f"the MCP server tracker kept asking for input after {answered} rounds"
    assert companions[0] == answered


@pytest.mark.parametrize(
    "data",
    [
        pytest.param('{"reason":"input_required","input_requests":{"q":{"kind":"elicitation","prompt":"p"}}}', id="no continuation"),
        pytest.param('{"reason":"input_required","continuation":7,"input_requests":{"q":{"kind":"elicitation","prompt":"p"}}}', id="a continuation that is not text"),
        pytest.param('{"reason":"input_required","continuation":"c","input_requests":{}}', id="no requests"),
        pytest.param('{"reason":"input_required","continuation":"c","input_requests":[{"kind":"elicitation","prompt":"p"}]}', id="requests that are a list"),
        pytest.param('{"reason":"input_required","continuation":"c","input_requests":{"q":"p"}}', id="a request that is not an object"),
        pytest.param('{"reason":"input_required","continuation":"c","input_requests":{"q":{"kind":"url","prompt":"p"}}}', id="an unknown kind"),
        pytest.param('{"reason":"input_required","continuation":"c","input_requests":{"q":{"kind":"elicitation"}}}', id="an elicitation without a prompt"),
        pytest.param(
            '{"reason":"input_required","continuation":"c","input_requests":{"a":{"kind":"elicitation","prompt":"p"},'
            '"q":{"kind":"elicitation","prompt":"p","schema":"object"}}}',
            id="a schema that is text",
        ),
        pytest.param('{"reason":"input_required","continuation":"c","input_requests":{"q":{"kind":"sampling","role":"no role","request":{}}}}', id="a role that is not a name"),
        pytest.param('{"reason":"input_required","continuation":"c","input_requests":{"q":{"kind":"sampling","role":"writer","request":[]}}}', id="a sampling request that is not an object"),
        pytest.param('{"reason":"not_found","continuation":"c","input_requests":{"q":{"kind":"elicitation","prompt":"p"}}}', id="another reason"),
        pytest.param("null", id="no data"),
    ],
)
def test_mcp_call_raises_what_it_cannot_answer(data: str) -> None:
    results: list[Any] = []

    def respond(step: int, action: dict[str, Any]) -> str:
        assert step == 0, action
        return '{"type":"tool","name":"mcp.tracker.create_issue","error":{"code":"tool_failed","message":"cannot","data":' + data + "}}"

    steps = play(mcp_script(results), respond)
    finish_output(steps)
    failure = results[0]
    assert len(steps) == 2 and isinstance(failure, reins.Error)
    assert failure.code == reins.Code.TOOL_FAILED and failure.message == "cannot"


def test_mcp_call_raises_another_error_code_with_input_required_data() -> None:
    results: list[Any] = []

    def respond(step: int, action: dict[str, Any]) -> str:
        assert step == 0, action
        return (
            '{"type":"tool","name":"mcp.tracker.create_issue","error":{"code":"blocked","message":"no","data":'
            '{"reason":"input_required","continuation":"c","input_requests":{"q":{"kind":"elicitation","prompt":"p"}}}}}'
        )

    finish_output(play(mcp_script(results), respond))
    assert isinstance(results[0], reins.Error) and results[0].code == reins.Code.BLOCKED


def test_mcp_call_raises_the_error_of_an_input() -> None:
    results: list[Any] = []

    def respond(step: int, action: dict[str, Any]) -> str:
        if action["type"] == "tool":
            assert step == 0, action
            return input_required("mcp.tracker.create_issue", "mc_1", '{"q":{"kind":"elicitation","prompt":"which?"}}')
        return '{"type":"input","error":{"code":"cancelled","message":"no answer"}}'

    steps = play(mcp_script(results), respond)
    finish_output(steps)
    assert len(steps) == 3 and isinstance(results[0], reins.Error) and results[0].code == reins.Code.CANCELLED


def test_mcp_call_takes_its_arguments_as_keywords() -> None:
    async def script(ctx: reins.ScriptContext) -> reins.Outcome:
        outcome = await ctx.mcp_call("tracker", "create_issue", title="t", max_rounds=2)
        return ctx.success(outcome.value)

    def respond(step: int, action: dict[str, Any]) -> str:
        assert action == {"type": "tool", "name": "mcp.tracker.create_issue", "args": {"title": "t"}}
        return '{"type":"tool","name":"mcp.tracker.create_issue","value":{"issue":1}}'

    assert finish_output(play(reins.Script(script), respond)) == {"issue": 1}
