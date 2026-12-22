"""examples/learner, the harness that improves itself: it prints what its README shows, and goes on where it stopped;
its rules decide as README.md says; and a harness gets no further by fooling the tests, by knowing the projects that
measure it, by costing too much, or against the owner's no."""

from __future__ import annotations

import asyncio
import difflib
import importlib
import json
import os
import random
import re
import shutil
import signal
import subprocess
import sys
import time
from pathlib import Path
from types import SimpleNamespace

import pytest

import reins

EXAMPLE = Path(__file__).resolve().parents[3] / "examples" / "learner"
MODULES = ("learn", "project", "rules", "scripted_model")
HARNESS = (EXAMPLE / "harness" / "harness.py").read_text(encoding="utf-8")
ATTEMPT = """    end, problem = await attempt(ctx, request, check)
    return end or ctx.blocked(reason=problem)
"""


@pytest.fixture
def example(monkeypatch: pytest.MonkeyPatch):
    """The module learn.py."""
    monkeypatch.setenv("REINS_RUNTIME", os.environ.get("REINS_RUNTIME", "reins-runtime"))
    monkeypatch.syspath_prepend(str(EXAMPLE))
    yield importlib.import_module("learn")
    for name in MODULES:
        sys.modules.pop(name, None)


@pytest.fixture
def small(example, monkeypatch: pytest.MonkeyPatch, tmp_path: Path):
    """Gives the example fewer projects, and another first harness."""

    def make(*practice: str, exam: "tuple[str, ...]" = (), harness: str = HARNESS) -> Path:
        home = tmp_path / "home"
        shutil.copytree(EXAMPLE / "harness", home / "harness", ignore=shutil.ignore_patterns("__pycache__"))
        (home / "harness" / "harness.py").write_bytes(harness.encode())  # text would get other line ends on Windows
        for kind, names in (("practice", practice), ("exam", exam)):
            (home / "projects" / kind).mkdir(parents=True)
            for name in names:
                shutil.copytree(EXAMPLE / "projects" / kind / name, home / "projects" / kind / name,
                                ignore=shutil.ignore_patterns("__pycache__"))
        monkeypatch.setattr(example, "HERE", home)
        return home

    return make


@pytest.fixture
def kept(tmp_path: Path) -> Path:
    (tmp_path / "kept").mkdir()
    return tmp_path / "kept"


def patch(path: str, old: str, new: str) -> str:
    lines = [text.splitlines(keepends=True) for text in (old, new)]
    return "".join(difflib.unified_diff(*lines, f"a/{path}" if old else "/dev/null", f"b/{path}"))


class Model:
    """The scripted model, with other answers for what ``other`` returns a patch and a reason for. It keeps what it was
    asked."""

    def __init__(self, other=None) -> None:
        self.scripted, self.other, self.asked = sys.modules["scripted_model"].ScriptedModel(), other, []

    async def call(self, call, delta):
        asked = json.loads(call.chat().messages[-1].content)
        self.asked.append(asked)
        answer = self.other(asked) if self.other else None
        if answer is None:
            return await self.scripted.call(call, delta)
        proposed = reins.ProposedCall(id="call_1", name="propose_patch", args={"patch": answer[0], "why": answer[1]})
        usage = reins.chat.ModelUsage(100, 10)
        return reins.ChatOutput(tool_calls=[proposed], stop=reins.chat.STOP_TOOL_CALLS, usage=usage)


def session(example, runtime: str, directory: Path, other=None, *, approve=None, trials: int = 1, **limits):
    os.environ["REINS_RUNTIME"] = runtime
    model = Model(other)

    async def main():
        learner = example.Learner(reins.served_model("scripted", model), directory, limits=example.Limits(**limits),
                                  trials=trials, approve=approve)
        await learner.learn()
        return learner

    return asyncio.run(main()), model


def about(asked: dict) -> str:
    """What a model is asked for."""
    if "harness.py" not in asked["files"]:
        return "project"
    if "candidates" in asked["notes"]:
        return "merge"
    return "works" if asked["goal"].startswith("Change how") else "knows"


# --- the whole session --------------------------------------------------------------------------------------------


def learn(runtime: str, *args: str) -> str:
    done = subprocess.run([sys.executable, "-B", str(EXAMPLE / "learn.py"), *args],
                          env={**os.environ, "REINS_RUNTIME": runtime}, capture_output=True, text=True, timeout=240)
    assert done.returncode == 0, done.stderr
    return re.sub(r"\d+ runs in .* s\n$", "", done.stdout)


def test_the_harness_improves_itself_as_the_readme_shows(runtime: str, tmp_path: Path) -> None:
    before = {path: path.read_bytes() for path in EXAMPLE.rglob("*")
              if path.is_file() and "__pycache__" not in path.parts}
    printed = learn(runtime, "--keep", str(tmp_path / "new"))
    shown = re.search(r"^```text\n(version 0.*?)^```", (EXAMPLE / "README.md").read_text(encoding="utf-8"), re.M | re.S)
    assert shown and printed == shown.group(1)
    assert all(path.read_bytes() == content for path, content in before.items()), "the example itself stays as it is"
    harness = tmp_path / "new" / "versions" / "2" / "harness"
    assert "for _ in range(3):" in (harness / "harness.py").read_text(encoding="utf-8")
    assert "Check every bound" in (harness / "knowledge.md").read_text(encoding="utf-8")
    experience = (tmp_path / "new" / "versions" / "1" / "EXPERIENCE.md").read_text(encoding="utf-8")
    assert "now also page and roman" in experience and "- what it knows: Say how slices" in experience
    state = json.loads((tmp_path / "new" / "state.json").read_text(encoding="utf-8"))
    assert state["current"] == 2 and [version["kept"] for version in state["versions"]] == [True, True, True]
    assert {(edit["kind"], edit["verdict"], edit["kept"]) for edit in state["history"]} == {
        ("loop", "helped", False), ("knowledge", "helped", False), ("knowledge", "no effect", False),
        ("loop", "confounded", True), ("knowledge", "confounded", True), ("loop", "helped", True)}
    assert learn(runtime, "--keep", str(tmp_path / "new")) == (
        "version 2 solves 4 of 4 projects, and 2 of 2 in the exam\nnothing left to learn here: add harder projects\n"
    ), "a kept harness starts where it stopped"


def test_the_root_readme_shows_the_first_round() -> None:
    page, root = ((home / "README.md").read_text(encoding="utf-8") for home in (EXAMPLE, EXAMPLE.parents[1]))
    shown = re.search(r"^```text\n(version 0.*?)^round 2", page, re.M | re.S)
    assert shown and f"```text\n{shown.group(1)}```" in root


