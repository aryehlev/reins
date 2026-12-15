"""Helpers shared by the tests."""

from __future__ import annotations

import json
import sys
from pathlib import Path

import pytest

from harness_demo import CHECK_PATCH, Tool, worker_command, worker_unavailable

PACKAGE = Path(__file__).resolve().parents[1]
REPOSITORY = PACKAGE.parents[1]
PROTOCOL = REPOSITORY / "protocol"
EXCHANGES = PROTOCOL / "fixtures" / "exchanges"
MISBEHAVING_WORKER = Path(__file__).resolve().parent / "workers" / "misbehave.py"

# The example of the project plan, section 7, character for character.
SNIPPET = '''\
from harness_demo import start_repair

run = start_repair()
while run.pending:
    request = run.pending
    run.resolve(request["id"], allow=request["tool"] == "check_patch")

result = run.result
events = run.events()
assert result["status"] == "completed"
'''

# The first exchange the plan prints (section "Wire contract").
PLAN_REQUEST = (
    '{"v":1,"id":"one-pass/0","run":"one-pass","input":{"task":"Return an empty string if the input is empty."},'
    '"state":{},"event":{"type":"start"}}'
)
PLAN_REPLY = (
    '{"v":1,"id":"one-pass/0","state":{"attempt":1},"action":{"type":"model","name":"coder",'
    '"args":{"task":"Return an empty string if the input is empty."}}}'
)

FAILURE = "test_empty_input: expected '' but got '!'"


def answer_all(run, allow=True):
    """Answer every pending request the same way and return the run."""
    while run.pending:
        run.resolve(run.pending["id"], allow=allow)
    return run


def spy_on_check_patch(calls: list) -> Tool:
    """`check_patch` with a record of every time its function really ran."""

    def function(args, call):
        calls.append({"args": args, "call": call})
        return CHECK_PATCH.function(args, call)

    return Tool(spec=CHECK_PATCH.spec, function=function, paths=CHECK_PATCH.paths)


def kinds(events) -> list[str]:
    return [event["type"] for event in events]


def read_exchange(name: str) -> list[dict]:
    """The messages of a recorded exchange file, in order."""
    text = (EXCHANGES / f"{name}.jsonl").read_text(encoding="utf-8")
    return [json.loads(line) for line in text.split("\n") if line]


def require_worker(language: str) -> list[str]:
    """Skip the test when the interpreter of a bundled worker is missing; say which."""
    reason = worker_unavailable(language)
    if reason is not None:
        pytest.skip(f"the {language} worker cannot run on this machine: {reason}")
    return worker_command(language, "{controller}")


def misbehaving(mode: str) -> list[str]:
    """The command line of the test worker that breaks the contract in one named way."""
    return [sys.executable, str(MISBEHAVING_WORKER), mode]
