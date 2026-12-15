"""Decision functions: custom ones linked into the host, and the two reference controllers."""

from __future__ import annotations

import pytest

from harness_demo import CannotDecide, FIRST_PATCH, SECOND_PATCH, TASK, one_pass, repair, start_one_pass, start_repair

from .support import FAILURE, answer_all, kinds

# ----------------------------------------------------------------------------- custom functions


def test_a_custom_decision_function_drives_the_run():
    seen: list = []

    def three_tries(input, state, event):
        """Like `repair`, but it keeps its own count and reports differently."""
        seen.append((input, dict(state), dict(event)))
        if "error" in event:
            return state, {"type": "fail", "error": {"code": "x_gave_up", "message": "an action failed", "data": {"cause": event["error"]}}}
        if event["type"] == "start":
            return {"n": 1}, {"type": "model", "name": "coder", "args": {"task": input["task"]}}
        if event["type"] == "model":
            patch = event["value"]["patch"]
            return {**state, "patch": patch}, {"type": "tool", "name": "check_patch", "args": {"patch": patch}}
        if event["value"]["passed"]:
            return state, {"type": "finish", "output": {"fixed_after": state["n"], "patch": state["patch"]}}
        if state["n"] == 3:
            return state, {"type": "fail", "error": {"code": "x_gave_up", "message": "three tries were not enough"}}
        return {"n": state["n"] + 1}, {"type": "model", "name": "coder", "args": {"task": input["task"], "why": event["value"]["failure"]}}

    run = answer_all(start_repair(controller=three_tries))
    assert run.result["status"] == "completed"
    assert run.result["output"] == {"fixed_after": 2, "patch": SECOND_PATCH}

    # The function received exactly (input, state, event) of each decide request ...
    assert seen == [(e["request"]["input"], e["request"]["state"], e["request"]["event"]) for e in run.exchanges()]
    assert seen[0] == ({"task": TASK, "max_attempts": 2}, {}, {"type": "start"})
    # ... and what it returned went over the same wire format as any worker's reply.
    assert run.exchanges()[2]["reply"] == {
        "v": 1,
        "id": "repair/2",
        "state": {"n": 2},
        "action": {"type": "model", "name": "coder", "args": {"task": TASK, "why": FAILURE}},
    }
    assert run.config["controller"] == {"kind": "host", "name": "custom"}


def test_a_custom_function_can_fail_the_run_with_its_own_error_code():
    def refuse(input, state, event):
        return state, {"type": "fail", "error": {"code": "x_not_today", "message": "no", "retryable": True, "data": {"n": 1}}}

    run = start_repair(controller=refuse)
    assert run.status == "failed"
    assert run.result["error"] == {"code": "x_not_today", "message": "no", "retryable": True, "data": {"n": 1}}


def test_state_is_what_the_function_returned_and_nothing_else():
    def remember(input, state, event):
        if event["type"] == "start":
            return {"notes": ["a"], "nested": {"k": [1, 2.5, None, True]}}, {"type": "model", "name": "coder", "args": {}}
        return state, {"type": "finish", "output": state}

    run = start_one_pass(controller=remember)
    assert run.exchanges()[1]["request"]["state"] == {"notes": ["a"], "nested": {"k": [1, 2.5, None, True]}}
    assert run.result["output"] == {"notes": ["a"], "nested": {"k": [1, 2.5, None, True]}}


def test_finish_is_rejected_without_the_required_evidence():
    def eager(input, state, event):
        return state, {"type": "finish", "output": "done, trust me"}

    run = start_repair(controller=eager)
    assert run.status == "failed" and "output" not in run.result
    assert run.result["error"]["code"] == "verification_failed"
    assert run.result["error"]["data"] == {"missing": ["check_patch"], "revision": "rev_1"}
    assert kinds(run.events())[-2:] == ["step.decided", "run.failed"]


def test_finish_is_rejected_when_the_last_check_of_this_revision_failed():
    def finish_anyway(input, state, event):
        if event["type"] == "start":
            return {}, {"type": "tool", "name": "check_patch", "args": {"patch": FIRST_PATCH}}
        return state, {"type": "finish", "output": "the check ran, so we are done"}

    run = answer_all(start_repair(controller=finish_anyway))
    assert [item["passed"] for item in run.result["evidence"]] == [False]
    assert run.result["status"] == "failed" and run.result["error"]["code"] == "verification_failed"


