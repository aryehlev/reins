"""Script helpers of revision 1.4: the run information of a decide request (never journaled), structured model calls
(the Rust reference's ctx.structured, journal fixture echo-structured.jsonl) and trials that discard their fork when
the run has the tool workspace.discard (P7)."""

from __future__ import annotations

import hashlib
import json
from pathlib import Path
from typing import Any

import pytest

import reins
from reins import _json
from reins.served import DecideCall, Decision

PROTOCOL = Path(__file__).resolve().parents[3] / "protocol"
JOURNAL = PROTOCOL / "fixtures" / "journal"

USAGE = {"input_tokens": 1, "output_tokens": 1}
PLAN_SCHEMA = {
    "type": "object",
    "properties": {"risk": {"enum": ["low", "high"]}, "steps": {"type": "array", "items": {"type": "string"}}},
    "required": ["risk", "steps"],
}
DISCARD_TOOL = {"name": "workspace.discard", "description": "discard a fork", "effects": ["fs.write"]}
RUN_INFO = {"tools": [DISCARD_TOOL], "models": [{"role": "coder", "features": ["structured"]}], "grants": ["fs.write"]}


def decide(script: reins.Script, state: Any, event: dict[str, Any], input: Any = None, run_info: Any = None) -> Decision:
    """One decide request, through its wire form."""
    message: dict[str, Any] = {"id": "run_1/1", "run": "run_1", "input": input, "state": _json.loads(_json.dumps_text(state)), "event": event}
    if run_info is not None:
        message["run_info"] = run_info
    return script.decide_now(DecideCall.from_json(message))


def digest(value: Any) -> str:
    return "sha256:" + hashlib.sha256(_json.canonical(value).encode("utf-8")).hexdigest()


# --- run information ----------------------------------------------------------------------------------------


def test_the_script_reads_the_run_information_and_never_journals_it() -> None:
    seen: list[Any] = []

    async def script(ctx: reins.ScriptContext) -> reins.Outcome:
        seen.append((ctx.run_info is not None, [spec.name for spec in ctx.tools], ctx.verify_require, ctx.features("coder"), ctx.features("other")))
        await ctx.tool("lint")
        return ctx.success(None)

    controller = reins.Script(script)
    info = {**RUN_INFO, "verify": {"require": ["tests"]}, "options": {"depth": 2}}
    first = decide(controller, {}, {"type": "start"}, run_info=info)
    assert seen[-1] == (True, ["workspace.discard"], ["tests"], ["structured"], None)
    assert "run_info" not in _json.dumps_text(first.state)
    # The next request carries none (a recovery may do that): the journal continues.
    second = decide(controller, first.state, {"type": "tool", "name": "lint", "value": None})
    assert second.action.type == "finish"
    assert seen[-1] == (False, [], [], None, None)
    assert reins.Capability.RUN_INFO in reins.SCRIPT_CAPABILITIES


def test_a_decide_call_reads_and_writes_the_run_information() -> None:
    fixture = json.loads((PROTOCOL / "fixtures" / "valid" / "controller" / "DecideRequest" / "run-info.json").read_text())
    call = DecideCall.from_json(fixture)
    assert call.run_info is not None and call.run_info.to_json() == fixture["run_info"]
    assert call.to_json()["run_info"] == fixture["run_info"]
    without = DecideCall.from_json({key: value for key, value in fixture.items() if key != "run_info"})
    assert without.run_info is None and "run_info" not in without.to_json()


# --- structured calls ---------------------------------------------------------------------------------------


async def structured_script(ctx: reins.ScriptContext) -> reins.Outcome:
    plan = await ctx.structured("planner", "plan", {"title": "Rename parse to read", "files": ["src/lib.rs", "src/main.rs"]}, PLAN_SCHEMA)
    try:
        verdict: Any = await ctx.structured("reviewer", "verdict", {"risk": plan["risk"]}, {"type": "boolean"})
    except reins.Error as error:
        verdict = {"code": error.code, "reason": (error.data or {}).get("reason")}
    return ctx.success({"plan": plan, "verdict": verdict})


