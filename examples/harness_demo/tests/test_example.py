"""The working example of the project plan and the week-1 exit test.

"A host starts a task and receives a structured result with no interactive I/O."
"""

from __future__ import annotations

import hashlib
import json
import subprocess
import sys
import textwrap

import pytest

import harness_demo
from harness_demo import BUNDLE_DIR, FIRST_PATCH, SECOND_PATCH, TASK, start_one_pass, start_repair

from .support import FAILURE, PACKAGE, PLAN_REPLY, PLAN_REQUEST, SNIPPET, answer_all, kinds


def test_the_snippet_of_the_plan_runs_verbatim():
    # This is the example of the plan, section 7, unchanged.
    from harness_demo import start_repair

    run = start_repair()
    while run.pending:
        request = run.pending
        run.resolve(request["id"], allow=request["tool"] == "check_patch")

    result = run.result
    events = run.events()
    assert result["status"] == "completed"

    assert result["output"] == {"patch": SECOND_PATCH, "attempts": 2}
    assert events[0]["type"] == "run.started" and events[-1]["type"] == "run.completed"


def test_the_snippet_is_what_the_documentation_shows():
    namespace: dict = {}
    exec(compile(SNIPPET, "<the plan's example>", "exec"), namespace)
    assert namespace["result"]["status"] == "completed"
    assert namespace["events"]
    assert SNIPPET in (PACKAGE / "README.md").read_text(encoding="utf-8")
    # The package docstring shows the snippet as an indented block.
    assert textwrap.indent(SNIPPET.strip(), "    ") in harness_demo.__doc__


def test_the_result_is_structured():
    result = answer_all(start_repair()).result
    assert set(result) == {"run", "status", "output", "diffs", "evidence", "usage", "pending"}
    assert result["run"] == "repair"
    assert result["status"] == "completed"
    assert result["output"] == {"patch": SECOND_PATCH, "attempts": 2}
    assert result["diffs"] == [] and result["pending"] == []
    assert "error" not in result
    usage = result["usage"]
    assert usage["steps"] == 5 and usage["input_tokens"] == 0 and usage["output_tokens"] == 0 and usage["cost_usd"] == 0
    assert isinstance(usage["elapsed_ms"], int) and usage["elapsed_ms"] >= 0
    # Evidence is bound by the engine to the call, the effect, the tool and the revision.
    assert result["evidence"] == [
        {
            "name": "check_patch",
            "passed": False,
            "summary": "1 of 2 tests failed",
            "call": "call_2",
            "effect": "repair/1",
            "tool": "check_patch",
            "workspace": "ws_1",
            "revision": "rev_1",
        },
        {
            "name": "check_patch",
            "passed": True,
            "summary": "2 of 2 tests passed",
            "call": "call_4",
            "effect": "repair/3",
            "tool": "check_patch",
            "workspace": "ws_1",
            "revision": "rev_1",
        },
    ]


def test_the_first_patch_fails_a_real_test_and_the_failure_is_fed_back():
    run = answer_all(start_repair())
    exchanges = run.exchanges()
    assert len(exchanges) == 5

    # Step 1: the model's first patch is checked, and the real unit test fails.
    assert exchanges[1]["reply"]["action"] == {"type": "tool", "name": "check_patch", "args": {"patch": FIRST_PATCH}}
    failed = exchanges[2]["request"]["event"]
    assert failed["type"] == "tool" and failed["name"] == "check_patch"
    assert failed["value"] == {"passed": False, "failure": FAILURE}

    # Step 2: the controller hands the failure to the model, and nothing else.
    retry = exchanges[2]["reply"]
    assert retry["state"] == {"attempt": 2}
    assert retry["action"] == {"type": "model", "name": "coder", "args": {"task": TASK, "feedback": FAILURE}}

    # Steps 3 and 4: the second patch passes, and only then does the run finish.
    assert exchanges[3]["reply"]["action"]["args"] == {"patch": SECOND_PATCH}
    assert exchanges[4]["request"]["event"]["value"] == {"passed": True}
    assert exchanges[4]["reply"]["action"] == {"type": "finish", "output": {"patch": SECOND_PATCH, "attempts": 2}}


def test_the_failure_text_comes_from_the_bundled_test_not_from_the_script():
    # The scripted model only ever supplies patches. With a different wrong patch the
    # same bundled test reports a different value.
    wrong = FIRST_PATCH.replace("    if text is None:\n", "    if not text:\n").replace('return ""', 'return "?"')
    run = answer_all(start_repair(model_responses=[{"value": {"patch": wrong}}], max_attempts=1))
    assert run.result["status"] == "failed"
    assert run.result["error"]["data"] == {"failure": "test_empty_input: expected '' but got '?'"}