# ----------------------------------------------------------------------------- what the runtime rejects


def rejected(run) -> dict:
    """The cause of a run that failed because its controller's decision was not accepted."""
    assert run.status == "failed"
    error = run.result["error"]
    assert error["code"] == "controller_failed"
    # Nothing was accepted and nothing was dispatched: the revision did not advance.
    assert run.result["usage"]["steps"] == 0 and run.exchanges() == []
    assert kinds(run.events()) == ["run.started", "run.failed"]
    return error["data"]["cause"]


@pytest.mark.parametrize(
    "action, capability",
    [
        ({"type": "input", "prompt": "Which file?"}, "input"),
        ({"type": "checkpoint"}, "checkpoint"),
        ({"type": "spawn", "children": []}, "children"),
        ({"type": "join", "children": []}, "children"),
    ],
)
def test_an_action_that_needs_an_unnegotiated_capability_is_rejected(action, capability):
    cause = rejected(start_repair(controller=lambda input, state, event: ({}, action)))
    assert cause["code"] == "unsupported_action"
    assert cause["data"] == {"type": action["type"], "capability": capability}


@pytest.mark.parametrize("kind", ["shell", "exec", "MODEL", "", 7, None, ["model"]])
def test_an_action_type_the_protocol_does_not_have_is_rejected(kind):
    cause = rejected(start_repair(controller=lambda input, state, event: ({}, {"type": kind, "command": "rm -rf /"})))
    assert cause["code"] == "unsupported_action" and cause["data"] == {"type": kind}


@pytest.mark.parametrize(
    "state, action, path",
    [
        ({}, {"type": "tool", "name": "check_patch"}, "/action/args"),
        ({}, {"type": "tool", "name": "check_patch", "args": "patch"}, "/action/args"),
        ({}, {"type": "tool", "name": "check patch", "args": {}}, "/action/name"),
        ({}, {"type": "model", "args": {}}, "/action/name"),
        ({}, {"type": "model", "name": "coder", "args": {}, "temperature": 2}, "/action/temperature"),
        ({}, {"type": "finish", "result": 1}, "/action/result"),
        ({}, {"type": "fail"}, "/action/error"),
        ({}, {"type": "fail", "error": {"code": "NotACode", "message": "x"}}, "/action/error/code"),
        ({}, {"type": "fail", "error": {"code": "blocked"}}, "/action/error/message"),
        ({}, {"name": "coder", "args": {}}, "/action/type"),
        ({}, "finish", "/action"),
        ([], {"type": "finish"}, "/state"),
        (None, {"type": "finish"}, "/state"),
    ],
)
def test_a_decision_of_the_wrong_shape_is_rejected(state, action, path):
    cause = rejected(start_repair(controller=lambda input, s, event: (state, action)))
    assert cause["code"] == "invalid_message" and cause["data"] == {"path": path}


@pytest.mark.parametrize(
    "returned",
    [None, "finish", {"type": "finish"}, ({},), ({}, {"type": "finish"}, "extra"), ({"when": object()}, {"type": "finish"}), ({}, {"type": "finish", "output": float("nan")})],
)
def test_a_function_that_returns_something_else_fails_the_run_cleanly(returned):
    cause = rejected(start_repair(controller=lambda input, state, event: returned))
    assert cause["code"] == "internal"


def test_a_function_that_raises_fails_the_run_cleanly():
    def broken(input, state, event):
        raise KeyError("patch")

    cause = rejected(start_repair(controller=broken))
    assert cause["code"] == "internal" and "KeyError" in cause["message"]


def test_a_function_without_a_rule_for_an_event_answers_with_an_error_not_silence():
    def only_start(input, state, event):
        if event["type"] == "start":
            return {}, {"type": "model", "name": "coder", "args": {}}
        raise CannotDecide("no rule for a model event")

    run = start_repair(controller=only_start)
    assert run.status == "failed" and run.result["usage"]["steps"] == 1
    assert run.result["error"]["code"] == "controller_failed"
    assert run.result["error"]["data"]["cause"] == {"code": "internal", "message": "no rule for a model event"}


# ----------------------------------------------------------------------------- reference controllers (section 6.7)