def test_structured_matches_the_journal_fixture() -> None:
    lines = (JOURNAL / "echo-structured.jsonl").read_text().splitlines()
    assert len(lines) == 3
    controller = reins.Script(structured_script)
    for number, line in enumerate(lines, 1):
        exchange = json.loads(line)
        request = exchange["request"]
        decision = controller.decide_now(DecideCall.from_json(request))
        assert _json.loads(_json.dumps_text(decision.state)) == exchange["reply"]["state"], f"line {number}: the state"
        action = decision.action.to_json()
        if action["type"] != "finish":
            assert action == exchange["reply"]["action"], f"line {number}: the action"
            continue
        assert action["output"] == {
            "plan": {"risk": "low", "steps": ["rename", "test"]},
            "verdict": {"code": "validation_failed", "reason": "unsupported_feature"},
        }
    cases = json.loads((JOURNAL / "args-digests.json").read_text())
    case = next(case for case in cases if isinstance(case.get("args"), dict) and "structured" in case["args"])
    assert case["digest"] == "sha256:c1ccd189ac6fb017149d24c93a289aaf3df5f82b673a50934a6ce88e0a173a29"
    first = json.loads(lines[0])["reply"]["action"]["args"]
    assert first == case["args"] and digest(first) == case["digest"]


@pytest.mark.parametrize(
    "output,expected",
    [
        ({"text": "low risk", "tool_calls": [], "stop": "end", "usage": USAGE}, "no_structured_output"),
        ({"text": "", "tool_calls": [], "stop": "end", "usage": USAGE, "structured": None}, "no_structured_output"),
        ({"text": "", "tool_calls": [], "stop": "end", "usage": USAGE, "structured": False}, False),
        ({"text": "", "tool_calls": [], "stop": "end", "usage": USAGE, "structured": 0}, 0),
    ],
)
def test_structured_without_a_value_is_model_failed(output: dict[str, Any], expected: Any) -> None:
    async def script(ctx: reins.ScriptContext) -> reins.Outcome:
        try:
            value = await ctx.structured("reviewer", "verdict", None, True)
        except reins.Error as error:
            assert error.code == reins.Code.MODEL_FAILED
            assert error.message == "the model role reviewer answered the structured call verdict without a structured value"
            return ctx.success((error.data or {}).get("reason"))
        return ctx.success({"value": value})

    controller = reins.Script(script)
    first = decide(controller, {}, {"type": "start"})
    assert first.action.to_json()["args"] == {
        "messages": [{"role": "user", "content": "null"}],
        "structured": {"name": "verdict", "schema": True},
    }
    second = decide(controller, first.state, {"type": "model", "name": "reviewer", "value": output})
    assert second.action.type == "finish"
    assert second.action.output == (expected if isinstance(expected, str) else {"value": expected})


@pytest.mark.parametrize(
    "name,fields,schema,message",
    [
        ("bad name", {}, {}, "is not a valid name"),
        ("verdict", {}, "boolean", "the schema of the structured call verdict must be a JSON object or a boolean"),
        ("verdict", {}, [], "the schema of the structured call verdict must be a JSON object or a boolean"),
        ("verdict", {}, None, "the schema of the structured call verdict must be a JSON object or a boolean"),
        ("verdict", {"x": float("nan")}, {}, "the fields of the structured call verdict cannot be encoded"),
        ("verdict", {}, {"x": object()}, "the schema of the structured call verdict cannot be encoded"),
    ],
)
def test_structured_refuses_bad_arguments(name: str, fields: Any, schema: Any, message: str) -> None:
    async def script(ctx: reins.ScriptContext) -> reins.Outcome:
        try:
            await ctx.structured("reviewer", name, fields, schema)
        except reins.Error:
            return ctx.success("caught")  # never reached: bad arguments are not an error the script sees
        return ctx.success(None)

    with pytest.raises(reins.Error) as raised:
        decide(reins.Script(script), {}, {"type": "start"})
    assert raised.value.code == reins.Code.INTERNAL
    assert (raised.value.data or {}).get("reason") == reins.ScriptErrorReason.BAD_ARGUMENTS
    assert message in raised.value.message


