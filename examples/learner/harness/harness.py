"""The harness, version 0: it asks a model for a patch, and tries it on a copy of the project.

The learner also gives it this directory as a project, so any line here may change.
"""

from pathlib import Path

import reins
from reins import worker


async def solve(ctx: reins.ScriptContext, goal: str, files: list[str], check: str, notes: dict) -> reins.Outcome:
    request = {
        "instructions": text("prompt.md"),
        "knowledge": text("knowledge.md"),
        "goal": goal,
        "files": {path: (await ctx.tool("workspace.read", path=path)).content for path in files},
        "notes": notes,
    }
    end, problem = await attempt(ctx, request, check)
    return end or ctx.blocked(reason=problem)


async def attempt(ctx: reins.ScriptContext, request: dict, check: str) -> tuple[reins.Outcome | None, str]:
    """Ask for a patch and try it. Returns how the run ends, or else what is wrong with the patch."""
    answer = await ctx.model("coder").propose_patch(**request)
    why = str(answer.get("why") or "(no reason given)")
    await ctx.emit("idea", why)
    if not answer.get("patch"):
        return ctx.blocked(reason=f"no change: {why}"), ""
    try:
        async with ctx.workspace.trial(answer) as trial:
            report = await trial.tool(check, why=why)
            if report.passed:
                return trial.success(why), ""
            return None, f"{why} The check failed: {report.output}"
    except reins.Error as error:
        return None, f"{why} It could not be tried: {error}"


def text(name: str) -> str:
    return (Path(__file__).parent / name).read_text(encoding="utf-8")


if __name__ == "__main__":
    worker.serve(controllers={"solve": reins.Script(solve)})