MODEL_FAILED = {"code": "model_failed", "message": "overloaded", "retryable": True}
DENIED = {"code": "denied", "message": "the host denied request req_1", "data": {"source": "host", "request": "req_1"}}


def test_repair_follows_the_table_of_the_specification():
    task = {"task": "T", "max_attempts": 2}
    assert repair(task, {}, {"type": "start"}) == ({"attempt": 1}, {"type": "model", "name": "coder", "args": {"task": "T"}})
    assert repair(task, {"attempt": 1}, {"type": "model", "name": "coder", "value": {"patch": "P"}}) == (
        {"attempt": 1, "patch": "P"},
        {"type": "tool", "name": "check_patch", "args": {"patch": "P"}},
    )
    assert repair(task, {"attempt": 1, "patch": "P"}, {"type": "tool", "name": "check_patch", "value": {"passed": True}}) == (
        {"attempt": 1, "patch": "P"},
        {"type": "finish", "output": {"patch": "P", "attempts": 1}},
    )
    failed = {"type": "tool", "name": "check_patch", "value": {"passed": False, "failure": "F"}}
    assert repair(task, {"attempt": 1, "patch": "P"}, failed) == (
        {"attempt": 2},
        {"type": "model", "name": "coder", "args": {"task": "T", "feedback": "F"}},
    )
    assert repair(task, {"attempt": 2, "patch": "P"}, failed) == (
        {"attempt": 2, "patch": "P"},
        {"type": "fail", "error": {"code": "blocked", "message": "check_patch still fails after 2 attempts", "data": {"failure": "F"}}},
    )


@pytest.mark.parametrize("controller", [repair, one_pass])
@pytest.mark.parametrize(
    "event, message",
    [
        ({"type": "model", "name": "coder", "error": MODEL_FAILED}, "model action failed"),
        ({"type": "tool", "name": "check_patch", "error": DENIED}, "tool action failed"),
    ],
)
def test_any_event_with_an_error_fails_with_blocked_and_keeps_the_state(controller, event, message):
    state = {"attempt": 1, "patch": "P"}
    assert controller({"task": "T", "max_attempts": 2}, state, event) == (
        state,
        {"type": "fail", "error": {"code": "blocked", "message": message, "data": {"cause": event["error"]}}},
    )


def test_one_pass_follows_the_table_of_the_specification():
    assert one_pass({"task": "T"}, {}, {"type": "start"}) == ({"attempt": 1}, {"type": "model", "name": "coder", "args": {"task": "T"}})
    for value in ({"patch": "P"}, "text", None, [1, 2]):
        assert one_pass({"task": "T"}, {"attempt": 1}, {"type": "model", "name": "coder", "value": value}) == (
            {"attempt": 1},
            {"type": "finish", "output": value},
        )


@pytest.mark.parametrize("controller", [repair, one_pass])
def test_reference_controllers_do_not_change_their_arguments_and_are_deterministic(controller):
    task, state = {"task": "T", "max_attempts": 2}, {"attempt": 1}
    event = {"type": "model", "name": "coder", "value": {"patch": "P"}}
    first = controller(task, state, event)
    assert controller(task, state, event) == first
    assert (task, state, event) == ({"task": "T", "max_attempts": 2}, {"attempt": 1}, {"type": "model", "name": "coder", "value": {"patch": "P"}})


@pytest.mark.parametrize("controller, event", [(repair, {"type": "signal", "name": "pause"}), (one_pass, {"type": "tool", "name": "x", "value": 1})])
def test_reference_controllers_refuse_events_they_have_no_rule_for(controller, event):
    with pytest.raises(CannotDecide):
        controller({"task": "T"}, {}, event)


def test_a_model_failure_ends_the_example_with_a_typed_failure():
    run = start_repair(model_responses=[{"error": MODEL_FAILED}])
    assert run.status == "failed"
    assert run.result["error"] == {"code": "blocked", "message": "model action failed", "data": {"cause": MODEL_FAILED}}
    assert kinds(run.events())[2:4] == ["model.started", "model.failed"]


def test_a_script_that_runs_out_is_a_model_failure_not_a_hang():
    run = answer_all(start_repair(model_responses=[{"value": {"patch": FIRST_PATCH}}]))
    assert run.status == "failed"
    cause = run.result["error"]["data"]["cause"]
    assert cause["code"] == "model_failed" and cause["message"] == "the scripted provider has no response left"