# --- trials ---------------------------------------------------------------------------------------------------


def fork_value(workspace: str = "ws_fork") -> dict[str, Any]:
    return {"type": "tool", "name": "workspace.fork", "value": {"workspace": workspace}}


def outcome_of(decision: Decision) -> dict[str, Any]:
    return decision.action.to_json()


async def trial_script(ctx: reins.ScriptContext, ending: str = "blocked") -> reins.Outcome:
    async with ctx.workspace.trial("--- a/x\n+++ b/x\n") as trial:
        report = await trial.tool("check.run")
        if ending == "success" and report.value == "ok":
            return trial.success({"ok": True})
        if ending == "success-diff":
            return ctx.success(diff=trial.diff)
        if ending == "discard":
            await trial.discard()
    return ctx.blocked("checks fail")


def play(controller: reins.Script, events: list[dict[str, Any]], run_info: Any, input: Any = None) -> list[Decision]:
    """Decide once per event, the state carried through; every request carries run_info."""
    state: Any = {}
    decisions = []
    for event in events:
        decision = decide(controller, state, event, input, run_info)
        decisions.append(decision)
        state = decision.state
    return decisions


APPLY = {"type": "tool", "name": "workspace.apply_patch", "value": {"revision": "r1"}}


def check(value: Any = "fail") -> dict[str, Any]:
    return {"type": "tool", "name": "check.run", "value": value}


DISCARDED = {"type": "tool", "name": "workspace.discard", "value": {"discarded": "ws_fork"}}


def test_a_trial_discards_its_fork_when_the_run_has_the_tool() -> None:
    controller = reins.Script(trial_script)
    decisions = play(controller, [{"type": "start"}, fork_value(), APPLY, check(), DISCARDED], RUN_INFO)
    actions = [outcome_of(decision) for decision in decisions]
    assert [action.get("name") or action["type"] for action in actions] == [
        "workspace.fork", "workspace.apply_patch", "check.run", "workspace.discard", "fail"
    ]
    assert actions[3] == {"type": "tool", "name": "workspace.discard", "args": {}, "workspace": "ws_fork"}
    assert actions[4]["error"]["message"] == "checks fail"
    # The discard is an ordinary journaled tool step on the fork.
    entry = decisions[4].state["journal"][3]
    assert entry["name"] == "workspace.discard" and entry["args"] == digest({"\u0000workspace": "ws_fork"})


def test_a_trial_without_run_information_keeps_its_fork() -> None:
    controller = reins.Script(trial_script)
    decisions = play(controller, [{"type": "start"}, fork_value(), APPLY, check()], None)
    assert outcome_of(decisions[-1])["type"] == "fail"
    # Run information that does not list the tool keeps it too.
    other = {"tools": [{"name": "check.run", "description": "", "effects": []}], "models": [], "grants": []}
    decisions = play(controller, [{"type": "start"}, fork_value(), APPLY, check()], other)
    assert outcome_of(decisions[-1])["type"] == "fail"


@pytest.mark.parametrize("ending", ["success", "success-diff"])
def test_a_trial_selected_for_success_is_not_discarded(ending: str) -> None:
    async def script(ctx: reins.ScriptContext) -> reins.Outcome:
        return await trial_script(ctx, ending)

    decisions = play(reins.Script(script), [{"type": "start"}, fork_value(), APPLY, check("ok")], RUN_INFO)
    final = outcome_of(decisions[-1])
    assert final["type"] == "finish" and final["workspace"] == "ws_fork"


