"""The script journal is shared by Python, Go, Rust and TypeScript: in every scenario the script controllers
decide each request identically (state, action and custom events, or the same error), each continuing
from the others' states. These are the scenarios of bindings/go/script_journal_test.go and
bindings/go/script_edge_test.go, with Python as a third language and TypeScript (its helper, run with node
22.18 or later) as a fourth."""

from __future__ import annotations

import json
import re
from typing import Any, Iterator

import pytest

from reins import _json

import journal
from journal import Decided, Languages, journal_scenario, request_line

from conftest import PROTOCOL


@pytest.fixture
def languages() -> Iterator[Languages]:
    started = Languages()
    try:
        yield started
    finally:
        started.close()


def digest(args: dict[str, Any]) -> str:
    return _json.args_hash(args)


def dumps(value: Any) -> str:
    return _json.dumps_text(value)


SHOUT_FAILURE = "test_empty_input: expected '' but got '!'"


def repair_responder(models: list[str]) -> journal.Responder:
    attempt = [0]

    def respond(step: int, action: dict[str, Any]) -> str:
        if action["type"] == "model":
            patch = models[attempt[0] % len(models)]
            attempt[0] += 1
            return '{"type":"model","name":"coder","value":{"patch":' + json.dumps(patch) + "}}"
        if action["args"].get("patch") == "second":
            return (
                '{"type":"tool","name":"check_patch","value":{"passed":true},"evidence":[{"name":"check_patch",'
                '"passed":true,"summary":"2 of 2 passed","call":"call_4","effect":"run/3","tool":"check_patch",'
                '"workspace":"ws_1","revision":"rev_1"}]}'
            )
        return (
            '{"type":"tool","name":"check_patch","value":{"passed":false,"failure":' + json.dumps(SHOUT_FAILURE) + '},'
            '"evidence":[{"name":"check_patch","passed":false,"call":"call_2","effect":"run/1","tool":"check_patch","data":null}]}'
        )

    return respond


def probe_responder(answer: str) -> journal.Responder:
    def respond(step: int, action: dict[str, Any]) -> str:
        kind = action["type"]
        if kind == "model":
            return (
                '{"type":"model","name":"coder","value":{"note":"note ' + str(action["args"]["i"]) + '","float":1.50,'
                '"big":12345678901234567890,"tiny":-0,"exp":1E-7,"text":"\\u0001\\u007fé\\u2028\\"\\\\"}}'
            )
        if kind == "tool":
            if action["name"] == "missing":
                return '{"type":"tool","name":"missing","error":{"code":"x_missing","message":"there is no such tool","data":{"tool":"missing"}}}'
            if action.get("workspace") == "ws_2":
                return '{"type":"tool","name":"workspace.read","error":{"code":"not_found","message":"no a.txt","retryable":false,"data":{}}}'
            return (
                '{"type":"tool","name":"workspace.read","value":{"text":"hello"},"evidence":[{"name":"read","passed":true,'
                '"call":"c1","effect":"run/3","tool":"workspace.read","data":null}]}'
            )
        if kind == "checkpoint":
            return '{"type":"checkpoint","value":{}}'
        if kind == "input":
            return '{"type":"input","value":' + json.dumps(answer) + "}"
        raise AssertionError(f"an unexpected action {action}")

    return respond


def test_repair_journals_are_shared(languages: Languages) -> None:
    decisions = journal_scenario(
        languages,
        "repair",
        '{"task":"Return an empty string if the input is empty.","max_attempts":2}',
        repair_responder(["first", "second"]),
    )
    assert len(decisions) == 5 and decisions[-1].action()["type"] == "finish", decisions
    assert decisions[-1].action()["output"] == {"patch": "second", "attempts": 2}

    decisions = journal_scenario(languages, "repair", '{"task":"t","max_attempts":1}', repair_responder(["first"]))
    assert "still fails after 1 attempts" in decisions[-1].action()["error"]["message"]

    decisions = journal_scenario(
        languages,
        "repair",
        '{"task":"t","max_attempts":2.0}',
        lambda step, action: '{"type":"model","name":"coder","error":{"code":"model_failed","message":"overloaded","retryable":true}}',
    )
    assert decisions[-1].action()["error"]["message"] == "model action failed"


def test_actions_are_asked_for_when_they_are_awaited(languages: Languages) -> None:
    # Two actions created first and awaited in the other order: b is the first step in Rust, Python and
    # TypeScript (their actions are lazy), and Go's version calls b first; an action never awaited is never
    # asked for.
    decisions = journal_scenario(
        languages,
        "deferred",
        "{}",
        lambda step, action: json.dumps({"type": "tool", "name": action["name"], "value": action["name"]}),
    )
    assert [decision.action() for decision in decisions] == [
        {"type": "tool", "name": "b", "args": {"n": 2}},
        {"type": "tool", "name": "a", "args": {"n": 1}},
        {"type": "finish", "output": {"a": "a", "b": "b"}},
    ]


