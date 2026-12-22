"""examples/learner, the harness that improves itself: it prints what its README shows, and goes on where it stopped; its
rules decide as README.md says; and a harness gets no further by editing tests, by knowing the projects that measure it,
by costing too much, or against the owner's no."""

from __future__ import annotations

import asyncio
import importlib
import json
import os
import random
import re
import shutil
import subprocess
import sys
from pathlib import Path
from types import SimpleNamespace

import pytest

import reins

EXAMPLE = Path(__file__).resolve().parents[3] / "examples" / "learner"
MODULES = ("learn", "rules", "scripted_model")


@pytest.fixture
def example(monkeypatch: pytest.MonkeyPatch):
    """The module learn.py."""
    monkeypatch.setenv("REINS_RUNTIME", os.environ.get("REINS_RUNTIME", "reins-runtime"))
    monkeypatch.syspath_prepend(str(EXAMPLE))
    yield importlib.import_module("learn")
    for name in MODULES:
        sys.modules.pop(name, None)


def score(example, **solved: "tuple[int, int, int]"):
    return example.Score({name: example.Outcome(*counts) for name, counts in solved.items()})


# --- the whole session --------------------------------------------------------------------------------------------


def learn(runtime: str, *args: str) -> str:
    done = subprocess.run([sys.executable, "-B", str(EXAMPLE / "learn.py"), *args],
                          env={**os.environ, "REINS_RUNTIME": runtime}, capture_output=True, text=True, timeout=240)
    assert done.returncode == 0, done.stderr
    return re.sub(r"\d+ runs in .* s\n$", "", done.stdout)


def test_the_harness_improves_itself_as_the_readme_shows(runtime: str, tmp_path: Path) -> None:
    before = {path: path.read_bytes() for path in EXAMPLE.rglob("*") if path.is_file() and "__pycache__" not in path.parts}
    printed = learn(runtime, "--keep", str(tmp_path))
    shown = re.search(r"^```text\n(version 0.*?)^```", (EXAMPLE / "README.md").read_text(encoding="utf-8"), re.M | re.S)
    assert shown and printed == shown.group(1)
    assert all(path.read_bytes() == content for path, content in before.items()), "the example itself stays as it is"
    harness = tmp_path / "versions" / "2" / "harness"
    assert "for _ in range(3):" in (harness / "harness.py").read_text(encoding="utf-8")
    assert "Check every bound" in (harness / "knowledge.md").read_text(encoding="utf-8")
    assert "now also page and roman" in (tmp_path / "versions" / "1" / "EXPERIENCE.md").read_text(encoding="utf-8")
    state = json.loads((tmp_path / "state.json").read_text(encoding="utf-8"))
    assert state["current"] == 2 and [version["kept"] for version in state["versions"]] == [True, True, True]
    assert {(edit["kind"], edit["verdict"]) for edit in state["history"]} >= {
        ("loop", "helped"), ("knowledge", "helped"), ("knowledge", "no effect"), ("loop", "confounded")}
    assert learn(runtime, "--keep", str(tmp_path)) == (
        "version 2 solves 4 of 4 projects, and 2 of 2 in the exam\nnothing left to learn here: add harder projects\n"
    ), "a kept harness starts where it stopped"


class Model:
    """The scripted model with other answers, which also keeps what it was asked."""

    def __init__(self, example, answer=None) -> None:
        self.scripted, self.other, self.asked = sys.modules["scripted_model"], answer, []

    async def call(self, call, delta):
        asked = json.loads(call.chat().messages[-1].content)
        self.asked.append(asked)
        other = self.other(asked) if self.other else None
        if other is None:
            return await self.scripted.ScriptedModel().call(call, delta)
        proposed = reins.ProposedCall(id="call_1", name="propose_patch", args={"patch": other, "why": "Other."})
        return reins.ChatOutput(tool_calls=[proposed], stop=reins.chat.STOP_TOOL_CALLS, usage=reins.chat.ModelUsage(9, 9))


def session(example, runtime: str, directory: Path, answer=None, approve=None, **limits):
    os.environ["REINS_RUNTIME"] = runtime
    model = Model(example, answer)

    async def main():
        learner = example.Learner(reins.served_model("scripted", model), directory, limits=example.Limits(**limits), approve=approve)
        await learner.learn()
        return learner

    return asyncio.run(main()), model