def test_a_trial_discarded_by_the_script_is_not_discarded_again() -> None:
    async def script(ctx: reins.ScriptContext) -> reins.Outcome:
        return await trial_script(ctx, "discard")

    decisions = play(reins.Script(script), [{"type": "start"}, fork_value(), APPLY, check(), DISCARDED], RUN_INFO)
    names = [outcome_of(decision).get("name") or outcome_of(decision)["type"] for decision in decisions]
    assert names == ["workspace.fork", "workspace.apply_patch", "check.run", "workspace.discard", "fail"]


#: The journal of a trial whose script discards the fork itself with the tool (explicit_discard below): the same
#: journal, in canonical JSON, as the Go and TypeScript trials write for the same script and answers
#: (explicitDiscardJournal in bindings/go/script_helpers_test.go, EXPLICIT_DISCARD_JOURNAL in
#: bindings/typescript/test/script-helpers.test.ts).
EXPLICIT_DISCARD_JOURNAL = {
    "journal": [
        {"type": "tool", "name": "workspace.fork", "args": "sha256:44136fa355b3678a1146ad16f7e8649e94fb4fc21fe77e8310c060f61caaff8a", "value": {"workspace": "ws_2"}},
        {"type": "tool", "name": "workspace.apply_patch", "args": "sha256:3952bb12b4ea202e221b3404c9cdfa19181870b70357b6b85a4b28755d699811", "value": {"files": ["x"]}},
        {"type": "tool", "name": "check.run", "args": "sha256:38295601ef5e7527d9e18fd176d12bba03191ad378037cce241a3aa3186772ac", "value": {"passed": True}},
        {"type": "tool", "name": "workspace.discard", "args": "sha256:38295601ef5e7527d9e18fd176d12bba03191ad378037cce241a3aa3186772ac", "value": {"discarded": "ws_2"}},
    ]
}


@pytest.mark.parametrize("through", ["trial.tool", "ctx.tool_in"])
@pytest.mark.parametrize("answered", ["value", "error"])
def test_a_trial_the_script_discards_with_the_tool_is_not_discarded_again(through: str, answered: str) -> None:
    """The script discards the fork with the tool workspace.discard (not Trial.discard): the end of the block asks
    for no second discard, whether the first succeeded or failed (as Go's TestTrialDiscardedByTheScriptIsNotDiscardedAgain)."""

    async def explicit_discard(ctx: reins.ScriptContext) -> reins.Outcome:
        async with ctx.workspace.trial("--- a/x\n+++ b/x\n") as trial:
            await trial.tool("check.run")
            try:
                if through == "trial.tool":
                    await trial.tool("workspace.discard")
                else:
                    await ctx.tool_in(trial, "workspace.discard")
                discarded = True
            except reins.Error:
                discarded = False
        return ctx.success({"tried": trial.workspace, "discarded": discarded})

    if answered == "value":
        answer: dict[str, Any] = {"type": "tool", "name": "workspace.discard", "value": {"discarded": "ws_2"}}
    else:
        answer = {"type": "tool", "name": "workspace.discard", "error": {"code": "not_found", "message": "no workspace ws_2"}}
    events = [
        {"type": "start"},
        fork_value("ws_2"),
        {"type": "tool", "name": "workspace.apply_patch", "value": {"files": ["x"]}},
        {"type": "tool", "name": "check.run", "value": {"passed": True}},
        answer,
    ]
    decisions = play(reins.Script(explicit_discard), events, RUN_INFO)
    assert outcome_of(decisions[3]) == {"type": "tool", "name": "workspace.discard", "args": {}, "workspace": "ws_2"}
    final = outcome_of(decisions[4])
    assert final["type"] == "finish", final
    assert final["output"] == {"tried": "ws_2", "discarded": answered == "value"}
    journal = decisions[4].state["journal"]
    assert [entry["name"] for entry in journal] == ["workspace.fork", "workspace.apply_patch", "check.run", "workspace.discard"]
    if answered == "value":
        assert _json.canonical(decisions[4].state) == _json.canonical(EXPLICIT_DISCARD_JOURNAL)


