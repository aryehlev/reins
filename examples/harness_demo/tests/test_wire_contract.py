"""The mini runtime speaks the real wire contract.

Every decide request and reply, every event and every host-facing result of a set of runs
is validated against the schemas in `protocol/schema`. The hand-written reply check that
the runtime uses (it has no schema library at run time) is compared with those schemas on
the protocol's own fixtures.
"""

from __future__ import annotations

import json
import shutil

import pytest

from harness_demo import BUNDLE_DIR, CHECK_PATCH, FIRST_PATCH, HarnessError, Workspace, start_one_pass, start_repair
from harness_demo.wire import Malformed, Rejected, args_hash, canonical_json, check_decide_reply, decode_line, encode, is_blank

from .support import EXCHANGES, PROTOCOL, answer_all, kinds, misbehaving

LOOP_PATCH = FIRST_PATCH.replace("    if text is None:\n", "    while True:\n").replace('        return ""\n', "        pass\n")


def _call_without_arguments(input, state, event):
    if event["type"] == "start":
        return {}, {"type": "tool", "name": "check_patch", "args": {}}
    return state, {"type": "fail", "error": {"code": "blocked", "message": "refused", "data": {"cause": event["error"]}}}


@pytest.fixture(scope="module")
def runs(tmp_path_factory):
    """One run for each way a run of the example can go."""
    now = [1_700_000_000.0]
    expiring = {"default": "deny", "rules": [{"tool": "check_patch", "decision": "defer", "deadline_ms": 1000}]}
    copy = tmp_path_factory.mktemp("workspace") / "bundle"
    shutil.copytree(BUNDLE_DIR, copy, ignore=shutil.ignore_patterns("__pycache__"))

    collected = {
        "completed": answer_all(start_repair()),
        "denied": answer_all(start_repair(run_id="repair-denied"), allow=False),
        "blocked": answer_all(start_repair(run_id="repair-blocked", max_attempts=1)),
        "one-pass": start_one_pass(),
        "one-pass with op": start_one_pass(decide_op=True),
        "waiting": start_repair(run_id="waiting"),
        "cancelled": start_repair(run_id="cancelled"),
        "expired": start_repair(run_id="expired", config={"policy": expiring}, clock=lambda: now[0]),
        "invalidated": start_repair(run_id="invalidated", workspace=Workspace(copy)),
        "out of steps": answer_all(start_repair(run_id="out-of-steps", max_steps=3)),
        "out of tokens": start_repair(
            run_id="out-of-tokens",
            model_responses=[{"value": {"patch": FIRST_PATCH}, "usage": {"input_tokens": 40, "output_tokens": 60, "cost_usd": 0.002}}],
            config={"budget": {"max_tokens": 100}},
        ),
        "model failed": start_repair(run_id="model-failed", model_responses=[{"error": {"code": "model_failed", "message": "overloaded", "retryable": True}}]),
        "unverified": start_repair(run_id="unverified", controller=lambda input, state, event: (state, {"type": "finish"})),
        "bad decision": start_repair(run_id="bad-decision", controller=lambda input, state, event: (state, {"type": "input", "prompt": "?"})),
        "bad worker": start_repair(run_id="bad-worker", controller=misbehaving("wrong_id")),
        "bad arguments": start_repair(run_id="bad-arguments", controller=_call_without_arguments),
        "tool deadline": answer_all(
            start_repair(
                run_id="tool-deadline",
                max_attempts=1,
                model_responses=[{"value": {"patch": LOOP_PATCH}}],
                config={"deadlines": {"decide_ms": 10000, "tool_ms": 400}},
            )
        ),
    }
    collected["cancelled"].cancel("no longer needed")
    now[0] += 5
    assert collected["expired"].status == "failed"
    (copy / "shout.py").write_text("def shout(text):\n    return text\n", encoding="utf-8")
    with pytest.raises(HarnessError):
        collected["invalidated"].resolve("req_1", allow=True)
    return collected


