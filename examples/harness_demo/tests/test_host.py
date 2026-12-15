"""Host decisions: what waits for the host, and what an answer can and cannot do."""

from __future__ import annotations

import hashlib
import shutil

import pytest

from harness_demo import BUNDLE_DIR, CHECK_PATCH, FIRST_PATCH, SECOND_PATCH, HarnessError, Tool, Workspace, repair, start_repair

from .support import EXCHANGES, answer_all, kinds, spy_on_check_patch


def start_with_spy(**options):
    calls: list = []
    return start_repair(tools=[spy_on_check_patch(calls)], **options), calls


def test_the_policy_lets_model_calls_through_and_defers_check_patch():
    run, calls = start_with_spy()
    events = run.events()
    # The model call needed no decision of the host. The tool call stops and waits.
    assert kinds(events) == [
        "run.started",
        "step.decided",
        "model.started",
        "model.completed",
        "step.decided",
        "policy.decided",
        "approval.requested",
        "run.status",
    ]
    decided = events[5]
    assert decided["decision"] == "defer" and decided["rule"] == 0 and decided["request"] == "req_1"
    assert events[7] == {"type": "run.status", "run": "repair", "seq": 8, "status": "awaiting_approval", "previous": "running"}
    assert calls == []


def test_the_pending_request_says_exactly_what_would_run():
    run, _ = start_with_spy()
    request = run.pending
    assert request["id"] == "req_1" and request["tool"] == "check_patch" and request["kind"] == "approval"
    assert request["effect"] == "repair/1"
    assert request["args"] == {"patch": FIRST_PATCH}
    assert request["effects"] == ["fs.read", "exec"]
    assert request["paths"] == ["shout.py"]
    assert request["workspace"] == "ws_1" and request["workspace_revision"] == "rev_1"
    assert request["reason"] == "rule 0 defers check_patch"
    assert "expires_at" not in request

    # The approval is bound to the exact arguments and to the files as they are now.
    import json

    canonical = json.dumps({"patch": FIRST_PATCH}, ensure_ascii=False, separators=(",", ":"), sort_keys=True)
    assert request["args_hash"] == "sha256:" + hashlib.sha256(canonical.encode()).hexdigest()
    source = (BUNDLE_DIR / "shout.py").read_bytes()
    assert request["base_hashes"] == {"shout.py": "sha256:" + hashlib.sha256(source).hexdigest()}

    # It repeats the approval.requested event, whose seq it carries.
    event = run.events()[request["seq"] - 1]
    assert event["type"] == "approval.requested"
    assert {name: value for name, value in request.items() if name not in ("kind", "seq")} == {
        name: value for name, value in event.items() if name not in ("type", "run", "seq")
    }
    assert run.result["pending"] == [request]


# ----------------------------------------------------------------------------- deny


def test_a_host_that_denies_everything_gets_a_typed_failure_and_nothing_ran():
    run, calls = start_with_spy()
    answered = 0
    while run.pending:
        run.resolve(run.pending["id"], allow=False)
        answered += 1

    assert answered == 1
    assert calls == []  # the tool function never ran
    result = run.result
    assert result["status"] == "failed"
    assert "output" not in result and result["evidence"] == [] and result["pending"] == []
    assert result["error"] == {
        "code": "blocked",
        "message": "tool action failed",
        "data": {"cause": {"code": "denied", "message": "the host denied request req_1", "data": {"source": "host", "request": "req_1"}}},
    }
    types = kinds(run.events())
    assert "tool.started" not in types and "tool.completed" not in types and "evidence.recorded" not in types
    assert types[-5:] == ["approval.resolved", "run.status", "tool.failed", "step.decided", "run.failed"]
    resolved = run.events()[-5]
    assert resolved["decision"] == "deny" and resolved["id"] == "req_1"


def test_the_denied_run_is_the_recorded_exchange():
    run = answer_all(start_repair(run_id="repair-denied"), allow=False)
    assert run.transcript() == (EXCHANGES / "repair-denied.jsonl").read_text(encoding="utf-8")


def test_a_denial_carries_the_reason_and_the_identity_the_host_gave():
    run, _ = start_with_spy()
    outcome = run.resolve("req_1", allow=False, reason="not on a Friday", identity="reviewer-1")
    assert outcome["run"] == "repair" and outcome["request"] == "req_1" and outcome["status"] == "failed"
    assert outcome["seq"] == len(run.events())
    resolved = next(event for event in run.events() if event["type"] == "approval.resolved")
    assert resolved["reason"] == "not on a Friday" and resolved["identity"] == "reviewer-1"
    assert run.result["error"]["data"]["cause"]["data"] == {"source": "host", "request": "req_1", "reason": "not on a Friday"}