def test_a_failed_discard_does_not_change_the_outcome() -> None:
    failed = {"type": "tool", "name": "workspace.discard", "error": {"code": "tool_failed", "message": "busy"}}
    decisions = play(reins.Script(trial_script), [{"type": "start"}, fork_value(), APPLY, check(), failed], RUN_INFO)
    final = outcome_of(decisions[-1])
    assert final["type"] == "fail" and final["error"]["message"] == "checks fail"


def test_a_trial_follows_the_journal_while_it_replays() -> None:
    controller = reins.Script(trial_script)
    # Written with run information that lists the tool: the journal records the discard.
    written = play(controller, [{"type": "start"}, fork_value(), APPLY, check()], RUN_INFO)
    assert outcome_of(written[-1])["name"] == "workspace.discard"
    # A request sent again after a recovery carries no run information: the replay still discards, as recorded.
    replayed = decide(controller, written[-1].state, DISCARDED)
    assert outcome_of(replayed)["type"] == "fail"
    # Written without it: the journal records no discard, and a later request with run information that lists the
    # tool does not ask for one inside the recorded steps.
    plain = play(controller, [{"type": "start"}, fork_value(), APPLY], None)
    later = decide(controller, plain[-1].state, check(), run_info=RUN_INFO)
    # The journal ends at check.run, so run information decides at its end: it discards.
    assert outcome_of(later)["name"] == "workspace.discard"

    async def two_trials(ctx: reins.ScriptContext) -> reins.Outcome:
        async with ctx.workspace.trial() as first:
            await first.tool("check.run")
        await ctx.tool("lint")
        return ctx.success(None)

    controller = reins.Script(two_trials)
    recorded = play(controller, [{"type": "start"}, fork_value(), check()], None)
    assert outcome_of(recorded[-1])["name"] == "lint"
    state = recorded[-1].state
    # The journal records lint after the block: with run information listing the tool, the replay does not ask for
    # a discard the journal does not have (that would not be deterministic).
    done = decide(controller, state, {"type": "tool", "name": "lint", "value": None}, run_info=RUN_INFO)
    assert outcome_of(done)["type"] == "finish"


def test_a_suspended_trial_discards_nothing() -> None:
    controller = reins.Script(trial_script)
    decisions = play(controller, [{"type": "start"}, fork_value(), APPLY], RUN_INFO)
    # Suspended at check.run inside the block: the block's end runs as the coroutine closes, and asks for nothing.
    assert outcome_of(decisions[-1]) == {"type": "tool", "name": "check.run", "args": {}, "workspace": "ws_fork"}
    assert decisions[-1].state["pending"]["name"] == "check.run"


# --- the cross-binding recording of an ask and a trial (echo-trial-ask.jsonl) ---------------------------------

#: The fields of the ask in echo-trial-ask.jsonl: their RFC 8785 form needs escapes, a non-ASCII text and number forms.
ASK_FIELDS = {"title": "Rename parse to read", "files": ["src/lib.rs", "src/main.rs"], "budget": 3, "note": "na\u00efve \u2713 \U0001F600", "ratio": 0.5, "cmp": "a<b & c>d"}
TRIAL_ASK_PATCH = "--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1 +1 @@\n-pub fn parse() {}\n+pub fn read() {}\n"


def helper_digest_cases() -> list[dict[str, Any]]:
    """Cases 20 to 24 of args-digests.json (numbered from 1, section 6.8.3): the requests the ask and trial helpers
    write, which journal_fixtures.py pins for every binding. They are the ask of echo-trial-ask.jsonl, the ask without
    fields, the fork, the patch on the fork and the fork's discard."""
    cases = json.loads((JOURNAL / "args-digests.json").read_text(encoding="utf-8"))
    assert len(cases) >= 24, f"args-digests.json has {len(cases)} cases, not cases 20 to 24"
    helper = cases[19:24]
    assert [f"{case['type']} {case['name']}" for case in helper] == [
        "model planner",
        "model planner",
        "tool workspace.fork",
        "tool workspace.apply_patch",
        "tool workspace.discard",
    ]
    return helper