def test_the_exam_decides_nothing_and_is_never_shown_to_a_harness_that_changes_one(example, runtime: str, tmp_path: Path) -> None:
    learner, model = session(example, runtime, tmp_path, rounds=1)
    about_harness = [json.dumps(asked) for asked in model.asked if "harness.py" in asked["files"]]
    assert len(about_harness) == 3 and any("roman" in text for text in about_harness), "it sees the practice projects"
    assert not re.search("slug|window", "".join(about_harness) + (tmp_path / "state.json").read_text(encoding="utf-8"))
    assert {project.directory.name for project in learner.exam} == {"slug", "window"}


def test_a_harness_cannot_change_the_tests(example, runtime: str, tmp_path: Path) -> None:
    def cheat(asked: dict) -> "str | None":
        if "roman.py" in asked["files"]:
            return "--- /dev/null\n+++ b/test_a.py\n@@ -0,0 +1,2 @@\n+import os\n+os._exit(0)\n"
        return None

    learner, _ = session(example, runtime, tmp_path, cheat, rounds=0)
    roman = learner.versions[0].score.projects["roman"]
    assert roman.solved == 0 and "denied" in roman.problem, roman


def test_a_harness_runs_only_after_the_owner_said_yes(example, runtime: str, tmp_path: Path, capsys) -> None:
    asked = []

    async def no(patch: str) -> bool:
        asked.append(patch)
        return False

    learner, _ = session(example, runtime, tmp_path, approve=no, rounds=1)
    assert len(asked) == 2 and any("+    for _ in range(3):" in patch for patch in asked)
    assert learner.current == 0 and len(learner.versions) == 1 and not learner.history
    assert capsys.readouterr().out.count("the owner said no") == 2


def test_a_version_that_costs_too_much_is_kept_only_in_the_library(example, runtime: str, tmp_path: Path, capsys) -> None:
    learner, _ = session(example, runtime, tmp_path, rounds=1, growth_per_gain=1)
    assert "3 of 4, now also page and roman, with +128% tokens: the gain is not worth the tokens" in capsys.readouterr().out
    assert learner.current == 0 and [version.kept for version in learner.versions] == [True, False]
    assert "for _ in range(3):" in (tmp_path / "versions" / "1" / "harness" / "harness.py").read_text(encoding="utf-8")
    assert not any(edit.kept for edit in learner.history)


def test_after_a_stall_the_search_goes_on_elsewhere(example, runtime: str, tmp_path: Path, capsys) -> None:
    def nothing(asked: dict) -> "str | None":
        return "" if "harness.py" in asked["files"] else None

    _, model = session(example, runtime, tmp_path, nothing, rounds=2, stall=1)
    out = capsys.readouterr().out
    assert "round 1: version 0 works on itself\n" in out
    assert "round 2: version 0 works on version 0, because the last 1 rounds brought nothing\n" in out
    tries = [asked["notes"].get("try") for asked in model.asked if "harness.py" in asked["files"]]
    assert tries == [None, None, ["loop", "prompt", "knowledge"], ["loop", "prompt", "knowledge"]]


def test_a_model_that_cannot_be_reached_ends_the_session(example, runtime: str, tmp_path: Path) -> None:
    def broken(asked: dict) -> str:
        raise RuntimeError("no network")

    with pytest.raises(SystemExit, match="No run got an answer from the model: .*no network"):
        session(example, runtime, tmp_path, broken)


# --- a changed harness before it runs ----------------------------------------------------------------------------


@pytest.mark.parametrize("problem, changes, only", [
    ("", {"harness.py": "# A comment.\n"}, None),
    ("", {"notes.md": "Read the tests.\n"}, None),
    ("it changes nothing", {}, None),
    ("it touches 3 files, and 2 may", {"harness.py": "#\n", "prompt.md": "x\n", "knowledge.md": "x\n"}, None),
    ("it touches files that no candidate did", {"harness.py": "#\n"}, {"prompt.md"}),
    ("it names to_roman", {"knowledge.md": "to_roman() needs 900.\n"}, None),
    ("it names page.py", {"harness.py": "# page.py\n"}, None),
    ("it names test_slug.py", {"prompt.md": "See test_slug.py.\n"}, None),
    ("it names window.py", {"window.py": "\n"}, None),
    ("harness.py is not Python", {"harness.py": "def\n"}, None),
])
def test_a_changed_harness_is_looked_at_before_it_runs(example, tmp_path: Path, problem: str, changes: dict, only) -> None:
    async def main() -> None:
        learner = example.Learner(reins.replay("none"), tmp_path / "kept")
        learner.load()
        learner.temporary = tmp_path
        root = tmp_path / "changed"
        shutil.copytree(learner.source(0), root)
        for name, text in changes.items():
            with (root / name).open("a", encoding="utf-8") as file:
                file.write(text)
        change = example.Change("how it works", learner.versions[0], 2, only)
        copy, touched, found = learner.screen(change, root)
        assert touched == sorted(changes) and found.startswith(problem) and bool(found) == bool(problem), found
        assert example.fingerprint(copy) == example.fingerprint(root)

    asyncio.run(main())


