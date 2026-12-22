"""A harness that improves itself.

    cargo build -p reins-runtime
    python3 examples/learner/learn.py                              # offline, with a scripted model
    ANTHROPIC_API_KEY=... python3 examples/learner/learn.py MODEL  # with a live Anthropic model

harness.py is a small loop that repairs projects. It is measured on the ones in projects/, and then it gets its own
source as the next project, with the goal to solve more of them. A new version counts only once it has been run and
has solved more, and the next change is then made by that version.
"""

import argparse
import asyncio
import difflib
import os
import shutil
import subprocess
import sys
import tempfile
from dataclasses import asdict, dataclass
from pathlib import Path

HERE = Path(__file__).resolve().parent
REPOSITORY = HERE.parents[1]
BINDING = REPOSITORY / "bindings" / "python" / "src"
BINARY = "reins-runtime.exe" if os.name == "nt" else "reins-runtime"
sys.path.insert(0, str(BINDING))  # or: pip install bindings/python
os.environ.setdefault("REINS_RUNTIME", str(REPOSITORY / "target" / "debug" / BINARY))

import reins  # noqa: E402
from reins import aio, coding, events, tools  # noqa: E402
from scripted_model import ScriptedModel  # noqa: E402

EFFECTS = (reins.Effect.FS_READ, reins.Effect.FS_WRITE, reins.Effect.EXEC)


@dataclass
class Score:
    solved: int
    exam: int       # how many of the solved ones are exam projects
    of: int
    failures: dict  # practice projects only: what went wrong in the exam stays secret

    def __str__(self) -> str:
        return f"{self.solved} of {self.of}"


@reins.tool("tests", description="Runs the project's tests.", effects=["fs.read", "exec"], idempotent=True)
def run_tests(call: reins.ToolCall, progress) -> reins.ToolResult:
    command = [sys.executable, "-B", "-m", "unittest", "--failfast"]
    done = subprocess.run(command, cwd=call.workspace.root, capture_output=True, text=True, timeout=60)
    passed = done.returncode == 0
    return reins.ToolResult({"passed": passed, "output": done.stderr[-2000:]}, [reins.Evidence("tests", passed)])