def test_the_scenarios_end_as_intended(runs):
    assert {name: run.status for name, run in runs.items()} == {
        "completed": "completed",
        "denied": "failed",
        "blocked": "failed",
        "one-pass": "completed",
        "one-pass with op": "completed",
        "waiting": "awaiting_approval",
        "cancelled": "cancelled",
        "expired": "failed",
        "invalidated": "failed",
        "out of steps": "failed",
        "out of tokens": "failed",
        "model failed": "failed",
        "unverified": "failed",
        "bad decision": "failed",
        "bad worker": "failed",
        "bad arguments": "failed",
        "tool deadline": "failed",
    }
    codes = {name: run.result["error"]["code"] for name, run in runs.items() if run.status == "failed"}
    assert codes == {
        "denied": "blocked",
        "blocked": "blocked",
        "expired": "blocked",
        "invalidated": "blocked",
        "out of steps": "budget_exceeded",
        "out of tokens": "budget_exceeded",
        "model failed": "blocked",
        "unverified": "verification_failed",
        "bad decision": "controller_failed",
        "bad worker": "controller_failed",
        "bad arguments": "blocked",
        "tool deadline": "blocked",
    }
    assert runs["tool deadline"].result["error"]["data"]["cause"] == {
        "code": "deadline_exceeded",
        "message": "check_patch ran longer than its deadline and was stopped",
        "data": {"deadline_ms": 400},
    }


# ----------------------------------------------------------------------------- decide requests and replies


def test_every_decide_request_and_reply_is_valid_against_the_schemas(runs, schema_problems):
    checked = 0
    for name, run in runs.items():
        for exchange in run.exchanges():
            for definition in ("controller#DecideRequestBase", "controller#DecideRequest"):
                assert schema_problems(definition, exchange["request"]) == [], (name, exchange["request"]["id"])
            for definition in ("controller#DecideReplyBase", "controller#DecideReply"):
                assert schema_problems(definition, exchange["reply"]) == [], (name, exchange["reply"]["id"])
            checked += 1
    assert checked >= 30


def test_every_line_that_was_sent_is_a_valid_request_even_when_the_reply_was_not(runs, schema_problems):
    for name in ("bad decision", "bad worker"):
        log = runs[name].wire_log()
        assert [entry["direction"] for entry in log] == ["sent", "received"]
        request, reply = json.loads(log[0]["line"]), json.loads(log[1]["line"])
        assert schema_problems("controller#DecideRequestBase", request) == []
        if name == "bad decision":  # an action outside the base profile
            assert schema_problems("controller#DecideReplyBase", reply) != []
        else:  # a well-shaped reply to a request nobody sent
            assert schema_problems("controller#DecideReplyBase", reply) == [] and reply["id"] != request["id"]
        assert runs[name].exchanges() == []  # a rejected reply is not an accepted exchange


def test_request_ids_are_run_slash_revision_with_one_decision_per_revision(runs):
    for name, run in runs.items():
        exchanges = run.exchanges()
        for revision, exchange in enumerate(exchanges):
            request, reply = exchange["request"], exchange["reply"]
            assert request["id"] == reply["id"] == f"{run.id}/{revision}", name
            assert request["v"] == reply["v"] == 1 and request["run"] == run.id
            assert set(reply) == {"v", "id", "state", "action"}
        ids = [exchange["request"]["id"] for exchange in exchanges]
        assert len(set(ids)) == len(ids)
        # One step.decided per accepted reply, carrying the same effect ID and revision.
        decided = [event for event in run.events() if event["type"] == "step.decided"]
        assert [(event["revision"], event["effect"]) for event in decided] == list(enumerate(ids)), name
        assert run.result["usage"]["steps"] == len(exchanges)