def test_the_typescript_script_runner_takes_part(languages: Languages) -> None:
    if journal.typescript_command() is None:
        pytest.skip(journal._typescript_problem)
    assert [name for name, _ in languages.deciders()] == ["Rust", "Go", "Python", "TypeScript"]


@pytest.mark.parametrize("answer", ["done", "blocked", "workspace", "fail", "tool error"])
def test_probe_journals_are_shared(languages: Languages, answer: str) -> None:
    decisions = journal_scenario(languages, "probe", '{"n":2}', probe_responder(answer))
    assert decisions[-1].reply is not None, decisions[-1]
    action = decisions[-1].action()
    if answer == "done":
        assert action["type"] == "finish" and action["output"]["read"] == {"text": "hello"}
        assert action["output"]["other"] == {"code": "not_found"}
        assert action["output"]["evidence"][0]["data"] is None and "data" in action["output"]["evidence"][0]
    elif answer == "tool error":
        assert action["error"]["code"] == "blocked"
        assert action["error"]["message"] == "a script action failed: there is no such tool"
        assert action["error"]["data"]["cause"]["code"] == "x_missing"


@pytest.mark.parametrize("input", ['{"n":0}', "null"])
def test_probe_without_models(languages: Languages, input: str) -> None:
    journal_scenario(languages, "probe", input, probe_responder("done"))


def test_what_each_language_rejects(languages: Languages) -> None:
    """States and events no runtime would send fail every language the same way: code internal, the same
    data (data.reason of section 6.8.7) and the same message."""
    first_model = digest({"i": 0, "ratio": 0.5, "text": "é\u2028<&>\U0001F600"})

    def probe(state: str, event: str) -> str:
        return request_line("run/9", '{"n":1}', state, event)

    pending = '{"type":"model","name":"coder","args":"' + first_model + '"}'
    other_pending = '{"type":"model","name":"coder","args":"sha256:' + "0" * 64 + '"}'
    model_event = '{"type":"model","name":"coder","value":{"note":"x"}}'
    repair_model = digest({"task": "t"})
    repair_tool = digest({"patch": "p"})
    cases = {
        "no journal": ("probe", probe('{"journal":{"not":"an array"}}', '{"type":"start"}'), "bad_journal", "the script journal is not an array"),
        "null journal": ("probe", probe('{"journal":null}', '{"type":"start"}'), "bad_journal", "the script journal is not an array"),
        "extra member": (
            "probe",
            probe('{"journal":[],"x_more":1}', '{"type":"start"}'),
            "bad_journal",
            'the script state has the member "x_more"; it holds journal and pending only',
        ),
        "start twice": (
            "probe",
            probe('{"journal":[],"pending":' + pending + "}", '{"type":"start"}'),
            "unexpected_event",
            "a start event for a script that already ran",
        ),
        "no pending": ("probe", probe('{"journal":[]}', model_event), "unexpected_event", "a model event without a pending script action"),
        "wrong outcome": (
            "probe",
            probe('{"journal":[],"pending":' + pending + "}", '{"type":"checkpoint","value":{}}'),
            "unexpected_event",
            "the outcome of checkpoint - arrived while the script waited for model coder",
        ),
        "pending not an object": (
            "probe",
            probe('{"journal":[],"pending":7}', model_event),
            "bad_journal",
            "the pending action of the script is not an action",
        ),
        "pending args not a digest": (
            "probe",
            probe('{"journal":[],"pending":{"type":"model","name":"coder","args":"sha256:0000"}}', model_event),
            "bad_journal",
            "the pending action of the script is not an action",
        ),
        "other arguments": (
            "probe",
            probe('{"journal":[],"pending":' + other_pending + "}", model_event),
            "not_deterministic",
            "step 1 asked for model coder",
        ),
        "other name": (
            "probe",
            probe('{"journal":[{"type":"model","name":"writer","args":"' + first_model + '","value":1}]}', '{"type":"start"}'),
            "not_deterministic",
            "but the journal records model writer",
        ),
        "entry not an object": ("probe", probe('{"journal":[5]}', '{"type":"start"}'), "bad_journal", "an entry of the script journal is not an entry"),
        "error outcome": (
            "probe",
            probe(
                '{"journal":[],"pending":' + pending + "}",
                '{"type":"model","name":"coder","error":{"code":"x_fine","message":"m","data":{"big":12345678901234567890}}}',
            ),
            None,
            None,
        ),
        "unreadable error": (
            "probe",
            probe(
                '{"journal":[{"type":"model","name":"coder","args":"' + first_model + '","error":{"code":"bogus","message":"m"}}]}',
                '{"type":"start"}',
            ),
            "bad_journal",
            "journal entry 0 holds an unreadable error",
        ),
        "ended early": (
            "repair",
            request_line(
                "run/9",
                '{"task":"t"}',
                '{"journal":['
                '{"type":"model","name":"coder","args":"' + repair_model + '","value":{"patch":"p"}},'
                '{"type":"tool","name":"check_patch","args":"' + repair_tool + '","value":{"passed":true}},'
                '{"type":"tool","name":"check_patch","args":"' + repair_tool + '","value":{"passed":true}}]}',
                '{"type":"start"}',
            ),
            "not_deterministic",
            "the script is not deterministic: the script ended after 2 steps, but the journal records 3",
        ),
    }
    for name, (script, request, reason, message) in cases.items():
        decided = languages.decide_all(script, request)
        rust = decided[0][1]
        if reason is None:
            assert rust.error is None, (name, rust)
            continue
        assert rust.error is not None and rust.error["code"] == "internal", (name, rust)
        assert rust.error["data"]["reason"] == reason and message in rust.error["message"], (name, rust)
    steps = {
        "other arguments": 0,
        "other name": 0,
        "ended early": 2,
    }
    for name, step in steps.items():
        rust = languages.decide_all(*cases[name][:2])[0][1]
        assert rust.error is not None and rust.error["data"] == {"reason": "not_deterministic", "step": step}, (name, rust)