def test_a_denial_is_final_for_the_same_action_in_the_same_run():
    def stubborn(input, state, event):
        if event["type"] == "tool" and "error" in event and state.get("tries", 0) < 2:
            # Ask for exactly the same call again instead of giving up.
            return {"tries": state.get("tries", 0) + 1}, {"type": "tool", "name": "check_patch", "args": {"patch": FIRST_PATCH}}
        if event["type"] == "start":
            return {}, {"type": "tool", "name": "check_patch", "args": {"patch": FIRST_PATCH}}
        return state, {"type": "fail", "error": {"code": "blocked", "message": "gave up", "data": {"cause": event.get("error")}}}

    run, calls = start_with_spy(controller=stubborn)
    run.resolve("req_1", allow=False)
    # No second request appears: the earlier denial answers the repeated call.
    assert run.pending is None and run.status == "failed" and calls == []
    assert [event["id"] for event in run.events() if event["type"] == "approval.requested"] == ["req_1"]
    again = [event["error"] for event in run.events() if event["type"] == "tool.failed"]
    assert [error["code"] for error in again] == ["denied", "denied", "denied"]
    assert [error["data"]["source"] for error in again] == ["host", "previous", "previous"]


# ----------------------------------------------------------------------------- no answer


def test_a_host_that_never_answers_leaves_the_run_awaiting_approval():
    run, calls = start_with_spy()
    for _ in range(3):  # looking does not move anything
        assert run.status == "awaiting_approval"
        assert run.pending["id"] == "req_1" and run.pending["tool"] == "check_patch"
        result = run.result
        assert result["status"] == "awaiting_approval"
        assert [request["id"] for request in result["pending"]] == ["req_1"]
        assert "output" not in result and "error" not in result
        assert len(run.events()) == 8
    assert calls == []
    assert "tool.started" not in kinds(run.events())
    assert run.read_events(after=0)["done"] is False


def test_an_unanswered_request_expires_and_the_tool_never_runs():
    now = [1_700_000_000.0]
    policy = {"default": "deny", "rules": [{"tool": "check_patch", "decision": "defer", "deadline_ms": 60_000}]}
    run, calls = start_with_spy(config={"policy": policy}, clock=lambda: now[0])
    assert run.pending["expires_at"] == "2023-11-14T22:14:20.000Z"

    now[0] += 59.9
    assert run.status == "awaiting_approval"
    now[0] += 0.2
    assert run.status == "failed" and run.pending is None
    assert calls == []
    assert kinds(run.events())[8:] == ["approval.expired", "run.status", "tool.failed", "step.decided", "run.failed"]
    assert run.result["error"]["data"]["cause"]["code"] == "request_expired"

    with pytest.raises(HarnessError) as late:
        run.resolve("req_1", allow=True)
    assert late.value.code == "request_not_pending" and late.value.data == {"request": "req_1", "state": "expired"}
    assert calls == []


# ----------------------------------------------------------------------------- duplicate and stale answers


def test_a_duplicate_response_is_rejected_and_runs_nothing_twice():
    run, calls = start_with_spy()
    run.resolve("req_1", allow=True)
    assert len(calls) == 1 and run.pending["id"] == "req_2"
    events_before = len(run.events())

    with pytest.raises(HarnessError) as same:
        run.resolve("req_1", allow=True)
    assert same.value.code == "already_resolved"
    assert same.value.data == {"request": "req_1", "decision": "allow"}

    with pytest.raises(HarnessError) as other:
        run.resolve("req_1", allow=False)
    assert other.value.code == "request_not_pending"
    assert other.value.data == {"request": "req_1", "state": "resolved"}

    # Neither changed anything: the check ran once, and the second request still waits.
    assert len(calls) == 1 and run.pending["id"] == "req_2" and len(run.events()) == events_before
    assert run.status == "awaiting_approval"


def test_a_stale_response_is_rejected_after_the_run_has_ended():
    run, calls = start_with_spy()
    answer_all(run)
    assert run.status == "completed" and len(calls) == 2
    for request_id, allow, code in (("req_1", True, "already_resolved"), ("req_2", False, "request_not_pending")):
        with pytest.raises(HarnessError) as stale:
            run.resolve(request_id, allow=allow)
        assert stale.value.code == code
    assert run.status == "completed" and len(calls) == 2 and run.result["output"]["attempts"] == 2