def test_a_first_patch_that_passes_needs_no_second_attempt():
    run = answer_all(start_repair(model_responses=[{"value": {"patch": SECOND_PATCH}}]))
    assert run.result["status"] == "completed"
    assert run.result["output"] == {"patch": SECOND_PATCH, "attempts": 1}
    assert run.result["usage"]["steps"] == 3


def test_the_bundled_module_really_has_the_bug_and_stays_as_it_is():
    source = (BUNDLE_DIR / "shout.py").read_bytes()
    assert source == b'def shout(text):\n    return text.upper() + "!"\n'
    answer_all(start_repair())
    assert (BUNDLE_DIR / "shout.py").read_bytes() == source
    listing = sorted(path.name for path in BUNDLE_DIR.iterdir() if path.name != "__pycache__")
    assert listing == ["shout.py", "test_shout.py"]
    assert hashlib.sha256(source).hexdigest() == "dd1d388a1f9489bcf08c3a12a89f560686ed60559846568a5932a00c72bc945e"


def test_nothing_is_read_from_a_terminal_and_nothing_is_printed(monkeypatch, capfd):
    class NoTerminal:
        def __getattr__(self, name):
            raise AssertionError(f"the example touched standard input ({name})")

    def no_input(*args):
        raise AssertionError("the example asked a question")

    monkeypatch.setattr(sys, "stdin", NoTerminal())
    monkeypatch.setattr("builtins.input", no_input)
    run = answer_all(start_repair())
    assert run.result["status"] == "completed"
    assert start_one_pass().result["status"] == "completed"
    captured = capfd.readouterr()
    assert captured.out == "" and captured.err == ""


def test_the_example_runs_in_a_process_without_a_terminal():
    done = subprocess.run(
        [sys.executable, "-c", SNIPPET + "print(result['status'], len(events))\n"],
        cwd=PACKAGE.parent,
        stdin=subprocess.DEVNULL,
        capture_output=True,
        timeout=120,
    )
    assert done.returncode == 0, done.stderr.decode()
    assert done.stdout.decode().split() == ["completed", "27"]
    assert done.stderr == b""


def test_host_functions_return_copies():
    run = answer_all(start_repair())
    events = run.events()
    events[0]["type"] = "tampered"
    events.clear()
    result = run.result
    result["evidence"].clear()
    result["output"]["attempts"] = 99
    run.config["budget"]["max_steps"] = 10**6
    assert run.events()[0]["type"] == "run.started"
    assert len(run.result["evidence"]) == 2 and run.result["output"]["attempts"] == 2
    assert run.config["budget"] == {"max_steps": 24}


def test_one_pass_starts_with_the_exchange_the_plan_prints():
    run = start_one_pass()
    assert run.id == "one-pass"
    first_request, first_reply = run.transcript().split("\n")[:2]
    assert first_request == PLAN_REQUEST
    assert first_reply == PLAN_REPLY
    assert run.exchanges()[0] == {"request": json.loads(PLAN_REQUEST), "reply": json.loads(PLAN_REPLY)}
    assert run.exchanges()[0]["request"]["id"] == "one-pass/0"


def test_one_pass_returns_what_the_model_said_and_never_waits():
    run = start_one_pass()
    assert run.pending is None
    assert run.status == "completed"
    assert run.result["output"] == {"patch": SECOND_PATCH}
    assert run.result["evidence"] == [] and run.result["usage"]["steps"] == 2
    assert kinds(run.events()) == [
        "run.started",
        "step.decided",
        "model.started",
        "model.completed",
        "step.decided",
        "run.completed",
    ]


def test_one_pass_with_the_long_request_form_decides_the_same():
    short, long = start_one_pass(), start_one_pass(decide_op=True)
    assert all("op" not in exchange["request"] for exchange in short.exchanges())
    assert all(exchange["request"]["op"] == "decide" for exchange in long.exchanges())
    assert [e["reply"] for e in short.exchanges()] == [e["reply"] for e in long.exchanges()]


@pytest.mark.parametrize("starter", [start_repair, start_one_pass])
def test_runs_are_repeatable(starter):
    first, second = answer_all(starter()), answer_all(starter())
    assert first.transcript() == second.transcript()

    def stable(events):  # everything but the measured active time
        for event in events:
            if "elapsed_ms" in event.get("usage", {}):
                event["usage"]["elapsed_ms"] = 0
        return events

    assert stable(first.events()) == stable(second.events())
