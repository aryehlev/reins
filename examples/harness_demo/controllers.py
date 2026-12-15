"""The two reference controllers of the protocol (section 6.7), as decision functions.

A controller is one pure function:

    decide(input, state, event) -> (next_state, action)

It has no effects. Everything it needs to continue is in `state`, so a different process,
written in a different language, can answer the next request. The workers under
`workers/` implement exactly these two functions in Python, TypeScript, Perl and jq, and
the recorded exchanges under `protocol/fixtures/exchanges` pin the decisions.

Members that are absent read as `null`, so the functions are total over every well-formed
request. An event they have no rule for raises `CannotDecide`, which the runtime turns
into the error reply the specification asks for ("an error object, not silence").
"""

from __future__ import annotations

import json
from typing import Any, Callable

Decision = tuple[dict, dict]
DecisionFunction = Callable[[Any, dict, dict], Decision]

CANNOT_DECIDE = "the controller has no rule for this event"


class CannotDecide(Exception):
    """Raised by a decision function that has no rule for the event it was given."""


def _get(value: Any, name: str) -> Any:
    return value.get(name) if isinstance(value, dict) else None


def _is_number(value: Any) -> bool:
    return isinstance(value, (int, float)) and not isinstance(value, bool)


def _number_text(value: Any) -> str:
    if _is_number(value) and float(value).is_integer():
        return str(int(value))
    return json.dumps(value, ensure_ascii=False)


def _blocked(state: dict, event: dict) -> Decision:
    message = f"{event.get('type')} action failed"
    return state, {"type": "fail", "error": {"code": "blocked", "message": message, "data": {"cause": event["error"]}}}


def repair(input: Any, state: dict, event: dict) -> Decision:
    """Propose a patch, check it, and feed a failure back until the check passes.

    `input` is `{"task": string, "max_attempts": integer}`.
    """
    if "error" in event:
        return _blocked(state, event)
    kind = event.get("type")
    task = _get(input, "task")
    if kind == "start":
        return {"attempt": 1}, {"type": "model", "name": "coder", "args": {"task": task}}
    if kind == "model":
        patch = _get(event.get("value"), "patch")
        return {**state, "patch": patch}, {"type": "tool", "name": "check_patch", "args": {"patch": patch}}
    if kind == "tool":
        report = event.get("value")
        attempt = state.get("attempt")
        if _get(report, "passed") is True:
            return state, {"type": "finish", "output": {"patch": state.get("patch"), "attempts": attempt}}
        failure = _get(report, "failure")
        limit = _get(input, "max_attempts")
        if _is_number(attempt) and _is_number(limit) and attempt < limit:
            args = {"task": task, "feedback": failure}
            return {"attempt": attempt + 1}, {"type": "model", "name": "coder", "args": args}
        message = f"check_patch still fails after {_number_text(attempt)} attempts"
        return state, {"type": "fail", "error": {"code": "blocked", "message": message, "data": {"failure": failure}}}
    raise CannotDecide(CANNOT_DECIDE)


def one_pass(input: Any, state: dict, event: dict) -> Decision:
    """Ask the model once and return what it says. `input` is `{"task": string}`."""
    if "error" in event:
        return _blocked(state, event)
    kind = event.get("type")
    if kind == "start":
        return {"attempt": 1}, {"type": "model", "name": "coder", "args": {"task": _get(input, "task")}}
    if kind == "model":
        return state, {"type": "finish", "output": event.get("value")}
    raise CannotDecide(CANNOT_DECIDE)


REFERENCE_CONTROLLERS: dict[str, DecisionFunction] = {"repair": repair, "one-pass": one_pass}