@pytest.mark.parametrize("request_id", ["req_2", "req_99", "", "repair/1", None, 1])
def test_a_response_to_a_request_that_does_not_exist_is_rejected(request_id):
    run, calls = start_with_spy()
    with pytest.raises(HarnessError) as unknown:
        run.resolve(request_id, allow=True)
    assert unknown.value.code == "not_found"
    assert run.pending["id"] == "req_1" and calls == []


@pytest.mark.parametrize("allow", ["yes", 1, None, "allow"])
def test_a_response_that_is_not_a_decision_is_rejected_and_the_request_stays_pending(allow):
    run, calls = start_with_spy()
    with pytest.raises(HarnessError) as invalid:
        run.resolve("req_1", allow=allow)
    assert invalid.value.code == "validation_failed" and invalid.value.data["stage"] == "response"
    assert run.pending["id"] == "req_1" and run.status == "awaiting_approval" and calls == []


def test_an_approval_is_void_when_the_files_it_was_bound_to_changed(tmp_path):
    copy = tmp_path / "workspace"
    shutil.copytree(BUNDLE_DIR, copy, ignore=shutil.ignore_patterns("__pycache__"))
    run, calls = start_with_spy(workspace=Workspace(copy))
    assert run.pending["base_hashes"]["shout.py"].startswith("sha256:")

    (copy / "shout.py").write_text('def shout(text):\n    return text.upper() + "!!"\n', encoding="utf-8")
    with pytest.raises(HarnessError) as stale:
        run.resolve("req_1", allow=True)
    assert stale.value.code == "request_not_pending"
    assert stale.value.data == {"request": "req_1", "state": "invalidated"}

    assert calls == []  # the approval did not carry over to the changed file
    invalidated = next(event for event in run.events() if event["type"] == "approval.invalidated")
    assert invalidated["id"] == "req_1" and invalidated["workspace_revision"] == "rev_2"
    assert run.status == "failed"
    assert run.result["error"]["data"]["cause"]["code"] == "request_invalidated"


# ----------------------------------------------------------------------------- cancel


def test_cancel_stops_a_waiting_run_and_keeps_what_it_has():
    run, calls = start_with_spy()
    run.resolve("req_1", allow=True)
    snapshot = run.cancel("the host lost interest")
    assert snapshot == {"run": "repair", "status": "cancelled", "seq": len(run.events())}
    assert run.pending is None and run.status == "cancelled"
    assert kinds(run.events())[-2:] == ["approval.invalidated", "run.cancelled"]
    assert run.events()[-1]["reason"] == "the host lost interest"

    result = run.result
    assert result["status"] == "cancelled" and "error" not in result and "output" not in result
    assert [item["passed"] for item in result["evidence"]] == [False]  # the partial result

    with pytest.raises(HarnessError) as late:
        run.resolve("req_2", allow=True)
    assert late.value.code == "request_not_pending" and late.value.data["state"] == "invalidated"
    assert len(calls) == 1
    assert run.cancel() == snapshot  # cancelling again changes nothing


def test_cancel_after_the_end_changes_nothing():
    run = answer_all(start_repair())
    before = run.events()
    assert run.cancel()["status"] == "completed"
    assert run.events() == before


# ----------------------------------------------------------------------------- everything else is denied


def start_single_call(action, tools=None, **options):
    """A run whose controller proposes one action and fails with whatever comes back."""

    def decide(input, state, event):
        if event["type"] == "start":
            return {}, action
        if "error" in event:
            return state, {"type": "fail", "error": {"code": "blocked", "message": "refused", "data": {"cause": event["error"]}}}
        return state, {"type": "finish", "output": event.get("value")}

    options.setdefault("config", {})
    options["config"].setdefault("verify", {"require": []})
    return start_repair(controller=decide, tools=tools, **options)


def cause_of(run) -> dict:
    assert run.status == "failed" and run.pending is None
    return run.result["error"]["data"]["cause"]


def test_a_patch_of_any_other_file_is_denied_by_policy_without_asking():
    other = SECOND_PATCH.replace("shout.py", "setup.py")
    calls: list = []
    run = start_single_call({"type": "tool", "name": "check_patch", "args": {"patch": other}}, tools=[spy_on_check_patch(calls)])
    cause = cause_of(run)
    assert cause["code"] == "denied" and cause["data"] == {"source": "policy"}
    decided = next(event for event in run.events() if event["type"] == "policy.decided")
    assert decided["decision"] == "deny" and "rule" not in decided and "request" not in decided
    assert "approval.requested" not in kinds(run.events()) and calls == []