def test_state_and_input_travel_exactly_as_the_contract_says(runs):
    for name, run in runs.items():
        exchanges = run.exchanges()
        if not exchanges:
            continue
        assert exchanges[0]["request"]["state"] == {} and exchanges[0]["request"]["event"] == {"type": "start"}
        for before, after in zip(exchanges, exchanges[1:]):
            # The next request carries the state of the reply just accepted, and the same input.
            assert after["request"]["state"] == before["reply"]["state"], name
            assert after["request"]["input"] == before["request"]["input"], name
            # Its event is the outcome of exactly the action that reply proposed.
            action, event = before["reply"]["action"], after["request"]["event"]
            assert (event["type"], event["name"]) == (action["type"], action["name"]), name
            assert ("value" in event) != ("error" in event), name


def test_the_transcript_is_json_lines(runs):
    for run in runs.values():
        text = run.transcript()
        if not text:
            continue
        assert text.endswith("\n") and "\r" not in text and "\n\n" not in text
        lines = text.split("\n")[:-1]
        assert len(lines) == 2 * len(run.exchanges())
        assert [json.loads(line) for line in lines] == [m for e in run.exchanges() for m in (e["request"], e["reply"])]
        assert all(line == encode(json.loads(line)) for line in lines[0::2])  # requests are written compactly


def test_the_recorded_exchanges_are_what_the_runtime_sends_and_accepts(runs):
    for scenario, name in (("completed", "repair"), ("denied", "repair-denied"), ("blocked", "repair-blocked"), ("one-pass", "one-pass")):
        assert runs[scenario].transcript() == (EXCHANGES / f"{name}.jsonl").read_text(encoding="utf-8"), name


# ----------------------------------------------------------------------------- events


def test_every_event_is_valid_against_the_event_schema(runs, schema_problems):
    seen = set()
    for name, run in runs.items():
        for event in run.events():
            assert schema_problems("events#Event", event) == [], (name, event["seq"], event["type"])
            assert event["run"] == run.id
            seen.add(event["type"])
    assert seen == {
        "run.started",
        "run.status",
        "run.completed",
        "run.failed",
        "run.cancelled",
        "step.decided",
        "model.started",
        "model.completed",
        "model.failed",
        "tool.started",
        "tool.completed",
        "tool.failed",
        "policy.decided",
        "approval.requested",
        "approval.resolved",
        "approval.expired",
        "approval.invalidated",
        "evidence.recorded",
        "budget.exceeded",
    }


def test_events_are_strictly_ordered_and_gapless(runs):
    for name, run in runs.items():
        events = run.events()
        assert [event["seq"] for event in events] == list(range(1, len(events) + 1)), name
        assert events[0]["type"] == "run.started"
        final = [event["type"] for event in events if event["type"] in ("run.completed", "run.failed", "run.cancelled")]
        if run.status == "awaiting_approval":
            assert final == []
        else:
            # Exactly one terminal event, and it is the last one.
            assert final == [events[-1]["type"]] == [f"run.{run.status}"], name


def test_the_order_of_events_tells_the_story_of_each_effect(runs):
    for name, run in runs.items():
        events = run.events()
        position = {}
        for event in events:
            position.setdefault((event["type"], event.get("effect")), event["seq"])
        for event in events:
            effect = event.get("effect")
            if event["type"] in ("model.started", "tool.started", "tool.failed", "policy.decided", "approval.requested"):
                # Nothing happens for an effect before the decision that proposed it.
                assert position[("step.decided", effect)] < event["seq"], (name, event)
            if event["type"] == "tool.started":
                # A deferred call starts only after it was requested and allowed.
                requested = position[("approval.requested", effect)]
                allowed = [e for e in events if e["type"] == "approval.resolved" and e["effect"] == effect and e["decision"] == "allow"]
                assert len(allowed) == 1 and requested < allowed[0]["seq"] < event["seq"], (name, event)
            if event["type"] in ("tool.completed", "model.completed", "model.failed"):
                started = "tool.started" if event["type"].startswith("tool") else "model.started"
                assert position[(started, effect)] < event["seq"], (name, event)
            if event["type"] == "evidence.recorded":
                assert position[("tool.completed", event["evidence"]["effect"])] < event["seq"], (name, event)
        # Every denied, expired or invalidated request is followed by a failed call, never a started one.
        for event in events:
            refused = event["type"] in ("approval.expired", "approval.invalidated") or (
                event["type"] == "approval.resolved" and event["decision"] == "deny"
            )
            if refused and run.status != "cancelled":
                later = [e["type"] for e in events if e["seq"] > event["seq"] and e.get("effect") == event["effect"]]
                assert "tool.failed" in later and "tool.started" not in later, (name, event)