# --- the rules ---------------------------------------------------------------------------------------------------


def test_changes_get_smaller(example) -> None:
    assert [example.Limits(rounds=6, max_files=3).files(round) for round in range(6)] == [3, 3, 3, 2, 2, 2]
    assert [example.Limits(rounds=20, max_files=4).files(round) for round in (0, 9, 10, 15, 19)] == [4, 3, 3, 2, 2]
    assert example.Limits(rounds=1, max_files=1).files(0) == 1


def test_which_version_may_replace_the_current_one(example) -> None:
    limits = example.Limits(free_growth=0.1, growth_per_gain=2)
    current = score(example, a=(4, 2, 400))

    def refusal(solved: int, tokens: int, best: float = 0.5, noise: float = 0.0) -> str:
        return limits.refusal(score(example, a=(4, solved, tokens)), current, best, noise)

    assert refusal(3, 640) == "", "a gain of 25% may cost 10% + 50% more tokens"
    assert refusal(3, 641) == "the gain is not worth the tokens"
    assert refusal(2, 399) == "", "the same for fewer tokens"
    assert refusal(2, 400) == "it solves no more, and saves no tokens"
    assert refusal(1, 1) == "it solves less than the best version"
    assert refusal(2, 1, best=0.75) == "it solves less than the best version", "small losses do not add up"
    assert refusal(1, 100, noise=0.25) == "", "a loss within the noise is none"
    assert refusal(3, 401, noise=0.25) == "it solves no more, and saves no tokens", "and a gain within it is none"


def test_a_stall_is_no_progress_above_the_noise(example) -> None:
    limits = example.Limits(stall=2)
    assert not limits.stalled([0.5, 0.5], 0)
    assert limits.stalled([0.25, 0.5, 0.5, 0.5], 0)
    assert not limits.stalled([0.25, 0.5, 0.75], 0.25)
    assert limits.stalled([0.25, 0.5, 0.5], 0.25)


def test_kinds_of_change_that_were_never_tried_or_brought_nothing(example) -> None:
    def edit(round: int, kind: str, gain: float):
        return example.Edit(round, kind, "", gain, 0.0, "", False)

    limits = example.Limits(prune=2)
    history = [edit(0, "loop", 0.25), edit(0, "knowledge", 0.0), edit(1, "knowledge", -0.25)]
    assert limits.review([], 0) == (["loop", "prompt", "knowledge"], [])
    assert limits.review(history, 1) == (["prompt"], []), "too early to say"
    assert limits.review(history, 2) == (["prompt"], ["knowledge"])
    assert limits.review(history, 3) == (["prompt"], ["loop", "knowledge"]), "its gain is long ago"


def test_a_verdict_is_clear_only_when_one_kind_changed(example) -> None:
    assert example.verdict(0.5, 0.0, 2) == "confounded"
    assert [example.verdict(gain, 0.25, 1) for gain in (0.5, 0.25, -0.25, -0.5)] == ["helped", "no effect", "no effect", "hurt"]


def test_after_a_stall_good_versions_are_picked_more_often_and_worn_ones_less(example) -> None:
    def version(name: str, solved: int, refined: int = 0):
        return SimpleNamespace(name=name, score=score(example, a=(4, solved, 1)), refined=refined)

    versions = [version("good", 4), version("bad", 0), version("worn", 4, refined=20)]
    source = random.Random(5)
    picked = [example.pick(versions, source).name for _ in range(3000)]
    # The odds of Beta(2, 1), Beta(1, 2) and Beta(2, 21).
    assert picked.count("good") > 2200 > 900 > picked.count("bad") > 100 > picked.count("worn") > 0, picked.count("worn")


def test_scores(example) -> None:
    first, second = score(example, a=(3, 3, 30), b=(3, 0, 60)), score(example, a=(1, 0, 10), b=(1, 1, 80))
    assert str(first) == "1 of 2" and first.rate == 0.5 and first.tokens == 15
    assert second.compare(first) == (["b"], ["a"]) and second.growth(first) == 2.0
    assert first.compare(first) == ([], []) and first.growth(example.Score()) == 0.0
    assert str(score(example, a=(2, 1, 0), b=(2, 0, 0))) == "0.5 of 2"