class Learner:
    def __init__(self, model: reins.ModelBinding, harness: Path, approve):
        self.model, self.harness, self.approve = model, harness, approve
        describe = reins.tool("measure", description="Runs this version on every project.", effects=["exec"])
        self.measure_tool = describe(self.is_better)

    def agent(self, harness: Path, check: reins.Tool, *rules: reins.PolicyRule) -> reins.Agent:
        """The harness in this directory, with a check that its result has to pass."""
        process = reins.Worker([sys.executable, "-B", str(harness / "harness.py")], env={"PYTHONPATH": str(BINDING)})
        built_in = tools.builtin(tools.READ, tools.LIST, tools.APPLY_PATCH, tools.FORK, tools.DISCARD)
        return reins.Agent(
            client=self.client,
            loop=reins.worker_loop("solve", "harness", process),
            model=self.model,
            tools=tools.combine(built_in, tools.host(check)),
            verify=coding.require(check.spec.name),
            policy=reins.static_policy(reins.ALLOW, *rules),
            grants=EFFECTS,
            max_steps=60,
        )

    async def solve(self, harness: Path, project: Path) -> str | None:
        """Run a harness on one project; None when it solved it, else what went wrong."""
        source = next(path.name for path in project.glob("*.py") if not path.name.startswith("test_"))
        task = {"goal": (project / "goal.txt").read_text().strip(), "source": source, "check": "tests"}
        keep_tests = reins.PolicyRule(reins.DENY, effect="fs.write", paths=["test_*"])
        run = await self.agent(harness, run_tests, keep_tests).start(
            reins.Task(task["goal"], input=task, workspace=reins.disposable(project, *EFFECTS)))
        result = await run.wait(timeout=300)
        return None if result.status == reins.Status.COMPLETED else str(result.error)

    async def measure(self, harness: Path) -> Score:
        projects = sorted((HERE / "projects").glob("*/*"))
        problems = await asyncio.gather(*(self.solve(harness, project) for project in projects))
        solved = [project for project, problem in zip(projects, problems) if problem is None]
        return Score(
            solved=len(solved),
            exam=sum(project.parent.name == "exam" for project in solved),
            of=len(projects),
            failures={project.name: problem for project, problem in zip(projects, problems)
                      if problem and project.parent.name == "practice"},
        )

    async def is_better(self, call: reins.ToolCall, progress) -> reins.ToolResult:
        score = await self.measure(Path(call.workspace.root))
        better = score.solved > self.best.solved and score.exam >= self.best.exam
        output = f"This version solves {score} projects; the current one solves {self.best}. Unsolved: {score.failures}"
        evidence = reins.Evidence("measure", better, data=asdict(score))
        return reins.ToolResult({"passed": better, "output": output}, [evidence])

    async def improve(self) -> bool:
        """Give the harness its own source to work on, and replace it if the new version solves more."""
        goal = f"This harness solves {self.best} projects. Make it solve more. Unsolved: {self.best.failures}"
        ask_first = reins.PolicyRule(reins.DEFER, tool=tools.APPLY_PATCH)
        run = await self.agent(self.harness, self.measure_tool, ask_first).start(
            reins.Task("Improve the harness.", input={"goal": goal, "source": "harness.py", "check": "measure"},
                       workspace=reins.disposable(self.harness, *EFFECTS)))
        async for event in await run.subscribe():
            if isinstance(event, events.Custom):
                print("  idea:    ", event.data)
            elif isinstance(event, events.ApprovalRequested):
                yes = await self.approve(event.args["patch"])
                await run.resolve(event.id, reins.allow() if yes else reins.deny(reason="The owner said no."))
            elif isinstance(event, events.EvidenceRecorded):
                score = Score(**event.evidence.data)
                print(f"  measured: {score} solved,", "kept" if event.evidence.passed else "rejected")
        result = await run.result()
        if result.status != reins.Status.COMPLETED:
            print("  stopped: ", result.error)
            return False
        (await run.verified_diff(result.diffs[0])).apply_to(self.harness)
        self.best = next(Score(**item.data) for item in result.evidence if item.name == "measure")
        return True

    async def learn(self) -> None:
        served = {self.model.provider: self.model.served} if self.model.served else {}
        async with await aio.connect(tools=[run_tests, self.measure_tool], models=served) as self.client:
            self.best = await self.measure(self.harness)
            print(f"generation 0 solves {self.best} projects")
            generation = 0
            while self.best.solved < self.best.of and await self.improve():
                generation += 1
                print(f"generation {generation} solves {self.best} projects")
            if self.best.solved == self.best.of:
                print("nothing left to learn here: add harder projects")


async def allow(patch: str) -> bool:
    return True


async def ask(patch: str) -> bool:
    print(patch)
    answer = await asyncio.to_thread(input, "Run the harness with this change? [y/N] ")
    return answer.strip().lower() == "y"


def main() -> None:
    options = argparse.ArgumentParser(description="A harness that improves itself.")
    options.add_argument("model", nargs="?", help="a live Anthropic model; without it, a scripted one")
    options.add_argument("--keep", type=Path, help="the directory of the improved harness, to go on from the next time")
    options = options.parse_args()
    if options.model:
        model, approve = reins.anthropic(options.model), ask
    else:
        model, approve = reins.served_model("scripted", ScriptedModel()), allow
    with tempfile.TemporaryDirectory() as temporary:
        harness = (options.keep or Path(temporary)).resolve()
        harness.mkdir(parents=True, exist_ok=True)
        if not (harness / "harness.py").exists():
            shutil.copy(HERE / "harness.py", harness)
        before = (harness / "harness.py").read_text().splitlines()
        asyncio.run(Learner(model, harness, approve).learn())
        after = (harness / "harness.py").read_text().splitlines()
        print(*difflib.unified_diff(before, after, "harness.py", "harness.py, improved", lineterm=""), sep="\n")


if __name__ == "__main__":
    main()