def test_the_full_event_sequence_of_the_example():
    assert kinds(answer_all(start_repair()).events()) == [
        "run.started",
        "step.decided",  # model coder
        "model.started",
        "model.completed",
        "step.decided",  # tool check_patch, first patch
        "policy.decided",
        "approval.requested",
        "run.status",  # awaiting_approval
        "approval.resolved",
        "run.status",  # running
        "tool.started",
        "tool.completed",
        "evidence.recorded",  # failed
        "step.decided",  # model coder, with the failure
        "model.started",
        "model.completed",
        "step.decided",  # tool check_patch, second patch
        "policy.decided",
        "approval.requested",
        "run.status",
        "approval.resolved",
        "run.status",
        "tool.started",
        "tool.completed",
        "evidence.recorded",  # passed
        "step.decided",  # finish
        "run.completed",
    ]


def test_events_can_be_read_in_pages_from_a_cursor(runs, schema_problems):
    run = runs["completed"]
    everything = run.events()
    assert run.events(after=20) == everything[20:]
    assert run.events(after=5, limit=3) == everything[5:8]
    assert run.events(after=len(everything)) == [] and run.events(after=10_000) == []

    pages, cursor = [], 0
    while True:
        page = run.read_events(after=cursor, limit=4)
        assert schema_problems("host#EventsResult", page) == []
        pages.extend(page["events"])
        cursor = page["next"]
        if page["done"]:
            break
    assert pages == everything and cursor == len(everything)

    waiting = runs["waiting"].read_events(after=0, limit=100)
    assert waiting["done"] is False and waiting["status"] == "awaiting_approval" and waiting["next"] == 8

    for bad in (-1, 1.5, "3", None, True):
        with pytest.raises(HarnessError) as refused:
            run.events(after=bad)
        assert refused.value.code == "invalid_message"


# ----------------------------------------------------------------------------- host-facing shapes


def test_results_pending_requests_and_configurations_are_valid_against_the_schemas(runs, schema_problems):
    for name, run in runs.items():
        result = run.result
        assert schema_problems("host#ResultResult", result) == [], name
        assert ("error" in result) == (run.status == "failed"), name
        assert schema_problems("config#RunConfig", run.config) == [], name
        if "error" in result:
            assert schema_problems("common#Error", result["error"]) == [], name
    pending = runs["waiting"].pending
    assert schema_problems("host#PendingApproval", pending) == []
    assert schema_problems("host#PendingRequest", pending) == []
    assert schema_problems("common#ToolSpec", CHECK_PATCH.spec) == []


def test_resolve_and_cancel_return_valid_results_and_typed_errors(schema_problems):
    run = start_repair()
    assert schema_problems("host#ResolveResult", run.resolve("req_1", allow=True)) == []
    for request_id, allow in (("req_1", True), ("req_1", False), ("req_9", True), ("req_2", "maybe")):
        with pytest.raises(HarnessError) as refused:
            run.resolve(request_id, allow=allow)
        assert schema_problems("common#Error", refused.value.error) == []
    assert schema_problems("host#RunSnapshot", run.cancel()) == []


# ----------------------------------------------------------------------------- the hand-written checks


