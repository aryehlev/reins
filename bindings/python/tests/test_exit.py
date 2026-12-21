"""The exit test of weeks 6-8 (plan, section 6): a coding loop, a reviewer and a migration harness through the same
public API (``reins.Agent``) on the same runtime, then the coding loop again with its provider replaced and with a
tool replaced, the loop's configuration otherwise unchanged and the same outcomes asserted.

One runtime process serves every run of the test, through one connection:

* ``coding.repair`` fixes a failing unit test in a disposable repository, with the built-in replay provider
  (settings ``models.replay``, a recording in file order) and the built-in ``check`` tool running the check
  profile ``unit`` of the runtime's settings;
* ``coding.review`` reviews that run's diff with another replay provider and the read-only tools;
* the migration harness is a script controller (``port_slug``) served by this host: a reduced
  ``examples/port`` that ports a POSIX shell script to Python, with a host-served editor model and the Python
  parity worker (``workers/parity_worker.py``) that the runtime starts from the run's ``config.workers``;
* the provider is replaced by a scripted provider served by this host (part E: a provider served from Python
  replaces the built-in one for ``coding.repair`` without changing the loop);
* the tool is replaced by a host-served ``unit`` tool instead of the built-in ``check``: the loop's check
  ``unit`` resolves to the tool named ``unit`` when the run has one, so the loop's options stay the same.

No network, no credentials: every model is a recording or a script of this file.
"""

from __future__ import annotations

import difflib
import json
import subprocess
import sys
from pathlib import Path
from typing import Any

import reins
from reins import coding, tools

from conftest import TESTS, Tracer, run

SRC = str(TESTS.parent / "src")
PARITY_WORKER = TESTS / "workers" / "parity_worker.py"
UNIT_ARGV = [sys.executable, "-B", "-m", "unittest", "-q"]

BROKEN_CALC = "def add(a, b):\n    return a - b\n"
TEST_CALC = """import unittest

from calc import add


class AddTest(unittest.TestCase):
    def test_add(self):
        self.assertEqual(add(2, 3), 5)
"""
FIX_CALC = """--- a/calc.py
+++ b/calc.py
@@ -1,2 +1,2 @@
 def add(a, b):
-    return a - b
+    return a + b
"""
FINDING = {
    "path": "calc.py",
    "line": 2,
    "severity": "major",
    "title": "add() subtracted its arguments",
    "detail": "The body returned a - b; the change makes it return a + b, which test_calc.py expects.",
}

# The legacy program of the migration: the slug of its input (POSIX sh and tr).
LEGACY_SLUG = """#!/bin/sh
# Prints the slug of standard input: letters and digits lower-cased, every other run of characters one dash,
# no dash at either end.
s=$(tr 'A-Z' 'a-z' | tr -cs 'a-z0-9' '-')
s=${s#-}
s=${s%-}
printf '%s\\n' "$s"
"""
SLUG_SKELETON = '''"""The port of legacy/slug.sh. It starts as the identity; the editor rewrites slug()."""

import sys


def slug(text):
    return text


if __name__ == "__main__":
    # Bytes, because text would end its lines with CR LF on Windows, which the legacy program does not.
    sys.stdout.buffer.write((slug(sys.stdin.read()) + "\\n").encode())
'''
# The editor's first attempt keeps punctuation; its second, given the smallest mismatch, is right.
SLUG_FIRST = SLUG_SKELETON.replace("    return text\n", '    return "-".join(text.lower().split())\n')
SLUG_SECOND = SLUG_SKELETON.replace(
    "import sys\n", "import re\nimport sys\n"
).replace("    return text\n", '    return re.sub(r"[^a-z0-9]+", "-", text.lower()).strip("-")\n')
CORPUS = {
    "a-title.txt": "Hello, World!\n",
    "b-spaces.txt": "  Many   spaces here  \n",
    "c-mixed.txt": "Rust & Go: 2 languages\n",
    "d-plain.txt": "plain\n",
}


def patch_of(new: str) -> str:
    lines = difflib.unified_diff(SLUG_SKELETON.splitlines(True), new.splitlines(True), "a/port/slug.py", "b/port/slug.py")
    return "".join(lines)


def chat_value(text: str = "", calls: list[dict[str, Any]] | None = None) -> dict[str, Any]:
    """A model output as a recording holds it."""
    return {
        "text": text,
        "tool_calls": calls or [],
        "stop": "tool_calls" if calls else "end",
        "usage": {"input_tokens": 100, "output_tokens": 20},
    }


