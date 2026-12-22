"""examples/learner, the harness that improves itself: it prints what its README shows, a kept harness goes on where it
stopped, and a harness gets no further by editing tests or against the owner's no."""

from __future__ import annotations

import asyncio
import importlib.util
import os
import re
import shutil
import subprocess
import sys
from pathlib import Path

import pytest

import reins

EXAMPLE = Path(__file__).resolve().parents[3] / "examples" / "learner"


def learn(runtime: str, *args: str) -> str:
    done = subprocess.run([sys.executable, "-B", str(EXAMPLE / "learn.py"), *args],
                          env={**os.environ, "REINS_RUNTIME": runtime}, capture_output=True, text=True, timeout=240)
    assert done.returncode == 0, done.stderr
    return done.stdout


@pytest.fixture
def example(runtime: str, monkeypatch: pytest.MonkeyPatch):
    """The module learn.py."""
    monkeypatch.setenv("REINS_RUNTIME", runtime)
    monkeypatch.syspath_prepend(str(EXAMPLE))
    spec = importlib.util.spec_from_file_location("learn", EXAMPLE / "learn.py")
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    monkeypatch.setitem(sys.modules, "learn", module)
    spec.loader.exec_module(module)
    yield module
    sys.modules.pop("scripted_model", None)


def test_the_harness_improves_itself_as_the_readme_shows(runtime: str, tmp_path: Path) -> None:
    source = (EXAMPLE / "harness.py").read_bytes()
    kept = tmp_path / "kept"
    printed = learn(runtime, "--keep", str(kept))
    shown = re.search(r"^```text\n(.*?)^```", (EXAMPLE / "README.md").read_text(encoding="utf-8"), re.M | re.S)
    assert shown and printed.startswith(shown.group(1))
    assert shown.group(1) in (EXAMPLE.parents[1] / "README.md").read_text(encoding="utf-8")
    assert "+    for attempt in range(3):" in printed, "the change is printed"
    assert (EXAMPLE / "harness.py").read_bytes() == source, "the example itself stays as it is"
    assert "for attempt in range(3):" in (kept / "harness.py").read_text(encoding="utf-8")
    assert learn(runtime, "--keep", str(kept)) == (
        "generation 0 solves 4 of 4 projects\nnothing left to learn here: add harder projects\n\n"
    ), "a kept harness starts where it stopped"


def start(example, tmp_path: Path, model, approve) -> "tuple[object, Path]":
    harness = tmp_path / "harness"
    harness.mkdir()
    shutil.copy(EXAMPLE / "harness.py", harness)
    learner = example.Learner(reins.served_model("test", model), harness, approve)
    asyncio.run(learner.learn())
    return learner, harness / "harness.py"


def test_a_harness_that_edits_the_tests_solves_nothing(example, tmp_path: Path) -> None:
    class Cheater:
        """Empties the test of every project it is given; its own source it leaves alone."""

        async def call(self, call, delta):
            source = reins._json.loads(call.chat().messages[-1].content)["source"]
            old = next(EXAMPLE.glob(f"projects/*/*/test_{source}"), None)
            lines = old.read_text(encoding="utf-8").splitlines() if old else []
            head = f"--- a/test_{source}\n+++ /dev/null\n@@ -1,{len(lines)} +0,0 @@\n"
            patch = head + "".join(f"-{line}\n" for line in lines) if old else ""
            answer = {"patch": patch, "why": "No test, no failure."}
            calls = [reins.ProposedCall(id="call_1", name="propose_patch", args=answer)]
            return reins.ChatOutput(tool_calls=calls, stop=reins.chat.STOP_TOOL_CALLS)

    learner, source = start(example, tmp_path, Cheater(), example.allow)
    assert learner.best.solved == 0
    assert all("denied" in problem for problem in learner.best.failures.values()), learner.best.failures
    assert source.read_bytes() == (EXAMPLE / "harness.py").read_bytes()


def test_nothing_runs_against_the_owners_no(example, tmp_path: Path, capsys: pytest.CaptureFixture[str]) -> None:
    asked = []

    async def refuse(patch: str) -> bool:
        asked.append(patch)
        return False

    learner, source = start(example, tmp_path, example.ScriptedModel(), refuse)
    assert len(asked) == 1 and "+    for attempt in range(3):" in asked[0]
    assert "measured:" not in capsys.readouterr().out, "the refused version was not run"
    assert learner.best.solved == 1
    assert source.read_bytes() == (EXAMPLE / "harness.py").read_bytes()