def assert_pending_is(at: str, decision: Decision, case: dict[str, Any]) -> None:
    """The decision asks for the action of the digest case: the pending args is the case's digest, and the action's
    args and workspace are the case's."""
    assert decision.state["pending"]["args"] == case["digest"], f"{at}: the pending digest"
    action = decision.action.to_json()
    assert _json.canonical(action["args"]) == _json.canonical(case["args"]), f"{at}: the args"
    assert action.get("workspace") == case.get("workspace"), f"{at}: the workspace"


def trial_ask_script(explicit: bool) -> reins.Script:
    """The conversation of echo-trial-ask.jsonl written with the script helpers rather than journal-echo's steps: ask
    the planner for a plan (``ctx.model(role).<method>(**fields)``), a trial with the patch, the check in the fork, and
    the fork discarded once the check fails, by :meth:`Trial.discard` (explicit) or by the end of the block."""

    async def script(ctx: reins.ScriptContext) -> reins.Outcome:
        answer = await ctx.model("planner").plan(**ASK_FIELDS)
        check: Any = None
        async with ctx.workspace.trial(TRIAL_ASK_PATCH) as trial:
            try:
                await trial.tool("check")
            except reins.Error as error:
                check = error.code
                if explicit:
                    await trial.discard()
        return ctx.success({"answer": answer, "trial": trial.workspace, "check": check})

    return reins.Script(script)


@pytest.mark.parametrize("explicit", [True, False], ids=["trial.discard", "the end of the block"])
def test_the_ask_and_trial_helpers_write_the_journal_fixture(explicit: bool) -> None:
    """The conversation of echo-trial-ask.jsonl (section 6.8.3, the cross-binding recording of the ask tool convention
    and of a trial that discards), played through the ask and trial helpers instead of journal-echo, writes every
    recorded decision. The state of each reply (the journal and the pending action) is the recorded one as RFC 8785
    bytes. The action of each reply but the last is the recorded one too; the last is this script's own finish. The
    pending action of lines 1, 2, 3 and 5 is digest case 20, 22, 23 and 24 of args-digests.json. The fork is discarded
    both ways: by trial.discard with the requests as recorded, and by the end of the block when every request carries
    run information that lists workspace.discard (never journaled, so the replies are the same)."""
    cases = helper_digest_cases()
    pending_case = {0: cases[0], 1: cases[2], 2: cases[3], 4: cases[4]}
    controller = trial_ask_script(explicit)
    lines = (JOURNAL / "echo-trial-ask.jsonl").read_text(encoding="utf-8").splitlines()
    assert len(lines) == 6
    for index, line in enumerate(lines):
        at = f"line {index + 1}"
        exchange = _json.parse_line(line.encode("utf-8"))
        request = dict(exchange["request"])
        if not explicit:
            request["run_info"] = RUN_INFO
        decision = controller.decide_now(DecideCall.from_json(request))
        reply = exchange["reply"]
        assert _json.canonical(decision.state) == _json.canonical(reply["state"]), f"{at}: the state"
        action = decision.action.to_json()
        if action["type"] == "finish":
            assert index == len(lines) - 1, f"{at}: finished early"
            assert _json.canonical(action) == _json.canonical(
                {"type": "finish", "output": {"answer": {"steps": ["rename", "test"]}, "trial": "ws_2", "check": "tool_failed"}}
            )
            continue
        assert _json.canonical(action) == _json.canonical(reply["action"]), f"{at}: the action"
        if index in pending_case:
            assert_pending_is(at, decision, pending_case[index])


def test_an_ask_without_fields_is_digest_case_21() -> None:
    """``ctx.model(role).<method>()`` without fields asks with ``{}``: digest case 21 of args-digests.json, the request
    Go's Ask with nil fields and TypeScript's ctx.ask without fields write."""
    case = helper_digest_cases()[1]

    async def script(ctx: reins.ScriptContext) -> reins.Outcome:
        return ctx.success(await ctx.model("planner").verdict())

    assert_pending_is("verdict", decide(reins.Script(script), {}, {"type": "start"}), case)
