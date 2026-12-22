"""The harness: a loop that repairs a project until its check passes.

This file is also one of the projects it works on. See learn.py.
"""

import reins
from reins import worker

ANSWER = 'Call propose_patch with {"patch": "<a unified diff with a/ and b/ paths>", "why": "<one sentence>"}.'


async def solve(ctx: reins.ScriptContext, goal: str, source: str, check: str) -> reins.Outcome:
    code = (await ctx.tool("workspace.read", path=source)).content
    patch = await ctx.model("coder").propose_patch(goal=goal, source=source, code=code, answer=ANSWER)
    await ctx.emit("patch.proposed", patch.get("why"))
    async with ctx.workspace.trial(patch) as trial:
        report = await trial.tool(check)
        if report.passed:
            return ctx.success(diff=trial.diff)
    return ctx.blocked(reason="the patch failed the check")


if __name__ == "__main__":
    worker.serve(controllers={"solve": reins.Script(solve)})