@pytest.mark.parametrize("path", ["../shout.py", "/etc/passwd", "x/../../shout.py", "C:/shout.py"])
def test_a_patch_that_names_a_path_outside_the_workspace_is_refused(path):
    hunk = SECOND_PATCH.split("\n", 2)[2]
    outside = f"--- a/{path}\n+++ b/{path}\n{hunk}"
    calls: list = []
    run = start_single_call({"type": "tool", "name": "check_patch", "args": {"patch": outside}}, tools=[spy_on_check_patch(calls)])
    cause = cause_of(run)
    assert cause["code"] == "validation_failed" and cause["data"] == {"stage": "input"}
    assert "leaves the workspace" in cause["message"]
    assert kinds(run.events()).count("policy.decided") == 0  # refused before policy was even asked
    assert "approval.requested" not in kinds(run.events()) and calls == []


@pytest.mark.parametrize("path", ["./shout.py", "sub/shout.py", "shout.py.bak", "SHOUT.PY"])
def test_only_the_exact_path_of_the_rule_is_deferred(path):
    hunk = SECOND_PATCH.split("\n", 2)[2]
    calls: list = []
    action = {"type": "tool", "name": "check_patch", "args": {"patch": f"--- a/{path}\n+++ b/{path}\n{hunk}"}}
    run = start_single_call(action, tools=[spy_on_check_patch(calls)])
    assert cause_of(run) == {"code": "denied", "message": "policy denied check_patch", "data": {"source": "policy"}}
    assert "approval.requested" not in kinds(run.events()) and calls == []


def test_a_tool_the_run_does_not_have_is_not_found():
    run = start_single_call({"type": "tool", "name": "run_shell", "args": {"command": "id"}})
    assert cause_of(run) == {"code": "not_found", "message": "the run has no tool named run_shell", "data": {"tool": "run_shell"}}


def make_tool(name, effects, calls):
    spec = {
        "name": name,
        "description": "A tool that must never run in these tests.",
        "input_schema": {"type": "object", "properties": {"text": {"type": "string"}}, "required": ["text"], "additionalProperties": False},
        "effects": effects,
        "idempotent": False,
    }

    def function(args, call):
        calls.append(args)
        return {"value": None}

    return Tool(spec=spec, function=function)


def test_a_registered_tool_without_a_rule_is_denied_by_the_default():
    calls: list = []
    run = start_single_call(
        {"type": "tool", "name": "list_files", "args": {"text": "x"}}, tools=[CHECK_PATCH, make_tool("list_files", ["fs.read"], calls)]
    )
    cause = cause_of(run)
    assert cause["code"] == "denied" and cause["data"] == {"source": "policy"} and calls == []


def test_a_tool_whose_effects_the_grants_do_not_cover_is_denied_whatever_the_policy_says():
    calls: list = []
    run = start_single_call(
        {"type": "tool", "name": "write_file", "args": {"text": "x"}},
        tools=[make_tool("write_file", ["fs.write"], calls)],
        config={"policy": {"default": "allow"}},
    )
    cause = cause_of(run)
    assert cause["code"] == "denied" and cause["data"] == {"source": "grants", "effects": ["fs.write"]}
    assert "policy.decided" not in kinds(run.events()) and calls == []


@pytest.mark.parametrize(
    "args, path",
    [({}, "/patch"), ({"patch": 7}, "/patch"), ({"patch": SECOND_PATCH, "also": "this"}, "/also"), ({"patch": "x" * 20001}, "/patch")],
)
def test_arguments_are_validated_before_anyone_is_asked(args, path):
    calls: list = []
    run = start_single_call({"type": "tool", "name": "check_patch", "args": args}, tools=[spy_on_check_patch(calls)])
    cause = cause_of(run)
    assert cause["code"] == "validation_failed"
    assert cause["data"]["stage"] == "input" and cause["data"]["path"] == path
    assert "approval.requested" not in kinds(run.events()) and calls == []


def test_a_model_role_the_run_does_not_have_fails_the_call_not_the_runtime():
    run = start_single_call({"type": "model", "name": "planner", "args": {"task": "x"}})
    assert cause_of(run) == {"code": "not_found", "message": "the run has no model role named planner", "data": {"role": "planner"}}


def test_the_reference_controller_is_what_runs_by_default():
    custom = answer_all(start_repair(controller=repair))
    assert custom.transcript() == answer_all(start_repair()).transcript()