def recording(path: Path, provider: str, role: str, values: list[dict[str, Any]]) -> None:
    """A replay file answered in file order (sequential: keys are not looked up)."""
    lines = [
        json.dumps({"v": 1, "key": f"sha256:{provider}-{index}", "role": role, "provider": provider, "args": {}, "value": value})
        for index, value in enumerate(values)
    ]
    path.write_text("\n".join(lines) + "\n")


def patch_then_end() -> list[dict[str, Any]]:
    return [
        chat_value(calls=[{"id": "toolu_1", "name": tools.APPLY_PATCH, "args": {"patch": FIX_CALC}}]),
        chat_value("Fixed add."),
    ]


class ScriptedCoder:
    """The replacement provider: the same answers as the recording, chosen from the conversation (a patch while
    no assistant turn exists, then the end of the turn), so it is deterministic whatever runs before."""

    def __init__(self) -> None:
        self.calls = 0

    async def call(self, call: reins.ModelCall, delta: Any) -> reins.ChatOutput:
        self.calls += 1
        request = call.chat()
        if any(message.role == "assistant" for message in request.messages):
            return reins.ChatOutput(text="Fixed add.", stop=reins.chat.STOP_END, usage=reins.ModelUsage(input_tokens=100, output_tokens=20))
        return reins.ChatOutput(
            tool_calls=[reins.ProposedCall(id="toolu_1", name=tools.APPLY_PATCH, args={"patch": FIX_CALC})],
            stop=reins.chat.STOP_TOOL_CALLS,
            usage=reins.ModelUsage(input_tokens=100, output_tokens=20),
        )


class ScriptedEditor:
    """The migration's editor: answers propose_patch with the first attempt, or the second when given feedback."""

    def __init__(self) -> None:
        self.requests: list[dict[str, Any]] = []

    async def call(self, call: reins.ModelCall, delta: Any) -> reins.ChatOutput:
        content = call.chat().messages[0].content
        text = content if isinstance(content, str) else "".join(getattr(block, "text", "") for block in content)
        fields = json.loads(text)
        self.requests.append(fields)
        new = SLUG_FIRST if fields.get("feedback") is None else SLUG_SECOND
        return reins.ChatOutput(
            tool_calls=[reins.ProposedCall(id=f"edit_{fields['attempt']}", name="propose_patch", args={"patch": patch_of(new)})],
            stop=reins.chat.STOP_TOOL_CALLS,
            usage=reins.ModelUsage(input_tokens=50, output_tokens=50),
        )


async def port_slug(ctx: reins.ScriptContext) -> reins.Outcome:
    """The migration harness: capture the legacy behaviour, then let the editor propose a port until parity."""
    baseline = await ctx.tool("capture")
    feedback = None
    for attempt in (1, 2, 3):
        proposal = await ctx.model("editor").propose_patch(attempt=attempt, feedback=feedback)
        async with ctx.workspace.trial(proposal) as trial:
            report = await trial.tool("parity", baseline=baseline)
            ctx.emit("parity.checked", {"attempt": attempt, "passed": report.passed, "mismatches": report.mismatches})
            if report.passed:
                return ctx.success(diff=trial.diff, attempts=attempt, parity=report.summary)
            feedback = report.smallest_mismatch
    return ctx.blocked(reason="parity_failed", evidence=feedback)


unit_calls: list[str] = []


@reins.tool(
    "unit",
    description="Runs the unit tests of the workspace.",
    input_schema={"type": "object"},
    effects=[reins.Effect.FS_READ, reins.Effect.EXEC],
)
def unit_tool(call: reins.ToolCall, progress: Any) -> reins.ToolResult:
    """The replacement for the built-in check: the same command, served by this host."""
    if call.workspace is None or not call.workspace.root:
        raise reins.Error(reins.Code.TOOL_FAILED, "no workspace directory")
    unit_calls.append(call.workspace.root)
    done = subprocess.run(UNIT_ARGV, cwd=call.workspace.root, capture_output=True, text=True, timeout=60)
    passed = done.returncode == 0
    value = {"exit_code": done.returncode, "stdout_tail": done.stdout[-2000:], "stderr_tail": done.stderr[-2000:]}
    return reins.ToolResult(value, [reins.Evidence("unit", passed, summary="host unit tests " + ("pass" if passed else "fail"))])


def make_repo(root: Path) -> Path:
    root.mkdir()
    (root / "calc.py").write_text(BROKEN_CALC, newline="\n")
    (root / "test_calc.py").write_text(TEST_CALC, newline="\n")
    return root