def reply_fixtures() -> list:
    return [
        pytest.param(path, id=f"{validity}-{definition}-{path.stem}")
        for validity in ("valid", "invalid")
        for definition in ("DecideReply", "DecideReplyBase")
        for path in sorted((PROTOCOL / "fixtures" / validity / "controller" / definition).glob("*.json"))
    ]


@pytest.mark.parametrize("path", reply_fixtures())
def test_the_runtime_accepts_a_reply_exactly_when_the_base_schema_does(path, schema_problems):
    reply = json.loads(path.read_text(encoding="utf-8"))
    by_schema = schema_problems("controller#DecideReplyBase", reply) == []
    try:
        kind, _ = check_decide_reply(reply, reply.get("id") if isinstance(reply, dict) else None)
        by_hand = kind == "decision"
    except Rejected:
        by_hand = False
    assert by_hand == by_schema


def test_reply_fixtures_were_found():
    assert len(reply_fixtures()) >= 40


@pytest.mark.parametrize(
    "name, code, data",
    [
        ("input-action-not-negotiated", "unsupported_action", {"type": "input", "capability": "input"}),
        ("checkpoint-action-not-negotiated", "unsupported_action", {"type": "checkpoint", "capability": "checkpoint"}),
        ("spawn-action-not-negotiated", "unsupported_action", {"type": "spawn", "capability": "children"}),
        ("join-action-not-negotiated", "unsupported_action", {"type": "join", "capability": "children"}),
        ("emit-not-negotiated", "unsupported_capability", {"capability": "emit"}),
        ("workspace-not-negotiated", "unsupported_capability", {"capability": "workspaces"}),
        ("version-2", "unsupported_version", {"received": 2, "supported": {"min": 1, "max": 1}}),
    ],
)
def test_what_the_base_profile_excludes_is_rejected_with_the_code_of_the_specification(name, code, data):
    reply = json.loads((PROTOCOL / "fixtures" / "invalid" / "controller" / "DecideReplyBase" / f"{name}.json").read_text(encoding="utf-8"))
    with pytest.raises(Rejected) as rejected:
        check_decide_reply(reply, reply["id"])
    assert rejected.value.error["code"] == code and rejected.value.error["data"] == data


def test_checks_come_in_the_order_of_the_specification():
    def code(reply, request_id="r/0"):
        with pytest.raises(Rejected) as rejected:
            check_decide_reply(reply, request_id)
        return rejected.value.error["code"]

    everything_wrong = {"v": 2, "id": "other/0", "emit": [], "action": {"type": "input"}}
    assert code(everything_wrong) == "unsupported_version"  # the version comes before the correlation
    assert code({**everything_wrong, "v": 1}) == "mismatched_reply"  # ... which comes before capabilities
    assert code({**everything_wrong, "v": 1, "id": "r/0"}) == "unsupported_action"  # action type, then gated members
    assert code({"v": 1, "id": "r/0", "emit": [], "action": {"type": "finish"}}) == "unsupported_capability"
    assert code({"v": 1, "id": "r/0", "action": {"type": "finish"}}) == "invalid_message"  # the shape comes last
    assert code({"v": 1, "action": {"type": "finish"}, "state": {}}) == "invalid_message"  # no id can be read


def test_a_well_formed_error_reply_is_passed_on_and_a_malformed_one_is_not():
    error = {"code": "internal", "message": "cannot decide", "data": {"why": "?"}}
    assert check_decide_reply({"v": 1, "id": "r/0", "error": error}, "r/0") == ("error", error)
    assert check_decide_reply({"v": 1, "id": "r/0", "error": {"code": "x_mine", "message": "m"}, "x_note": 1}, "r/0")[0] == "error"
    for broken in ({"code": "nope", "message": "m"}, {"code": "internal"}, "internal", {"code": "internal", "message": "m", "extra": 1}):
        with pytest.raises(Rejected) as rejected:
            check_decide_reply({"v": 1, "id": "r/0", "error": broken}, "r/0")
        assert rejected.value.error["code"] == "invalid_message"