def test_the_journal_bound_is_measured_identically(languages: Languages) -> None:
    first = languages.decide_all("probe", request_line("run/9", '{"n":1}', "{}", '{"type":"start"}'))[0][1]
    outcomes = []
    for size in (1 << 20) - 520, (1 << 20) - 260, 1 << 20:
        text = "é \"x" * (size // 8)
        event = '{"type":"model","name":"coder","value":{"note":' + json.dumps(text) + ',"n":[1.0,1e21,1.5e-7,100000000000000000000]}}'
        outcomes.append(languages.decide_all("probe", request_line("run/9", '{"n":1}', first.raw_state(), event))[0][1])
    assert outcomes[0].reply is not None
    assert outcomes[2].error is not None and outcomes[2].error["message"].startswith("the script journal needs ")


# --- edge cases: bindings/go/script_edge_test.go -----------------------------------------------------------

EDGE_TEXT = "\u0000\u0001\u001f\u007f\"\\/\b\f\n\r\t  <&>é" + "é￿\U0001F600שלום"

EDGE_KEYS = {
    "": 0, "\u0000": 1, "\u0000workspace": "not the workspace", "a": 2, "A": 3, "é": 4,
    "é": 5, "": 6, "￿": 7, "\U0001F600": 8, " ": 9, "שלום": 10, "~": 11,
}

EDGE_NUMBERS = (
    '{"u64max":18446744073709551615,"i64min":-9223372036854775808,'
    '"two53plus1":9007199254740993,"negzero":-0,"negzerof":-0.0,"one":1.0,"onefifty":1.50,'
    '"e21":1e21,"E21":1E+21,"tiny":5e-324,"max":1.7976931348623157e308,"sum":0.30000000000000004,'
    '"small":1.5e-7,"frac":123456789.12345679,"neg":-1.5e300}'
)


def nested(depth: int) -> str:
    return '{"a":[' * depth + '"bottom"' + "]}" * depth


def echo_responder(step: int, action: dict[str, Any]) -> str:
    name = action.get("name", "")
    kind = action["type"]
    if kind == "model":
        return (
            '{"type":"model","name":' + json.dumps(name) + ',"value":{"text":' + json.dumps(EDGE_TEXT) + ',"keys":'
            + json.dumps(EDGE_KEYS) + ',"numbers":' + EDGE_NUMBERS + ',"deep":' + nested(40) + ',"step":' + str(step) + "}}"
        )
    if kind == "tool":
        if name.startswith("fails"):
            return (
                '{"type":"tool","name":' + json.dumps(name) + ',"error":{"code":"x_tool_broke","message":'
                + json.dumps("it broke: " + EDGE_TEXT) + ',"retryable":false,"data":{"text":' + json.dumps(EDGE_TEXT)
                + ',"numbers":' + EDGE_NUMBERS + "}}}"
            )
        return (
            '{"type":"tool","name":' + json.dumps(name) + ',"value":{"text":' + json.dumps(EDGE_TEXT) + ',"numbers":'
            + EDGE_NUMBERS + '},"evidence":['
            '{"name":"check","passed":true,"summary":' + json.dumps(EDGE_TEXT) + ',"call":"c_1","effect":"run/1","tool":'
            + json.dumps(name) + ',"data":{"keys":' + json.dumps(EDGE_KEYS) + "}},"
            '{"name":"check.2","passed":false,"call":"c_2","effect":"run/2","tool":' + json.dumps(name)
            + ',"workspace":"ws_2","revision":"rev_9","data":null}]}'
        )
    if kind == "checkpoint":
        return '{"type":"checkpoint","value":{}}'
    if kind == "input":
        return '{"type":"input","value":' + json.dumps(EDGE_TEXT) + "}"
    raise AssertionError(f"an unexpected action {action}")


def echo_input(*calls: Any) -> str:
    return '{"calls":[' + ",".join(call if isinstance(call, str) else json.dumps(call) for call in calls) + "]}"


def final_output(decisions: list[Decided]) -> dict[str, Any]:
    action = decisions[-1].action()
    assert action["type"] == "finish", decisions[-1]
    return action["output"]


def result_messages(output: dict[str, Any]) -> list[str]:
    return [(result.get("error") or {}).get("message", "") for result in output["results"]]


def test_unicode_numbers_and_nesting(languages: Languages) -> None:
    long = 'abé\U0001F600 "' * 20000
    args = '{"keys":' + json.dumps(EDGE_KEYS) + ',"text":' + json.dumps(EDGE_TEXT) + ',"deep":' + nested(40) + ',"numbers":' + EDGE_NUMBERS + "}"
    decisions = journal_scenario(
        languages,
        "echo",
        echo_input(
            {"kind": "emit", "name": "x_before", "data": {"text": EDGE_TEXT}},
            '{"kind":"model","name":"coder","args":' + args + "}",
            '{"kind":"tool","name":"fs.read-1","args":' + args + "}",
            '{"kind":"tool_in","name":"fs.read-1","workspace":"ws_2","args":' + args + "}",
            {"kind": "tool", "name": "fails.too", "args": {"\u0000workspace": "ws_2"}},
            {"kind": "input", "prompt": EDGE_TEXT},
            {"kind": "checkpoint", "label": "חצי \U0001F600"},
            {"kind": "checkpoint"},
            {"kind": "model", "name": "coder", "args": {"long": long}},
        ),
        echo_responder,
    )
    assert len(decisions) == 9
    assert result_messages(final_output(decisions))[4] == "it broke: " + EDGE_TEXT


def test_custom_events(languages: Languages) -> None:
    decisions = journal_scenario(
        languages,
        "echo",
        echo_input(
            {"kind": "emit", "name": "x_none"},
            {"kind": "emit", "name": "x_null", "data": None},
            {"kind": "emit", "name": "x_text", "data": EDGE_TEXT},
            '{"kind":"emit","name":"x_numbers","data":' + EDGE_NUMBERS + "}",
            {"kind": "checkpoint", "label": ""},
            {"kind": "emit", "name": "x_after", "data": []},
        ),
        echo_responder,
    )
    emitted = decisions[0].reply["emit"]  # type: ignore[index]
    assert len(emitted) == 4 and "data" not in emitted[0] and emitted[1] == {"name": "x_null", "data": None}
    assert len(decisions) == 2
    assert [item["name"] for item in decisions[1].reply["emit"]] == ["x_after"]  # type: ignore[index]


def test_rejected_arguments(languages: Languages) -> None:
    """An action the script cannot describe (a name that is not a Name, a workspace that is not a
    WorkspaceId, arguments that are neither an object nor null) fails the decision with bad_arguments in
    every language; the script does not see it as an error it could catch (section 6.8.7). "_ok" as a model
    and as a tool are the only valid calls."""
    calls: list[Any] = []
    names = [
        "", "a b", "é", "é", "\u0000", "a​b", "­", "aা", "ﾞ",
        "x\U0001F3FB", "͸", 'a"b\\c\n', "_ok", "x" + "y" * 128, "-a",
    ]
    for name in names:
        calls.append({"kind": "model", "name": name})
        calls.append({"kind": "tool", "name": name})
    for workspace in ["", "ws 1", "ws_é", "\u007f", "w" * 201, "á"]:
        calls.append({"kind": "tool_in", "name": "read", "workspace": workspace})
    for args in ["5", "1.0", "1e21", "-0", json.dumps("é \u0001"), '[1,"x"]', "true", "false", '[{"a":{}}]']:
        calls.append('{"kind":"model","name":"coder","args":' + args + "}")
        calls.append('{"kind":"tool","name":"read","args":' + args + "}")
    valid = 0
    for call in calls:
        # Each call after a checkpoint, so that the refusal comes when a journal is replayed too.
        decisions = journal_scenario(languages, "echo", echo_input({"kind": "checkpoint"}, call), echo_responder)
        last = decisions[-1]
        if last.error is None:
            valid += 1
            assert len(decisions) == 3 and result_messages(final_output(decisions)) == ["", ""], (call, decisions)
        else:
            assert len(decisions) == 2, (call, decisions)
            assert last.error["code"] == "internal" and last.error["data"] == {"reason": "bad_arguments"}, (call, last)
    assert valid == 2


@pytest.mark.parametrize("name", ["x é", "", "x́"])
def test_an_invalid_custom_event_name_fails_the_decision(languages: Languages, name: str) -> None:
    decisions = journal_scenario(
        languages, "echo", echo_input({"kind": "emit", "name": name, "data": 1}, {"kind": "checkpoint"}), echo_responder
    )
    assert decisions[-1].error is not None and decisions[-1].error["message"].endswith("is not a valid name")
    assert decisions[-1].error["data"] == {"reason": "bad_arguments"}


def test_hand_written_journals(languages: Languages) -> None:
    tool_args = digest({})
    input_args = digest({"prompt": "p"})
    tool_only = echo_input({"kind": "tool", "name": "read"})
    tool_then_input = echo_input({"kind": "tool", "name": "read"}, {"kind": "input", "prompt": "p"})

    def entry(rest: str) -> str:
        return request_line(
            "run/5", tool_only, '{"journal":[{"type":"tool","name":"read","args":"' + tool_args + '",' + rest + "}]}", '{"type":"start"}'
        )

    def request(state: str) -> str:
        return request_line("run/5", tool_then_input, state, '{"type":"start"}')

    evidence = '"value":1,"evidence":[{"name":"c","passed":true,"call":"c1","effect":"run/1","tool":"read"'
    cases = {
        "error with null retryable": entry('"error":{"code":"x_a","message":"m","retryable":null}'),
        "error with null data": entry('"error":{"code":"x_a","message":"m","data":null}'),
        "error with a stray member": entry('"error":{"code":"x_a","message":"m","x_extra":1}'),
        "error without a message": entry('"error":{"code":"x_a"}'),
        "error with a bad code": entry('"error":{"code":"x_","message":"m"}'),
        "error that is a string": entry('"error":"broken"'),
        "evidence with null members": entry(evidence + ',"summary":null,"workspace":null,"revision":null}]'),
        "evidence with a stray member": entry(evidence + ',"x_more":1}]'),
        "evidence that is not a list": entry('"value":1,"evidence":{"name":"c"}'),
        "evidence with a workspace but no revision": entry(evidence + ',"workspace":"ws_2"}]'),
        "evidence with a revision but no workspace": entry(evidence + ',"revision":"rev_2"}]'),
        "evidence with a workspace and its revision": entry(evidence + ',"workspace":"ws_2","revision":"rev_2"}]'),
        "no value": entry('"evidence":[]'),
        "input with a name": request(
            '{"journal":[{"type":"tool","name":"read","args":"' + tool_args + '","value":1},'
            '{"type":"input","name":"p","args":"' + input_args + '","value":2}]}'
        ),
        "input with a null name": request(
            '{"journal":[{"type":"tool","name":"read","args":"' + tool_args + '","value":1},'
            '{"type":"input","name":null,"args":"' + input_args + '","value":2}]}'
        ),
        "name that is a number": request('{"journal":[{"type":"tool","name":7,"args":"' + tool_args + '","value":1}]}'),
        "args that are a number": request('{"journal":[{"type":"tool","name":"read","args":7,"value":1}]}'),
    }
    for name, line in cases.items():
        try:
            languages.decide_all("echo", line)
        except AssertionError as failure:
            raise AssertionError(f"{name}: {failure}") from None


def test_the_journal_bound_to_the_byte(languages: Languages) -> None:
    input = echo_input({"kind": "model", "name": "coder"})
    first = languages.decide_all("echo", request_line("run/0", input, "{}", '{"type":"start"}'))[0][1]

    def outcome(padding: int) -> Decided:
        value = (
            '{"text":' + json.dumps(EDGE_TEXT) + ',"keys":' + json.dumps(EDGE_KEYS) + ',"numbers":' + EDGE_NUMBERS
            + ',"pad":"' + "a" * padding + '"}'
        )
        event = '{"type":"model","name":"coder","value":' + value + "}"
        return languages.decide_all("echo", request_line("run/1", input, first.raw_state(), event))[0][1]

    over = outcome(1 << 20)
    match = re.fullmatch(r"the script journal needs (\d+) bytes, more than its limit of 1048576 bytes", over.error["message"])  # type: ignore[index]
    assert match, over
    exact = (2 << 20) - int(match.group(1))
    assert outcome(exact).reply is not None
    assert outcome(exact + 1).error["message"] == "the script journal needs 1048577 bytes, more than its limit of 1048576 bytes"  # type: ignore[index]


UNSTABLE_MODES = {
    "order": "the script is not deterministic: step 1 asked for tool b with arguments {b}, but the journal records tool a with arguments {a}",
    "args": "the script is not deterministic: step 1 asked for tool a with arguments {at}, but the journal records tool a with arguments {a}",
    "fewer": "the script is not deterministic: the script ended after 0 steps, but the journal records 1",
    "extra": "the script is not deterministic: step 1 asked for checkpoint - with arguments {extra}, but the journal records tool a with arguments {a}",
}


@pytest.mark.parametrize("mode", sorted(UNSTABLE_MODES))
def test_unstable_scripts_fail_the_same_way(mode: str) -> None:
    want = UNSTABLE_MODES[mode].format(
        a=digest({"n": 1}), b=digest({"n": 2}), at=digest({"n": 1, "at": "second run"}), extra=digest({"label": "extra"})
    )
    languages = Languages()
    try:
        journal.unstable_runs[0] = 0
        decisions = journal_scenario(
            languages,
            "unstable",
            json.dumps({"mode": mode}),
            lambda step, action: '{"type":"tool","name":' + json.dumps(action["name"]) + ',"value":null}',
        )
    finally:
        languages.close()
    last = decisions[-1]
    assert len(decisions) == 2 and last.error is not None and last.error["code"] == "internal" and last.error["message"] == want
    # The first entry that differs, or (fewer) the first one the script did not reach.
    assert last.error["data"] == {"reason": "not_deterministic", "step": 0}, last


def test_an_outcome_for_another_action() -> None:
    a = digest({"n": 1})
    state = '{"journal":[],"pending":{"type":"tool","name":"a","args":"' + a + '"}}'
    languages = Languages()
    try:
        journal.unstable_runs[0] = 0
        for event, want in {
            '{"type":"model","name":"a","value":1}': "the outcome of model a arrived while the script waited for tool a",
            '{"type":"tool","name":"b","value":1}': "the outcome of tool b arrived while the script waited for tool a",
            '{"type":"input","value":1}': "the outcome of input - arrived while the script waited for tool a",
            '{"type":"checkpoint","value":{}}': "the outcome of checkpoint - arrived while the script waited for tool a",
            '{"type":"tool","name":"a","value":"é "}': "",
        }.items():
            rust = languages.decide_all("unstable", request_line("run/1", '{"mode":"order"}', state, event))[0][1]
            if want:
                assert rust.error is not None and rust.error["message"] == want, (event, rust)
                assert rust.error["data"] == {"reason": "unexpected_event"}, (event, rust)
            else:
                assert rust.error is None, rust
    finally:
        languages.close()


def test_the_python_repair_script_matches_the_recorded_exchanges() -> None:
    """The events of protocol/fixtures/exchanges/repair*.jsonl (recorded with the hand-written repair
    controller) replayed through the Python repair script: it proposes the same actions in the same order."""
    for name in ("repair", "repair-blocked", "repair-denied"):
        path = PROTOCOL / "fixtures" / "exchanges" / f"{name}.jsonl"
        lines = path.read_text().strip().split("\n")
        state = "{}"
        request: dict[str, Any] = {}
        for index, line in enumerate(lines):
            if index % 2 == 0:
                request = _json.parse_line(line.encode("utf-8"))
                continue
            recorded = _json.parse_line(line.encode("utf-8"))
            decided = journal.python_decide(
                "repair",
                request_line(request["id"], _json.dumps_text(request["input"]), state, _json.dumps_text(request["event"])),
            )
            assert decided.reply is not None, (name, index, decided)
            assert _json.equal(decided.action(), recorded["action"]), (name, index, decided.action(), recorded["action"])
            assert "emit" not in decided.reply and "emit" not in recorded, (name, index)
            state = decided.raw_state()


def reversed_members(value: Any) -> Any:
    """value with the members of every object in reverse order (a store or another language may write
    them in any order)."""
    if isinstance(value, dict):
        return {key: reversed_members(value[key]) for key in reversed(list(value))}
    if isinstance(value, list):
        return [reversed_members(item) for item in value]
    return value


def test_member_order_of_a_journal_does_not_matter(languages: Languages) -> None:
    """Each language continues a journal whose objects (the state, its entries, their values and the
    arguments of the next action) list their members in another order: the same decisions, since entries
    are read by member name and arguments are hashed in their canonical form."""
    calls = echo_input(
        '{"kind":"model","name":"coder","args":{"b":1,"a":"é","n":{"z":[1,{"y":2,"x":1}]}}}',
        '{"kind":"tool","name":"fs.read-1","args":{"path":"\U0001F600.txt","mode":"r"}}',
        '{"kind":"tool","name":"fs.read-1","args":{"mode":"r","path":"\U0001F600.txt"}}',
        {"kind": "checkpoint", "label": "שלום"},
    )
    reordered_input = _json.dumps_text(reversed_members(_json.loads(calls)))
    state = "{}"
    event = '{"type":"start"}'
    for step in range(5):
        plain = languages.decide_all("echo", request_line(f"run/{step}", calls, state, event))
        reordered = languages.decide_all(
            "echo", request_line(f"run/{step}", reordered_input, _json.dumps_text(reversed_members(_json.loads(state))), event)
        )
        for (name, a), (_, b) in zip(plain, reordered):
            assert a.error is None and b.error is None, (name, a, b)
            # The input lists its calls' arguments in another order too: the actions are equal as JSON.
            assert _json.equal(a.action(), b.action()) and _json.equal(a.reply["state"], b.reply["state"]), (name, a, b)  # type: ignore[index]
        action = plain[0][1].action()
        if action["type"] == "finish":
            assert len(action["output"]["results"]) == 4
            return
        state = plain[step % 3][1].raw_state()
        event = echo_responder(step, action)
    raise AssertionError("the echo script did not finish")


def test_strings_are_compared_without_normalization(languages: Languages) -> None:
    """The journal recorded a tool call whose argument is "é" precomposed; the script now asks with "é"
    decomposed: the hashes differ (section 2.6: no normalization), and every language reports the same
    determinism error."""
    nfc, nfd = "é", "é"
    recorded = digest({"text": nfc})
    asked = digest({"text": nfd})
    assert recorded != asked
    line = request_line(
        "run/1",
        echo_input({"kind": "tool", "name": "t", "args": {"text": nfd}}),
        '{"journal":[{"type":"tool","name":"t","args":"' + recorded + '","value":1}]}',
        '{"type":"start"}',
    )
    decided = languages.decide_all("echo", line)
    for _, outcome in decided:
        assert outcome.error is not None and outcome.error["message"] == (
            f"the script is not deterministic: step 1 asked for tool t with arguments {asked}, "
            f"but the journal records tool t with arguments {recorded}"
        ), outcome


def test_reordered_effects_in_a_journal(languages: Languages) -> None:
    """A journal whose entries are in another order than the script's actions (two tools with non-ASCII
    arguments swapped, or a model call moved before a tool call): a determinism error at the first entry
    that differs, identical in every language; the same journal in order continues."""
    first = {"path": "a/\U0001F600", "text": EDGE_TEXT}
    second = {"path": "b/ü", "big": 9007199254740991}
    calls = echo_input({"kind": "tool", "name": "t", "args": first}, {"kind": "model", "name": "coder", "args": second},
                       {"kind": "tool", "name": "t", "args": second})
    entries = {
        "tool-first": '{"type":"tool","name":"t","args":"' + digest(first) + '","value":1}',
        "model": '{"type":"model","name":"coder","args":"' + digest(second) + '","value":{"text":"x"}}',
        "tool-second": '{"type":"tool","name":"t","args":"' + digest(second) + '","value":2}',
    }
    in_order = languages.decide_all("echo", request_line(
        "run/3", calls, '{"journal":[' + ",".join(entries.values()) + "]}", '{"type":"start"}'))
    assert all(outcome.error is None and outcome.action()["type"] == "finish" for _, outcome in in_order), in_order
    for order, want in {
        ("model", "tool-first", "tool-second"):
            f"step 1 asked for tool t with arguments {digest(first)}, but the journal records model coder with arguments {digest(second)}",
        ("tool-first", "tool-second", "model"):
            f"step 2 asked for model coder with arguments {digest(second)}, but the journal records tool t with arguments {digest(second)}",
        ("tool-second", "model", "tool-first"):
            f"step 1 asked for tool t with arguments {digest(first)}, but the journal records tool t with arguments {digest(second)}",
    }.items():
        state = '{"journal":[' + ",".join(entries[name] for name in order) + "]}"
        decided = languages.decide_all("echo", request_line("run/3", calls, state, '{"type":"start"}'))
        for name, outcome in decided:
            assert outcome.error is not None and outcome.error["code"] == "internal", (order, name, outcome)
            assert outcome.error["message"] == "the script is not deterministic: " + want, (order, name, outcome)


# --- child runs and MCP servers that ask for input (sections 6.8.8 and 6.8.9) -----------------------------------

CHILDREN_INPUT = (
    '{"children":[{"key":"lexer","input":{"part":"lexer","big":12345678901234567890}},'
    '{"key":"ast","controller":"reviewer","input":[1,"\\u00e9"],"budget":{"max_steps":20,"max_cost_usd":0.5},"grants":[]}]}'
)


@pytest.mark.parametrize("refuse_first", [False, True])
def test_spawn_and_join_journals_are_shared(languages: Languages, refuse_first: bool) -> None:
    """The children script spawns two children, joins the first, then the rest; every language decides
    every request identically and continues the others' journals, the refusal of a join included."""

    def respond(step: int, action: dict[str, Any]) -> str:
        if action["type"] == "spawn":
            return '{"type":"spawn","value":{"children":[{"key":"lexer","run":"run/0/lexer"},{"key":"ast","run":"run/0/ast"}]}}'
        if "runs" in action and refuse_first:
            return (
                '{"type":"join","error":{"code":"validation_failed","message":"run/0/lexer is not a child of this run",'
                '"data":{"stage":"input","path":"/runs/0","reason":"not_a_child"}}}'
            )
        if "runs" in action:
            return (
                '{"type":"join","value":{"children":[{"key":"lexer","run":"run/0/lexer","status":"completed","output":{"tokens":12},'
                '"diffs":[{"ref":"diff_4","workspace":"ws_1","base_revision":"rev_1","revision":"rev_2","bytes":120,'
                '"digest":"sha256:786176297c9eeed3eb1b3836e365ccbad88407049c07bb6e5484e1c80dcd9c9f",'
                '"files":[{"path":"lexer.py","change":"modified"}]}],"evidence":[{"name":"tests","passed":true,"summary":"3 passed",'
                '"data":{"n":3},"call":"call_1","effect":"run/0/lexer/3","tool":"exec.run","workspace":"ws_1","revision":"rev_2"}]}]}}'
            )
        return (
            '{"type":"join","value":{"children":[{"key":"ast","run":"run/0/ast","status":"failed","diffs":[],"evidence":[],'
            '"error":{"code":"blocked","message":"no plan","data":{"why":1.50}}}]}}'
        )

    decisions = journal_scenario(languages, "children", CHILDREN_INPUT, respond)
    assert len(decisions) == 4 and decisions[-1].action()["type"] == "finish", decisions
    assert "12345678901234567890" in decisions[0].line


@pytest.mark.parametrize(
    "input",
    [
        pytest.param('{"children":[]}', id="no children"),
        pytest.param('{"children":[{"key":"a","input":1},{"key":"a","input":2}]}', id="duplicate keys"),
    ],
)
def test_spawns_are_refused_or_proposed_alike(languages: Languages, input: str) -> None:
    """No children is bad_arguments in every language, with the same message; duplicate keys are proposed
    (the runtime refuses them)."""
    languages.decide_all("children", request_line("run/0", input, "{}", '{"type":"start"}'))


MCP_REQUESTS = (
    '{"\\ue000":{"kind":"elicitation","mode":"form","prompt":"File it now?","schema":{"type":"object"}},'
    '"\\ud83d\\ude00":{"kind":"elicitation","prompt":"Add a label?","schema":null},'
    '"draft":{"kind":"sampling","role":"writer","request":{"messages":[{"role":"user","content":"Describe it."}],"max_tokens":256}}}'
)


def mcp_input_required(name: str, continuation: str, requests: str) -> str:
    return (
        '{"type":"tool","name":"' + name + '","error":{"code":"tool_failed","message":"needs input","data":'
        '{"reason":"input_required","continuation":"' + continuation + '","input_requests":' + requests + "}}}"
    )


@pytest.mark.parametrize(
    "input,ends",
    [
        ('{"args":{"title":"Crash"}}', '"issue":42'),
        ('{"args":{"title":"Crash"},"rounds":1}', "kept asking for input after 1 rounds"),
        ('{"rounds":0}', "kept asking for input after 1 rounds"),
    ],
)
def test_mcp_call_journals_are_shared(languages: Languages, input: str, ends: str) -> None:
    """mcp_call answers the requests of each round in UTF-16 order of their keys, in every language alike."""

    def respond(step: int, action: dict[str, Any]) -> str:
        if action["type"] == "tool":
            if action["name"] == "mcp.tracker.create_issue" or step < 6:
                return mcp_input_required(action["name"], f"mc_{step}", MCP_REQUESTS)
            return (
                '{"type":"tool","name":"mcp.tracker","value":{"issue":42},"evidence":[{"name":"filed","passed":true,'
                '"call":"c","effect":"run/9","tool":"mcp.tracker"}]}'
            )
        if action["type"] == "input":
            return '{"type":"input","value":{"action":"accept","content":{"n":1.50}}}'
        return '{"type":"model","name":"writer","value":{"text":"drafted"}}'

    decisions = journal_scenario(languages, "mcp", input, respond)
    last = decisions[-1]
    assert last.reply is not None and ends in dumps(last.action()), last


def test_an_mcp_failure_whose_requests_cannot_be_read_is_returned_alike(languages: Languages) -> None:
    unreadable = '{"q":{"kind":"elicitation","prompt":"p","schema":"text"}}'
    decisions = journal_scenario(
        languages, "mcp", "{}", lambda step, action: mcp_input_required(action["name"], "mc_1", unreadable)
    )
    assert len(decisions) == 2 and "needs input" in dumps(decisions[-1].action())