def make_port(root: Path) -> Path:
    (root / "legacy").mkdir(parents=True)
    (root / "legacy" / "slug.sh").write_text(LEGACY_SLUG, newline="\n")
    (root / "port").mkdir()
    (root / "port" / "slug.py").write_text(SLUG_SKELETON, newline="\n")
    (root / "corpus").mkdir()
    for name, text in CORPUS.items():
        (root / "corpus" / name).write_text(text, newline="\n")
    return root


async def failure(started: Any, result: reins.RunResult) -> AssertionError:
    page = await started.events(limit=1000)
    return AssertionError(f"{result}\n{[event.type for event in page.events]}\n{page.events[-1].raw}")


async def tools_called(started: Any) -> list[str]:
    page = await started.events(limit=1000)
    return [event.raw["tool"] for event in page.events if event.type == "tool.started"]


async def repair_outcome(agent: reins.Agent, repo: Path) -> dict[str, Any]:
    """What a repair run achieved, in the terms the test compares across providers and tools."""
    grants = (reins.Effect.FS_READ, reins.Effect.FS_WRITE, reins.Effect.EXEC)
    started = await agent.start(reins.Task(goal="Make the unit tests pass.", workspace=reins.disposable(str(repo), *grants)))
    result = await started.wait(timeout=120)
    if result.status != reins.Status.COMPLETED:
        raise await failure(started, result)
    diff, descriptor = await started.read_artifact(result.diffs[0].ref)
    assert descriptor.kind == "diff"
    assert (repo / "calc.py").read_text() == BROKEN_CALC, "a disposable workspace leaves the repository as it was"
    return {
        "status": result.status,
        "summary": result.output["summary"],
        "attempts": result.output["attempts"],
        "checks": [(check["name"], check["passed"]) for check in result.output["checks"]],
        "files": [change.path for diff_ref in result.diffs for change in diff_ref.files],
        "fixed": b"+    return a + b" in diff and b"-    return a - b" in diff,
        "evidence": sorted({evidence.name for evidence in result.evidence if evidence.passed}),
        "tools": await tools_called(started),
        "diff": diff.decode(),
    }