def malformed_lines() -> list:
    return [pytest.param(path, id=path.stem) for path in sorted((PROTOCOL / "fixtures" / "malformed").glob("*.raw"))]


@pytest.mark.parametrize("path", malformed_lines())
def test_no_malformed_line_of_the_protocol_fixtures_is_accepted(path):
    lines = path.read_bytes().split(b"\n")
    assert any(line for line in lines)
    for line in lines:
        if is_blank(line):
            continue  # receivers ignore blank lines; they are not messages
        with pytest.raises(Malformed):
            decode_line(line)


def test_malformed_fixtures_were_found():
    assert len(malformed_lines()) >= 12


@pytest.mark.parametrize(
    "line",
    [
        b'{"a":1,"a":2}',
        b'{"a":1e999}',
        b'{"a":-Infinity}',
        b'{"a":"\\ud800"}',
        b'{"a":"\xff"}',
        b'{"a":1}\n{"b":2}',
        b'{"a":"line\rbreak"}',
        b"\xef\xbb\xbf{}",
        b"[]",
        b"null",
        b"{} {}",
        b"[" * 100_000,
    ],
)
def test_other_lines_that_are_not_messages_are_refused(line):
    with pytest.raises(Malformed):
        decode_line(line)


def test_lines_a_receiver_must_accept():
    assert decode_line(b'{"a":1}\r\n') == {"a": 1}
    assert decode_line(b'{"a":1}\n') == {"a": 1}
    text = '{"a":"\u2028 \u2029 \u0085 é 𝄞 \\ud834\\udd1e \\n"}'
    assert decode_line(text.encode("utf-8")) == {"a": "\u2028 \u2029 \u0085 é 𝄞 𝄞 \n"}
    assert is_blank(b"") and is_blank(b" \t\r\n") and not is_blank(b"\xc2\xa0")


def test_what_is_sent_is_one_line_whatever_the_content():
    message = {"v": 1, "id": "r/0", "text": "a\nb\rc\u2028d\u0085e\x00f \"q\" \\ é 𝄞"}
    line = encode(message)
    assert "\n" not in line and "\r" not in line
    assert decode_line(line.encode("utf-8")) == message
    for value in (float("nan"), float("inf")):
        with pytest.raises(ValueError):
            encode({"v": value})


def test_canonical_json_follows_rfc_8785():
    # The example of RFC 8785, section 3.2.3.
    value = {
        "numbers": [333333333.33333329, 1e30, 4.50, 2e-3, 0.000000000000000000000000001],
        "string": "\u20ac$\u000f\u000aA'\u0042\u0022\u005c\\\"/",
        "literals": [None, True, False],
    }
    assert canonical_json(value) == (
        '{"literals":[null,true,false],"numbers":[333333333.3333333,1e+30,4.5,0.002,1e-27],'
        '"string":"€$\\u000f\\nA\'B\\"\\\\\\\\\\"/"}'
    )
    assert canonical_json({"b": 1, "a": {"d": [], "c": {}}, "": 0}) == '{"":0,"a":{"c":{},"d":[]},"b":1}'
    assert canonical_json({"\u20ac": 1, "\r": 2, "\ufb33": 3, "1": 4, "\U0001f600": 5, "\u0080": 6, "\u00f6": 7}) == (
        '{"\\r":2,"1":4,"\u0080":6,"\u00f6":7,"\u20ac":1,"\U0001f600":5,"\ufb33":3}'
    )
    assert canonical_json([1.0, -0.0, 100, 1e21, 1e-7, 123456789012345680000]) == "[1,0,100,1e+21,1e-7,123456789012345680000]"
    # The order of members does not change the hash an approval is bound to.
    assert args_hash({"a": 1, "b": [True, None]}) == args_hash({"b": [True, None], "a": 1})
    assert args_hash({"a": 1}) != args_hash({"a": 1.5})