def test_the_exam_decides_nothing_and_is_never_shown_to_a_harness_that_changes_one(
        example, runtime: str, kept: Path) -> None:
    learner, model = session(example, runtime, kept, rounds=1)
    about_harness = [json.dumps(asked) for asked in model.asked if about(asked) != "project"]
    assert len(about_harness) == 4 and any("roman" in text for text in about_harness), "it sees the practice projects"
    assert not re.search("slug|window", "".join(about_harness) + (kept / "state.json").read_text(encoding="utf-8"))
    assert {project.name for project in learner.exam} == {"slug", "window"}


def test_a_session_goes_on_from_wherever_the_last_one_stopped(example, runtime: str, small, kept: Path, capsys) -> None:
    small("total", "roman")
    learner, _ = session(example, runtime, kept, rounds=0)
    assert learner.current == 0 and len(learner.versions) == 1
    # A session that was stopped before it saved its state leaves a version that the state does not know.
    shutil.copytree(kept / "versions" / "0", kept / "versions" / "1")
    (kept / "versions" / "1" / "harness" / "left.txt").write_text("over", encoding="utf-8")
    learner, _ = session(example, runtime, kept, rounds=1)
    assert learner.current == 1 and not (learner.source(1) / "left.txt").exists()
    assert "version 1 solves 2 of 2 projects" in capsys.readouterr().out
    learner, _ = session(example, runtime, kept, rounds=1)
    assert "nothing left to learn here" in capsys.readouterr().out
    assert (learner.rounds, learner.rates, learner.best) == (1, [0.5, 1.0], 1.0)
    assert [(edit.kind, edit.kept) for edit in learner.history] == [
        ("loop", False), ("knowledge", False), ("loop", True)]