def test_a_coding_loop_a_reviewer_and_a_migration_harness_on_one_runtime(runtime: str, tracer: Tracer, tmp_path: Path) -> None:
    unit_calls.clear()
    recording(tmp_path / "coder.jsonl", "replay-coder", "coder", patch_then_end() + patch_then_end())
    review_call = {"id": "toolu_r1", "name": "review.submit", "args": {"summary": "The change fixes add().", "findings": [FINDING]}}
    recording(tmp_path / "reviewer.jsonl", "replay-reviewer", "reviewer", [chat_value(calls=[review_call])])
    settings = tmp_path / "settings.json"
    settings.write_text(
        json.dumps(
            {
                "models": {
                    "replay": {
                        "replay-coder": {"file": str(tmp_path / "coder.jsonl"), "sequential": True},
                        "replay-reviewer": {"file": str(tmp_path / "reviewer.jsonl"), "sequential": True},
                    }
                },
                "tools": {"checks": {"detect": "off", "profiles": [{"name": "unit", "argv": UNIT_ARGV}]}},
            }
        )
    )
    coder = ScriptedCoder()
    editor = ScriptedEditor()
    policy = reins.static_policy(reins.ALLOW)
    loop = coding.repair(max_repairs=1, max_turns=6)
    gate = coding.require("unit")

    async def main() -> None:
        client = await reins.aio.connect(
            runtime,
            settings=settings,
            state_dir=tmp_path / "state",
            controllers={"port": reins.Script(port_slug)},
            tools=[unit_tool],
            models={"scripted-coder": coder, "scripted-editor": editor},
            trace=tracer,
            logger=lambda text: None,
        )
        try:
            # 1. The default coding loop, with the built-in replay provider and the built-in check.
            repair = reins.Agent(
                client=client, model=reins.replay("replay-coder"), tools=tools.editing(), loop=loop, verify=gate,
                policy=policy, grants=tools.grants(tools.editing()),
            )
            first = await repair_outcome(repair, make_repo(tmp_path / "repo1"))
            assert first["status"] == reins.Status.COMPLETED and first["summary"] == "Fixed add." and first["attempts"] == 1
            assert first["checks"] == [("unit", True)] and first["files"] == ["calc.py"] and first["fixed"]
            assert first["evidence"] == ["unit"]
            assert first["tools"] == ["check", tools.APPLY_PATCH, "check"], first["tools"]

            # 2. The read-only reviewer reviews that diff.
            reviewer = reins.Agent(
                client=client, model=reins.replay("replay-reviewer"), tools=tools.read_only(),
                loop=coding.review(max_corrections=1, offer_tools=[tools.READ, tools.LIST, tools.SEARCH], max_turns=4),
                policy=policy, grants=[reins.Effect.FS_READ],
            )
            reviewed_repo = make_repo(tmp_path / "review")
            started = await reviewer.start(
                reins.Task(goal="Review the change to add().", input={"changes": first["diff"]},
                           workspace=reins.disposable(str(reviewed_repo), reins.Effect.FS_READ))
            )
            review = await started.wait(timeout=120)
            if review.status != reins.Status.COMPLETED:
                raise await failure(started, review)
            assert review.output == {"summary": "The change fixes add().", "findings": [FINDING], "unverified": []}
            assert review.diffs == [] and await tools_called(started) == [tools.READ]

            # 3. The migration harness: a script controller of this host, the Python parity worker, a served editor.
            parity = reins.Worker(command=[sys.executable, str(PARITY_WORKER)], env={"PYTHONPATH": SRC})
            harness_tools = tools.combine(tools.builtin(tools.FORK, tools.APPLY_PATCH), tools.worker("parity", parity, "capture", "parity"))
            migration = reins.Agent(
                client=client, models={"editor": reins.served_model("scripted-editor", editor)}, tools=harness_tools,
                loop=reins.host_loop("port", reins.Script(port_slug)), policy=policy,
                grants=[reins.Effect.FS_READ, reins.Effect.FS_WRITE, reins.Effect.EXEC],
            )
            port_root = make_port(tmp_path / "port")
            started = await migration.start(
                reins.Task(goal="Port legacy/slug.sh to port/slug.py.",
                           workspace=reins.disposable(str(port_root), reins.Effect.FS_READ, reins.Effect.FS_WRITE, reins.Effect.EXEC))
            )
            ported = await started.wait(timeout=120)
            if ported.status != reins.Status.COMPLETED:
                raise await failure(started, ported)
            assert ported.output["attempts"] == 2 and ported.output["parity"] == "4 cases match"
            page = await started.events(limit=1000)
            checked = [event.raw["data"] for event in page.events if event.type == "custom" and event.raw["name"] == "parity.checked"]
            assert checked == [{"attempt": 1, "passed": False, "mismatches": 2}, {"attempt": 2, "passed": True, "mismatches": 0}]
            assert [request["feedback"] and request["feedback"]["name"] for request in editor.requests] == [None, "a-title.txt"]
            assert [change.path for diff_ref in ported.diffs for change in diff_ref.files] == ["port/slug.py"]
            diff, _ = await started.read_artifact(ported.diffs[0].ref)
            assert b're.sub(r"[^a-z0-9]+", "-", text.lower())' in diff
            assert any(evidence.name == "parity" and evidence.passed for evidence in ported.evidence)
            assert (port_root / "port" / "slug.py").read_text() == SLUG_SKELETON

            # 4. The provider replaced: a scripted provider served by this host, the rest unchanged.
            served = reins.Agent(
                client=client, model=reins.served_model("scripted-coder", coder), tools=tools.editing(), loop=loop,
                verify=gate, policy=policy, grants=tools.grants(tools.editing()),
            )
            second = await repair_outcome(served, make_repo(tmp_path / "repo2"))
            assert coder.calls == 2
            assert second == first

            # 5. A tool replaced: the host's unit tool instead of the built-in check, the provider as in 1.
            replaced_tools = tools.combine(tools.read_only(), tools.builtin(tools.WRITE, tools.APPLY_PATCH), tools.host(unit_tool))
            hosted = reins.Agent(
                client=client, model=reins.replay("replay-coder"), tools=replaced_tools, loop=loop, verify=gate,
                policy=policy, grants=tools.grants(replaced_tools),
            )
            third = await repair_outcome(hosted, make_repo(tmp_path / "repo3"))
            assert len(unit_calls) == 2 and third["tools"] == ["unit", tools.APPLY_PATCH, "unit"]
            assert {**third, "tools": first["tools"]} == first

            # The loop's configuration is the same in the three repair agents: only the provider or the tool changed.
            configs = [agent.run_config().to_json() for agent in (repair, served, hosted)]
            assert configs[0]["controller"] == configs[1]["controller"] == configs[2]["controller"]
            assert configs[0]["controller"]["options"]["checks"] == ["unit"]
            assert configs[0]["verify"] == configs[1]["verify"] == configs[2]["verify"]
            assert [config["models"]["coder"]["provider"] for config in configs] == ["replay-coder", "scripted-coder", "replay-coder"]
            assert "check" in configs[0]["tools"] and "check" not in configs[2]["tools"] and "unit" in configs[2]["tools"]
        finally:
            await client.close()
        tracer.check()

    run(main(), timeout=300)