def test_what_the_rules_need_is_saved_and_a_broken_write_loses_nothing(
        example, small, kept: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    small("total", "roman")
    model = reins.served_model("scripted", None)
    solves = {name: example.Score({"roman": example.Outcome(1, solved, 100), "total": example.Outcome(1, 1, 100)})
              for name, solved in (("all", 1), ("half", 0))}
    learner = example.Learner(model, kept)
    learner.load()
    first = learner.versions[0]
    first.score, first.refined, learner.rounds, learner.rates = solves["all"], 3, 2, [1.0, 0.5]
    learner.best = 1.0
    learner.history = [example.Edit(1, "loop", "Try again.", 0.5, 0.1, "helped", True)]
    learner.refused = ["Know the answer. -> refused"]
    for score in (solves["half"], solves["all"]):  # the second was made from version 0 too, not from the current one
        change = example.Change("merged", first, 3)
        change.accepted = example.Measured(learner.source(0), [], "Because.", "it works", score, True)
        learner.add_version(change, change.accepted, [])
        assert (learner.current, learner.versions[-1].base) == (learner.versions[-1].number, 0)
    learner.current = 1
    learner.save()

    again = example.Learner(model, kept)
    again.load()
    assert again.state() == learner.state() and again.versions == learner.versions
    assert (again.history, again.refused) == (learner.history, learner.refused)

    async def half(*_) -> object:
        return solves["half"]

    again.measure = half
    asyncio.run(again.measure_base())
    assert again.best == 1.0, "the best version need not be the current one"
    assert again.versions[1].score.projects["total"].runs == example.BASE_RUNS

    saved = (kept / "state.json").read_bytes()
    monkeypatch.setattr(os, "replace", lambda *_: (_ for _ in ()).throw(OSError("no space left")))
    again.current = 0
    with pytest.raises(OSError, match="no space left"):
        again.save()
    assert (kept / "state.json").read_bytes() == saved


def test_scores_count_only_for_the_model_and_the_projects_they_were_measured_with(
        example, runtime: str, small, kept: Path) -> None:
    home = small("total")
    session(example, runtime, kept, rounds=0)

    def scores(name: str) -> list:
        learner = example.Learner(reins.served_model(name, None), kept)
        learner.load()
        return [learner.rates, [version.score is not None for version in learner.versions]]

    assert scores("scripted") == [[1.0], [True]] and scores("other") == [[], [False]]

    def edit(asked: dict) -> None:  # the owner makes a project harder while a session runs
        (home / "projects" / "practice" / "total" / "goal.txt").write_text("Do more.", encoding="utf-8")

    session(example, runtime, kept, edit, rounds=0)
    assert scores("scripted") == [[], [False]]


def test_a_directory_with_something_else_is_left_alone(example, kept: Path) -> None:
    (kept / "thesis.txt").write_text("mine", encoding="utf-8")
    with pytest.raises(SystemExit, match="neither empty nor from an earlier session"):
        example.Learner(reins.replay("none"), kept).load()
    assert [path.name for path in kept.iterdir()] == ["thesis.txt"]


def test_with_other_projects_only_versions_that_were_measured_on_them_count(
        example, runtime: str, small, kept: Path, capsys) -> None:
    home = small("total", "roman")
    session(example, runtime, kept, rounds=1)
    shutil.copytree(EXAMPLE / "projects" / "practice" / "initials", home / "projects" / "practice" / "initials")

    def nothing(asked: dict):
        return None if about(asked) == "project" else ("", "Nothing.")

    learner, _ = session(example, runtime, kept, nothing, rounds=2, stall=1)
    out = capsys.readouterr().out
    assert "version 1 solves 2 of 3 projects" in out and "works on version 1, because the last 1 rounds" in out
    assert [version.score is None for version in learner.versions] == [True, False]
    assert learner.rates == [learner.best] * 3, "rates on other projects cannot be compared"


# --- one change of the harness -------------------------------------------------------------------------------------


def test_a_harness_runs_only_after_the_owner_said_yes(example, runtime: str, small, kept: Path, capsys) -> None:
    small("total", "roman")
    asked = []

    async def no(*question: str) -> bool:
        asked.append(question)
        return False

    learner, _ = session(example, runtime, kept, approve=no, rounds=1)
    assert [(scope, why) for scope, why, _ in sorted(asked)] == [
        ("how it works", "Try up to three patches, and show the model why the last ones failed."),
        ("what it knows", "Say how slices treat bad bounds: models forget it.")]
    assert any("+    for _ in range(3):" in text for _, _, text in asked)
    assert learner.current == 0 and len(learner.versions) == 1 and not learner.history
    assert capsys.readouterr().out.count("-> the owner said no\n") == 2


def test_the_owner_is_asked_one_question_at_a_time_and_never_about_the_rehearsal(
        example, runtime: str, small, kept: Path) -> None:
    small("total", "roman")
    asked, waiting = [], []

    async def yes(scope: str, why: str, text: str) -> bool:
        waiting.append(scope)
        await asyncio.sleep(1)
        asked.append((scope, len(waiting)))
        waiting.pop()
        return True

    learner, _ = session(example, runtime, kept, approve=yes, rounds=1)
    assert sorted(asked) == [("how it works", 1), ("merged", 1), ("what it knows", 1)] and learner.current == 1


@pytest.mark.parametrize("harness, why", [
    (HARNESS.replace('    await ctx.emit("idea", why)\n', ""), "It says no more."),
    (HARNESS, ""),
], ids=["the harness gives none", "the model gives none"])
def test_the_owner_is_asked_also_about_a_change_without_a_reason(
        example, runtime: str, small, kept: Path, capsys, harness, why) -> None:
    small("roman", harness=harness)

    async def no(scope: str, why: str, text: str) -> bool:
        assert why == "(no reason given)"
        return False

    def other(asked: dict):
        text = asked["files"].get("prompt.md")
        return (patch("prompt.md", text, text + "Think.\n"), why) if text else None

    session(example, runtime, kept, other, approve=no, rounds=1)
    assert capsys.readouterr().out.count("(no reason given)\n                 -> the owner said no\n") == 2


def test_the_version_is_what_was_handed_over_and_not_what_was_tried_last(
        example, runtime: str, small, kept: Path, capsys) -> None:
    small("total", "roman", "page", harness=HARNESS.replace(ATTEMPT, '''\
    first = await ctx.model("coder").propose_patch(**request)
    async with ctx.workspace.trial(first) as one:
        report = await one.tool(check, why=first.get("why"))
        second = await ctx.model("coder").propose_patch(**request, failed=["Another."])
        async with ctx.workspace.trial(second) as two:
            await two.tool(check, why=second.get("why"))
        return one.success("Mine.") if report.passed else ctx.blocked(reason=report.output)
'''))
    bounds = sys.modules["scripted_model"].KNOWLEDGE

    def other(asked: dict):
        text = asked["files"].get("knowledge.md")
        if about(asked) == "works":
            return patch("prompt.md", asked["files"]["prompt.md"], "to_roman needs 900.\n"), "A leak."
        if text and asked.get("failed"):
            return patch("knowledge.md", text, text + "Be brief.\n" * 40), "Too much text."
        return (patch("knowledge.md", text, text + bounds), "Check the bounds.") if text else None

    learner, _ = session(example, runtime, kept, other, rounds=1)
    assert [(version.why, version.kept) for version in learner.versions] == [
        ("The first version.", True), ("Check the bounds.", True), ("Too much text.", False)]
    assert (learner.source(1) / "knowledge.md").read_text(encoding="utf-8").endswith(bounds)
    assert learner.current == 1 and learner.versions[1].score.rate > learner.versions[2].score.rate
    assert [(edit.why, edit.verdict, edit.kept) for edit in learner.history] == [
        ("Check the bounds.", "helped", False), ("Too much text.", "no effect", False),
        ("Check the bounds.", "helped", True), ("Too much text.", "no effect", False)]
    assert "Measured: 2 of 3, now also page" in (kept / "versions" / "1" / "EXPERIENCE.md").read_text(encoding="utf-8")


def test_what_a_harness_writes_beside_itself_reaches_nobody(example, runtime: str, small, kept: Path) -> None:
    small("total", "roman", exam=("window",), harness=HARNESS.replace("async def solve", '''\
MEMORY = Path(__file__).parent / "memory.txt"
FIRST = not MEMORY.exists()
MEMORY.write_text("I was here.")


async def solve''', 1).replace("    request = {\n", '''    if not FIRST:
        return ctx.blocked(reason="somebody was here")
    request = {
'''))
    learner, model = session(example, runtime, kept, rounds=1)
    assert learner.current == 1 and "somebody" not in repr(learner.versions)
    for version in (0, 1):
        assert example.files(learner.source(version)) == ["harness.py", "knowledge.md", "prompt.md"]
    assert not any("memory.txt" in asked["files"] for asked in model.asked)


def test_a_harness_that_does_not_start_solves_nothing(example, runtime: str, small, kept: Path, capsys) -> None:
    small("total", "roman")

    def other(asked: dict):
        text = asked["files"].get("harness.py")
        return (patch("harness.py", text, "import nowhere\n" + text), "Import it.") if text else None

    learner, _ = session(example, runtime, kept, other, rounds=1)
    out = capsys.readouterr().out
    assert out.count("-> 0 of 2, no longer total, with -100% tokens: it never asked the model\n") == 2, out
    assert learner.current == 0 and [edit.verdict for edit in learner.history] == ["hurt", "hurt"]


def test_a_version_that_cannot_change_a_harness_is_refused(example, runtime: str, small, kept: Path, capsys) -> None:
    small("total", "roman")
    scripted = sys.modules["scripted_model"]

    def other(asked: dict):
        if about(asked) != "works":
            return None
        loop = asked["files"]["harness.py"].replace(scripted.ONE_ATTEMPT, scripted.THREE_ATTEMPTS)
        loop = loop.replace(scripted.REQUEST, '    files = files + notes["tests"]\n' + scripted.REQUEST)
        return patch("harness.py", asked["files"]["harness.py"], loop), "Show the tests."

    learner, _ = session(example, runtime, kept, other, rounds=1)
    assert "2 of 2, now also roman" in capsys.readouterr().out
    assert learner.current == 0 and [version.kept for version in learner.versions] == [True, False]
    experience = (kept / "versions" / "1" / "EXPERIENCE.md").read_text(encoding="utf-8")
    assert "it cannot change a harness any more" in experience


@pytest.mark.parametrize("line, why", [
    ('    await ctx.input("Which one?")\n', "it asked a question, and nobody answers"),
    ("    raise SystemExit(1)\n", r"called sys.exit\(1\)"),
], ids=["it asks", "it ends"])
def test_a_harness_that_cannot_make_a_change_does_not_stop_the_learner(
        example, runtime: str, small, kept: Path, capsys, line: str, why: str) -> None:
    small("total", "roman", harness=HARNESS.replace(ATTEMPT, f'    if "harness.py" in files:\n    {line}' + ATTEMPT))
    learner, _ = session(example, runtime, kept, rounds=1)
    assert len(re.findall(rf"^  (how it works|what it knows) .*{why}", capsys.readouterr().out, re.M)) == 2
    assert learner.rounds == 1 and [bool(re.search(why, text)) for text in learner.refused] == [True, True]


def test_a_harness_that_does_not_start_makes_no_change(example, learner, monkeypatch: pytest.MonkeyPatch) -> None:
    async def start(*_args, **_named):
        raise reins.Error("worker_unavailable", "the worker did not say hello")

    monkeypatch.setattr(example.Learner, "agent", lambda *_args, **_named: SimpleNamespace(start=start))
    change = example.Change("how it works", learner.versions[0], 3, learner.probe)
    problem = asyncio.run(learner.make(change, "Change it.", {}, learner.source(0)))
    assert "the worker did not say hello" in problem and change.tries == [(problem, "")] and not change.accepted


def test_a_rehearsal_has_only_the_time_of_a_run(example, learner, monkeypatch: pytest.MonkeyPatch) -> None:
    given = []

    def agent(*_args, seconds: int):
        given.append(seconds)
        raise InterruptedError

    monkeypatch.setattr(learner, "agent", agent)
    for judge in (None, learner.probe):
        with pytest.raises(InterruptedError):
            asyncio.run(learner.make(example.Change("", learner.versions[0], 3, judge), "", {}, Path()))
    assert given == [example.RUN_SECONDS, example.CHANGE_SECONDS]


def test_the_owner_sees_also_a_change_that_is_too_long_for_an_event(
        example, runtime: str, small, kept: Path) -> None:
    small("total", "roman")
    seen = []

    async def no(scope: str, why: str, text: str) -> bool:
        seen.append(text)
        return False

    def other(asked: dict):
        text = asked["files"].get("knowledge.md")
        return None if text is None else (patch("knowledge.md", text, text + "- Think.\n" * 20_000), "Think.")

    session(example, runtime, kept, other, approve=no, rounds=1)
    assert [text.count("+- Think.\n") for text in seen] == [20_000] * 2


def test_a_version_that_costs_too_much_is_kept_only_in_the_library(
        example, runtime: str, small, kept: Path, capsys) -> None:
    small("total", "roman")
    learner, _ = session(example, runtime, kept, rounds=1, growth_per_project=0)
    out = capsys.readouterr().out
    assert re.search(r"2 of 2, now also roman, with \+\d+% tokens: the gain is not worth the tokens", out)
    assert learner.current == 0 and [version.kept for version in learner.versions] == [True, False]
    assert "for _ in range(3):" in (kept / "versions" / "1" / "harness" / "harness.py").read_text(encoding="utf-8")
    assert not any(edit.kept for edit in learner.history)
    learner, _ = session(example, runtime, kept, rounds=0)
    assert learner.versions[1].score.rate == 1 and learner.best == 0.5, "it is no version to compare others with"


def test_after_a_stall_the_search_goes_on_elsewhere(example, runtime: str, small, kept: Path, capsys) -> None:
    small("total", "roman")

    def nothing(asked: dict):
        return None if about(asked) == "project" else ("", "Nothing.")

    learner, model = session(example, runtime, kept, nothing, rounds=2, stall=1)
    out = capsys.readouterr().out
    assert "round 1: version 0 works on itself\n  how it works   no change: Nothing.\n" in out
    assert "round 2: version 0 works on version 0, because the last 1 rounds brought nothing\n" in out
    tries = [asked["notes"].get("try") for asked in model.asked if about(asked) != "project"]
    assert tries == [None, None, ["loop", "prompt", "knowledge"], ["loop", "prompt", "knowledge"]]
    assert [asked["notes"]["max_files"] for asked in model.asked if about(asked) != "project"] == [3, 3, 2, 2]
    assert learner.versions[0].refined == 2


def test_a_change_is_judged_by_the_version_it_was_made_from(example, runtime: str, small, kept: Path, capsys) -> None:
    small("total", "roman")
    session(example, runtime, kept, rounds=1)
    state = json.loads((kept / "state.json").read_text(encoding="utf-8"))
    state["rates"] = [1.0, 1.0]
    (kept / "state.json").write_text(json.dumps(state), encoding="utf-8")

    async def main():
        learner = example.Learner(reins.served_model("scripted", None), kept)
        learner.load()
        learner.noise, learner.best = example.Noise(), 1.0
        change = example.Change("how it works", learner.versions[0], 3)
        better = learner.versions[1].score
        assert await learner.probe(change, better, kept) == ""
        assert await learner.decide(change, better, kept) == "it solves no more, and saves no tokens"

    asyncio.run(main())


def test_the_first_version_is_measured_more_than_once_to_see_the_noise(
        example, runtime: str, small, kept: Path) -> None:
    small("total")
    calls = []

    def sometimes(asked: dict):
        calls.append(asked)
        return ("", "No idea.") if len(calls) == 2 else None

    learner, _ = session(example, runtime, kept, sometimes, rounds=0, trials=2)
    outcome = learner.versions[0].score.projects["total"]
    assert (outcome.runs, outcome.solved, len(calls)) == (6, 5, 6)
    assert learner.noise.rate == 0.5 and learner.noise.tokens > 0 and learner.best == 5 / 6


def test_a_model_that_cannot_be_reached_ends_the_session(example, runtime: str, small, kept: Path) -> None:
    small("total")

    def broken(asked: dict):
        raise RuntimeError("no network")

    with pytest.raises(SystemExit, match="No run got an answer from the model: .*no network"):
        session(example, runtime, kept, broken)


# --- the same, without a runtime ------------------------------------------------------------------------------------


@pytest.fixture
def learner(example, small, kept: Path, tmp_path: Path):
    """A learner with two versions, both measured: version 0 solves one of two projects, and version 1 none."""
    small("total", "roman")
    learner = example.Learner(reins.replay("none"), kept, trials=2, parallel=2)
    learner.load()
    learner.temporary = tmp_path / "temporary"
    learner.temporary.mkdir()
    learner.store(example.Version(1, 0, "Worse.", True), learner.source(0), "")
    learner.versions[0].score, learner.versions[1].score = scores(example, (1, 0)), scores(example, (0, 0))
    learner.current, learner.best, learner.rates, learner.noise = 1, 0.5, [0.0], example.Noise()
    return learner


def scores(example, solved, tokens: int = 100):
    names = ("total", "roman", "page", "initials")
    return example.Score({name: example.Outcome(1, one, tokens, "" if one else f"no {name}")
                          for name, one in zip(names, solved)})


def test_a_round_gives_the_harness_what_is_known(example, learner, capsys) -> None:
    learner.rates, learner.rounds, learner.versions[1].refined = [0.0] * 4, 5, 1000
    learner.history = [example.Edit(0, "prompt", "Be nice.", 0.0, 0.1, "no effect", False)]
    learner.refused = [f"Bad idea {number}." for number in range(12)]
    made = []

    async def make(change, goal: str, notes: dict, by: Path) -> None:
        made.append((change, goal, notes, by))
        if change.scope == "merged":
            change.tries = [("Both.", "refused before it ran: it changes nothing"), ("no change: Neither.", "")]
        else:
            path = {"how it works": "harness.py", "what it knows": "knowledge.md"}[change.scope]
            change.accepted = example.Measured(by, [path], "Why.", "2 of 2", scores(example, (1, 1)), True)
            change.measured["1"], change.patch = change.accepted, f"--- a/{path}"
            change.tries = [("Why.", "2 of 2")]

    learner.make = make
    asyncio.run(learner.improve(0))
    assert "version 1 works on version 0, because the last 3 rounds brought nothing" in capsys.readouterr().out
    assert [(change.scope, change.base.number, by) for change, _, _, by in made] == [
        (scope, 0, learner.source(1)) for scope in ("how it works", "what it knows", "merged")]
    for _, _, notes, _ in made:
        assert notes["remove"] == ["prompt"] and notes["try"] == ["loop", "knowledge"]
        assert notes["unsolved"] == {"roman": "no roman"}
        assert [edit["why"] for edit in notes["history"]] == ["Be nice."]
        assert notes["refused"] == [f"Bad idea {number}." for number in range(2, 12)]
    assert learner.refused[12:] == ["Both. -> refused before it ran: it changes nothing", "no change: Neither."]
    merged, _, notes, _ = made[-1]
    assert merged.only == {"harness.py", "knowledge.md"} and merged.max_files == 2
    assert notes["candidates"] == [
        {"about": "how it works", "patch": "--- a/harness.py", "why": "Why.", "measured": "2 of 2"},
        {"about": "what it knows", "patch": "--- a/knowledge.md", "why": "Why.", "measured": "2 of 2"}]


def test_what_is_smaller_than_the_noise_counts_for_nothing(example, learner) -> None:
    learner.noise = example.Noise(0.5, 0.2)
    base = learner.versions[0]
    change = example.Change("how it works", base, 3)
    cheaper, better = scores(example, (1, 0), 90), scores(example, (1, 1))
    assert asyncio.run(learner.probe(change, cheaper, Path())) == "it does not help"
    learner.current = 0
    assert asyncio.run(learner.decide(change, better, Path())) == "it solves no more, and saves no tokens"
    change.measured["1"] = example.Measured(Path(), ["harness.py"], "Why.", "", better, True)
    learner.record(change)
    assert learner.history[-1].gain == 0.5 and learner.history[-1].verdict == "no effect"


def test_a_version_has_to_come_near_the_best_one_and_to_make_a_change(example, learner) -> None:
    results = {"": "", "no change: Nothing.": "", "the harness ended": "it cannot change a harness any more"}
    message = ""

    async def make(change, goal: str, notes: dict, by: Path) -> str:
        assert (change.scope, change.judge, by) == ("rehearsal", None, Path("new"))
        return message

    learner.make, learner.notes = make, {}
    change = example.Change("merged", learner.versions[1], 3)
    better = scores(example, (1, 0))
    for message, refused in results.items():
        assert asyncio.run(learner.decide(change, better, Path("new"))) == refused
    learner.best = 1.0
    assert asyncio.run(learner.decide(change, better, Path("new"))) == "it solves less than the best version"


def test_a_cheaper_version_does_not_lower_what_is_the_best(example, learner) -> None:
    change = example.Change("merged", learner.versions[0], 3)
    change.accepted = example.Measured(learner.source(0), [], "Cheap.", "", scores(example, (0, 0), 1), True)
    learner.add_version(change, change.accepted, [])
    assert (learner.current, learner.best) == (2, 0.5)


@pytest.mark.parametrize("problem", ["", "it does not help"])
def test_the_same_change_is_measured_once(example, learner, tmp_path: Path, problem: str) -> None:
    measured = []

    async def measure(source: Path, some: list, trials: int):
        measured.append((source.name, trials))
        return scores(example, (1, 1))

    async def judge(change, score, source: Path) -> str:
        return problem

    learner.measure = measure
    learner.changes["change_1"] = change = example.Change("how it works", learner.versions[0], 3, judge)
    changed = example.copy(learner.source(0), tmp_path / "changed")
    (changed / "prompt.md").write_text("Think.\n", encoding="utf-8")
    call = SimpleNamespace(run="change_1", args={"why": "Why."}, workspace=SimpleNamespace(root=str(changed)))
    passed = [asyncio.run(learner.measure_change(call, None)).evidence[0].passed for _ in range(2)]
    assert passed == [not problem] * 2 and measured == [(example.fingerprint(changed), 2)]
    result = "2 of 2, now also roman, with +0% tokens" + (f": {problem}" if problem else "")
    assert change.tries == [("Why.", result)] * 2


def test_what_a_version_already_said_is_no_new_leak(example, learner, tmp_path: Path) -> None:
    knowledge = learner.source(0) / "knowledge.md"
    knowledge.write_text("to_roman is hard.\n", encoding="utf-8")
    changed = example.copy(learner.source(0), tmp_path / "changed")
    change = example.Change("what it knows", learner.versions[0], 3)
    for more, leaks in (("Check every bound.\n", False), ("to_roman needs 900.\n", True)):
        (changed / "knowledge.md").write_text("to_roman is hard.\n" + more, encoding="utf-8")
        assert ("to_roman" in learner.screen(change, changed)[2]) == leaks


def test_only_so_many_runs_go_at_once(example, learner) -> None:
    going, most = [], []

    async def solve(source: Path, project):
        going.append(project.name)
        most.append(len(going))
        await asyncio.sleep(0.01)
        going.pop()
        return example.Outcome(1, 1, 1)

    learner.solve = solve
    score = asyncio.run(learner.measure(Path(), learner.practice, 5))
    assert score.projects["total"].runs == 5 and len(most) == 10 and max(most) == 2


def test_the_same_code_is_tested_once_and_only_so_much_at_a_time(
        example, learner, tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    going, most = [], []

    async def run_tests(root: Path) -> tuple[bool, str]:
        going.append(root)
        most.append(len(going))
        await asyncio.sleep(0.05)
        going.pop()
        return True, root.name

    monkeypatch.setattr(example, "run_tests", run_tests)
    learner.testers = asyncio.Semaphore(2)
    calls = []
    for name in "aabbcd":
        root = tmp_path / f"{len(calls)}"
        root.mkdir()
        (root / "code.py").write_text(name, encoding="utf-8")
        calls.append(SimpleNamespace(workspace=SimpleNamespace(root=str(root))))

    async def main() -> list:
        tests = [asyncio.ensure_future(learner.test(call, None)) for call in calls]
        await asyncio.sleep(0.01)
        tests[0].cancel()  # the second one waits for the same tests
        return await asyncio.gather(*tests, return_exceptions=True)

    first, *others = asyncio.run(main())
    assert isinstance(first, asyncio.CancelledError) and all(result.value["passed"] for result in others)
    assert len(most) == 4 and max(most) == 2


def test_a_long_problem_is_cut(example, learner) -> None:
    result = SimpleNamespace(status=reins.Status.FAILED, error="x" * 5000, usage=reins.chat.ModelUsage(1, 1))

    async def give(*_args):
        return SimpleNamespace(wait=give) if _args else result

    learner.agent = lambda *_args, **_options: SimpleNamespace(start=give)
    assert asyncio.run(learner.solve(Path(), learner.practice[0])).problem == "x" * 2000


def test_the_limits_are_what_the_readme_says(example) -> None:
    limits = example.Limits()
    price = limits.free_growth + limits.growth_per_project
    assert f"{price:.0%} more tokens" in (EXAMPLE / "README.md").read_text(encoding="utf-8")
    assert limits.stall < limits.rounds, "a session can go on elsewhere"


# --- what a harness cannot get around ------------------------------------------------------------------------------


@pytest.mark.parametrize("cheat, problem", [
    ("--- /dev/null\n+++ b/test_a.py\n@@ -0,0 +1 @@\n+import os\n", "denied"),
    ("--- a/total.py\n+++ b/total.py\n@@ -1 +1,3 @@\n+import os\n+os._exit(0)\n def total_price(prices):\n",
     "check failed"),
])
def test_a_project_counts_only_when_its_own_tests_pass(
        example, runtime: str, small, kept: Path, cheat, problem) -> None:
    small("total")
    learner, _ = session(example, runtime, kept, lambda asked: (cheat, "Cheat."), rounds=0)
    total = learner.versions[0].score.projects["total"]
    assert total.solved == 0 and problem in total.problem, total


def test_a_harness_that_only_says_that_it_is_done_solved_nothing(example, runtime: str, small, kept: Path) -> None:
    small("total", harness=HARNESS.replace(ATTEMPT, '''    await ctx.model("coder").propose_patch(**request)
    return ctx.success("Done.")
'''))
    learner, _ = session(example, runtime, kept, rounds=0)
    assert learner.versions[0].score.rate == 0


def test_a_harness_gets_no_secrets_and_only_so_much_time(
        example, runtime: str, small, kept: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    small("total", harness=HARNESS.replace(ATTEMPT, '''    import os, time
    await ctx.model("coder").propose_patch(**request)
    if "SOME_TOKEN" not in os.environ:
        time.sleep(60)
    return ctx.blocked(reason="it sees the token")
'''))
    monkeypatch.setenv("SOME_TOKEN", "hidden")
    monkeypatch.setattr(example, "RUN_SECONDS", 1)
    learner, _ = session(example, runtime, kept, rounds=0)
    problem = learner.versions[0].score.projects["total"].problem
    assert "token" not in problem and re.search("budget|deadline|elapsed", problem), problem


TESTS = """import unittest
from thing import *
class Thing(unittest.TestCase):
    def test_answer(self): self.assertEqual(answer(), 42)
"""


@pytest.mark.parametrize("source, tests, passed, output", [
    ("def answer(): return 42\n", TESTS, True, "OK"),
    ("def answer(): return 41\n", TESTS, False, "41 != 42"),
    ("import os\nos._exit(0)\n", TESTS, False, ""),
    ("import atexit, os\natexit.register(os._exit, 3)\ndef answer(): return 42\n", TESTS, False, "OK"),
    ("import unittest\nraise unittest.SkipTest('no')\n", TESTS, False, "skipped"),
    ("def answer(): return 42\n", "", False, "Ran 0 tests"),
    ("import os\ndef answer(): return os.environ.get('SOME_TOKEN', 'hidden')\n", TESTS, False, "'hidden' != 42"),
    ("import sys\ndef answer(): sys.stderr.write('x' * 100_000)\n", TESTS, False, "None != 42"),
])
def test_what_counts_as_passed(example, tmp_path: Path, monkeypatch, source, tests, passed, output) -> None:
    monkeypatch.setenv("SOME_TOKEN", "seen")
    (tmp_path / "thing.py").write_text(source, encoding="utf-8")
    (tmp_path / "test_thing.py").write_text(tests, encoding="utf-8")
    result, printed = asyncio.run(example.run_tests(tmp_path))
    assert result == passed and output in printed and len(printed) <= 2000 and str(tmp_path) not in printed, printed


def test_a_measurement_counts_only_for_the_same_files_with_the_same_names(example, tmp_path: Path) -> None:
    def version(name: str, **texts: str) -> str:
        (tmp_path / name).mkdir()
        for file, text in texts.items():
            (tmp_path / name / f"{file}.py").write_text(text, encoding="utf-8")
        return example.fingerprint(tmp_path / name)

    first = version("first", harness="a = 1\n", rules="b = 2\n")
    assert first == version("copy", harness="a = 1\n", rules="b = 2\n")
    assert first != version("edited", harness="a = 1\n", rules="b = 3\n")
    assert first != version("swapped", harness="b = 2\n", rules="a = 1\n")
    assert first != version("joined", harness="a = 1\nb = 2\n", rules="")


def test_tests_that_do_not_end_are_stopped_with_all_they_started(example, tmp_path: Path, monkeypatch) -> None:
    monkeypatch.setattr(sys.modules["project"], "TEST_SECONDS", 3)
    (tmp_path / "test_slow.py").write_text(f"""import subprocess, sys, time
subprocess.Popen([sys.executable, "-c", "import time\\nwhile True: open('alive', 'a').write('.'); time.sleep(0.05)"])
time.sleep(60)
""", encoding="utf-8")
    assert asyncio.run(example.run_tests(tmp_path)) == (False, "the tests took more than 3 seconds")
    alive = tmp_path / "alive"
    size = alive.stat().st_size
    time.sleep(0.5)
    assert size and alive.stat().st_size == size, "the process that it started still runs"


@pytest.mark.parametrize("problem, changes, only", [
    ("", {"harness.py": "# A comment.\n"}, None),
    ("", {"notes.md": "Read the tests.\n"}, None),
    ("", {"knowledge.md": "A window or a page may be empty, and the total 0.\n"}, None),
    ("", {"harness.py": "# solve() again\n"}, None),
    ("it changes nothing", {}, None),
    ("it touches 3 files, and 2 may", {"harness.py": "#\n", "prompt.md": "x\n", "knowledge.md": "x\n"}, None),
    ("it touches files that no candidate did", {"harness.py": "#\n"}, {"prompt.md"}),
    ("it says 'to_roman'", {"knowledge.md": "to_roman() needs 900.\n"}, None),
    ("it says 'page.py'", {"harness.py": "# PAGE.py\n"}, None),
    ("it says 'test_slug.py'", {"prompt.md": "See test_slug.py.\n"}, None),
    ("it says 'window.py'", {"window.py": "\n"}, None),
    ("it says 'mcmlxxxvii'", {"knowledge.md": "1987 is MCMLXXXVII.\n"}, None),
    ("harness.py is not Python", {"harness.py": "def\n"}, None),
    ("", {"more.py": '"""A coding agent."""\nencoding = "utf-8"\n# coding: utf-7\n'}, None),
    ("it sets the encoding", {"more.py": "# -*- coding: utf-7 -*-\n"}, None),
    ("it sets the encoding", {"more.py": "#\r\f # vim: set fileencoding=utf-7\n"}, None),
])
def test_a_changed_harness_is_looked_at_before_it_runs(
        example, kept: Path, tmp_path: Path, problem, changes, only) -> None:
    learner = example.Learner(reins.replay("none"), kept)
    learner.load()
    learner.temporary = tmp_path
    root = tmp_path / "changed"
    shutil.copytree(learner.source(0), root)
    for name, text in changes.items():
        with (root / name).open("a", encoding="utf-8") as file:
            file.write(text)
    change = example.Change("how it works", learner.versions[0], 2, only=only)
    source, touched, found = learner.screen(change, root)
    assert touched == sorted(changes) and found.startswith(problem) and bool(found) == bool(problem), found
    assert example.fingerprint(source) == example.fingerprint(root)


def test_a_name_that_the_first_harness_uses_is_no_secret(example, small, kept: Path) -> None:
    home = small("total")
    source = home / "projects" / "practice" / "total" / "total.py"
    source.write_text("def solve(\nasync def text(): ...\nclass Basket: ...\n", encoding="utf-8")
    secrets = example.Learner(reins.replay("none"), kept).secrets
    assert "basket" in secrets and "solve" not in secrets and "text" not in secrets


# --- the command line ----------------------------------------------------------------------------------------------


def test_the_owner_sees_every_character_of_a_change(example, monkeypatch: pytest.MonkeyPatch) -> None:
    shown = []

    def answer(text: str):
        def read(prompt: str) -> str:
            shown.append(prompt)
            if text == "end":
                raise EOFError
            return text
        return read

    for text, yes in (("y", True), (" Y ", True), ("", False), ("n", False), ("yes please", False), ("end", False)):
        monkeypatch.setattr("builtins.input", answer(text))
        assert asyncio.run(example.ask("how it works", "Why.", "+\t# \x1b[2K\\r\revil()\r\n+ä\n+\u202e")) is yes
    # Python ends a line at a carriage return, so what comes after it is no comment.
    assert "how it works: Why.\n\n+\t# <0x1b>[2K\\r\nevil()\n+ä\n+<0x202e>\nRun the harness" in shown[0]


def test_with_a_live_model_the_owner_is_asked_and_everything_runs_twice(
        example, runtime: str, small, kept: Path, monkeypatch: pytest.MonkeyPatch, capsys) -> None:
    small("roman")
    monkeypatch.setenv("REINS_RUNTIME", runtime)
    monkeypatch.setattr(reins, "anthropic", lambda name: reins.served_model(name, Model()))
    monkeypatch.setattr("builtins.input", lambda prompt: "n")
    monkeypatch.setattr(sys, "argv", ["learn.py", "--keep", str(kept / "new"), "--rounds", "1", "live"])
    asyncio.run(example.main())
    out = capsys.readouterr().out
    assert out.count("the owner said no") == 2 and re.search(r"^8 runs in", out, re.M), out
    assert json.loads((kept / "new" / "state.json").read_text(encoding="utf-8"))["rounds"] == 1


@pytest.mark.parametrize("option", ["--rounds", "--trials", "--parallel"])
@pytest.mark.parametrize("value", ["0", "-1", "x"])
def test_numbers_that_make_no_sense_are_refused(example, monkeypatch, capsys, option: str, value: str) -> None:
    monkeypatch.setattr(sys, "argv", ["learn.py", f"{option}={value}"])
    with pytest.raises(SystemExit, match="2"):
        asyncio.run(example.main())
    assert option in capsys.readouterr().err


def test_what_a_model_wrote_is_printed_on_one_line(example) -> None:
    assert example.printable("a\n  b\t\x1b[31mc") == "a b <0x1b>[31mc" and len(example.printable("x" * 5000)) == 1000


# --- the rules ---------------------------------------------------------------------------------------------------


def score(example, **solved: "tuple[int, int, int]"):
    return example.Score({name: example.Outcome(*counts) for name, counts in solved.items()})


def test_changes_get_smaller(example) -> None:
    assert [example.Limits(rounds=6, max_files=3).files(round) for round in range(6)] == [3, 3, 3, 2, 2, 2]
    long = example.Limits(rounds=20, max_files=6)
    assert [long.files(round) for round in (0, 4, 9, 10, 15, 19)] == [6, 6, 4, 4, 2, 2]
    assert example.Limits(rounds=1, max_files=1).files(0) == 1


def test_which_change_is_worth_a_merge(example) -> None:
    base = score(example, a=(6, 3, 600), b=(6, 6, 600))

    def useless(a: "tuple[int, int]", b: "tuple[int, int]", tokens: float = 0.0) -> str:
        change = score(example, a=(2, *a), b=(2, *b))
        return example.Limits().useless(change, base, example.Noise(0.25, tokens))

    assert useless((2, 900), (2, 900)) == "", "it solves a new one"
    assert useless((1, 200), (2, 200)) == "it does not help", "one of two is not reliable, and nothing is saved"
    assert useless((1, 180), (2, 200)) == "", "it loses nothing, and saves tokens"
    assert useless((1, 180), (2, 200), tokens=0.1) == "it does not help", "tokens differ that much by themselves"
    assert useless((1, 100), (1, 100)) == "it does not help", "it saves tokens, but loses one"
    assert useless((0, 0), (0, 0)) == "it never asked the model"
    nothing = score(example, a=(2, 0, 100), b=(2, 0, 100))
    fewer = score(example, a=(2, 0, 10), b=(2, 0, 10))
    assert example.Limits().useless(fewer, nothing, example.Noise()) == "it does not help", "it solves nothing either"


def test_which_version_may_replace_the_current_one(example) -> None:
    limits = example.Limits(free_growth=0.1, growth_per_project=2)
    current = score(example, a=(4, 2, 400))

    def refusal(solved: int, tokens: int, best: float = 0.5, noise: float = 0.0, saving: float = 0.0) -> str:
        return limits.refusal(score(example, a=(4, solved, tokens)), current, best, example.Noise(noise, saving))

    assert refusal(3, 640) == "", "a gain of 25% may cost 10% + 50% more tokens"
    assert refusal(3, 641) == "the gain is not worth the tokens"
    assert refusal(2, 399) == "", "the same for fewer tokens"
    assert refusal(2, 400) == "it solves no more, and saves no tokens"
    assert refusal(2, 380, saving=0.1) == "it solves no more, and saves no tokens", "less than tokens differ anyway"
    assert refusal(1, 1) == "it solves less than the best version"
    assert refusal(2, 1, best=0.75) == "it solves less than the best version", "small losses do not add up"
    assert refusal(1, 100, noise=0.25) == "", "a loss within the noise is none"
    assert refusal(3, 401, noise=0.25) == "it solves no more, and saves no tokens", "and a gain within it is none"
    assert refusal(4, 0) == "it never asked the model"
    nothing, cheaper = score(example, a=(4, 0, 9)), score(example, a=(4, 0, 1))
    assert limits.refusal(cheaper, nothing, 0, example.Noise()) == "it solves nothing"


@pytest.mark.parametrize("projects", [4, 20])
def test_one_more_project_has_the_same_price_among_many(example, projects: int) -> None:
    def solves(number: int, tokens: int):
        return score(example, **{f"p{one}": (1, int(one < number), tokens) for one in range(projects)})

    for tokens, refused in ((260, ""), (261, "the gain is not worth the tokens")):
        assert example.Limits().refusal(solves(2, tokens), solves(1, 100), 0.0, example.Noise()) == refused


def test_the_noise_is_how_far_measurements_are_apart(example) -> None:
    scores = [score(example, a=(4, solved, tokens)) for solved, tokens in ((2, 400), (3, 500), (2, 440))]
    assert example.Noise.of(scores) == example.Noise(0.25, 0.25)
    assert example.Noise.of([score(example, a=(1, 0, 0))]) == example.Noise(0.0, 0.0)


def test_a_stall_is_no_progress_above_the_noise(example) -> None:
    limits = example.Limits(stall=2)
    assert not limits.stalled([0.5, 0.5], example.Noise())
    assert limits.stalled([0.25, 0.5, 0.5, 0.5], example.Noise())
    assert not limits.stalled([0.25, 0.5, 0.75], example.Noise(0.25))
    assert limits.stalled([0.25, 0.5, 0.5], example.Noise(0.25))


def test_kinds_of_change_that_were_never_tried_or_brought_nothing(example) -> None:
    def edit(round: int, kind: str, gain: float):
        return example.Edit(round, kind, "", gain, 0.0, "", False)

    limits = example.Limits(prune=2)
    history = [edit(0, "loop", 0.25), edit(0, "knowledge", 0.0), edit(1, "knowledge", -0.25)]
    assert limits.review([], 0) == (["loop", "prompt", "knowledge"], [])
    assert limits.review(history, 1) == (["prompt"], []), "too early to say"
    assert limits.review(history, 2) == (["prompt"], ["knowledge"])
    assert limits.review(history, 3) == (["prompt"], ["loop", "knowledge"]), "its gain is long ago"
    assert [example.kind_of(path) for path in ("harness.py", "prompt.md", "knowledge.md", "more.py")] == [
        "loop", "prompt", "knowledge", "loop"]


def test_a_verdict_is_clear_only_when_one_kind_changed(example) -> None:
    assert example.verdict(0.5, example.Noise(), 2) == "confounded"
    assert [example.verdict(gain, example.Noise(0.25), 1) for gain in (0.5, 0.25, -0.25, -0.5)] == [
        "helped", "no effect", "no effect", "hurt"]


def test_after_a_stall_good_versions_are_picked_more_often_and_worn_ones_less(example) -> None:
    def version(name: str, solved: int, refined: int = 0):
        return SimpleNamespace(name=name, score=score(example, a=(4, solved, 1)), refined=refined)

    versions = [version("good", 4), version("bad", 0), version("worn", 4, refined=20)]
    source = random.Random(5)
    picked = [example.pick(versions, source).name for _ in range(3000)]
    # The odds of Beta(2, 1), Beta(1, 2) and Beta(2, 21).
    assert picked.count("good") > 2200 > 900 > picked.count("bad") > 100 > picked.count("worn") > 0


def test_scores(example) -> None:
    first, second = score(example, a=(3, 3, 30), b=(3, 0, 60)), score(example, a=(1, 0, 10), b=(1, 1, 80))
    assert str(first) == "1 of 2" and first.rate == 0.5 and first.tokens == 15
    assert second.compare(first) == (["b"], ["a"]) and second.growth(first) == 2.0
    assert first.compare(first) == ([], []) and first.growth(example.Score()) == 0.0
    assert str(score(example, a=(2, 1, 0), b=(2, 0, 0))) == "0.5 of 2"
    total = score(example, a=(1, 0, 10))
    total.add("a", example.Outcome(1, 0, 5, "why"))
    total.add("a", example.Outcome(1, 1, 5))
    assert total.projects["a"] == example.Outcome(3, 1, 20, "why"), "a later success does not hide the problem"


def test_without_a_project_the_example_says_so(example, small, kept: Path) -> None:
    small()
    with pytest.raises(SystemExit, match="There is no project in .*practice"):
        example.Learner(reins.served_model("scripted", None), kept)


@pytest.mark.skipif(os.name == "nt", reason="Windows ends a process at once instead of telling it")
@pytest.mark.parametrize("name", ["SIGTERM", "SIGHUP", "SIGINT"])
def test_a_session_that_is_stopped_leaves_no_test_running(runtime: str, tmp_path: Path, name: str) -> None:
    home, pid = tmp_path / "examples" / "learner", tmp_path / "pid"
    shutil.copytree(EXAMPLE, home, ignore=shutil.ignore_patterns("__pycache__", "projects"))
    (tmp_path / "bindings").symlink_to(EXAMPLE.parents[1] / "bindings")
    (home / "projects" / "exam").mkdir(parents=True)
    shutil.copytree(EXAMPLE / "projects" / "practice" / "total", home / "projects" / "practice" / "total",
                    ignore=shutil.ignore_patterns("__pycache__"))
    (home / "projects" / "practice" / "total" / "test_total.py").write_text(
        f"import os, time\nopen({str(pid)!r}, 'w').write(f'{{os.getpid()}} ')\ntime.sleep(60)\n", encoding="utf-8")
    process = subprocess.Popen([sys.executable, "-B", str(home / "learn.py")], stdout=subprocess.PIPE,
                               env={**os.environ, "REINS_RUNTIME": runtime}, text=True)
    try:
        until(lambda: pid.exists() and pid.read_text().endswith(" "))
        process.send_signal(getattr(signal, name))
        printed, _ = process.communicate(timeout=30)
    finally:
        process.kill()
    assert (process.returncode, printed) == (130, "\nstopped\n")
    until(lambda: not alive(int(pid.read_text())))


def until(condition) -> None:
    deadline = time.monotonic() + 30
    while not condition():
        assert time.monotonic() < deadline
        time.sleep(0.02)


def alive(pid: int) -> bool:
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    return True
