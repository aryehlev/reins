"""Stands in for a real model, so that the example runs offline and the same way every time.

The answers are written down here, but which one it gives depends on what the harness shows it, as with a real model:
from the code alone it guesses, from the output of a failed check it corrects one mistake, and from the tests it gets
everything right.
"""

import difflib
import json

import reins

GUESS_MEDIAN = """def median(numbers):
    middle = len(numbers) // 2
    if len(numbers) % 2:
        return numbers[middle]
    return (numbers[middle - 1] + numbers[middle]) / 2
"""
# A pair of signs that is missing, and the entry it belongs in front of.
ROMAN = [
    ("IV", 4, '(1, "I")'),
    ("IX", 9, '(5, "V")'),
    ("XL", 40, '(10, "X")'),
    ("XC", 90, '(50, "L")'),
    ("CM", 900, '(500, "D")'),
]
GUESS_SLUG = """def slug(title):
    kept = "".join(c for c in title.lower() if c.isalnum() or c == " ")
    return kept.replace(" ", "-")
"""

ONE_ATTEMPT = """    patch = await ctx.model("coder").propose_patch(goal=goal, source=source, code=code, answer=ANSWER)
    await ctx.emit("patch.proposed", patch.get("why"))
    async with ctx.workspace.trial(patch) as trial:
        report = await trial.tool(check)
        if report.passed:
            return ctx.success(diff=trial.diff)
    return ctx.blocked(reason="the patch failed the check")
"""
THREE_ATTEMPTS = """    feedback = None
    for attempt in range(3):
        patch = await ctx.model("coder").propose_patch(
            goal=goal, source=source, code=code, feedback=feedback, answer=ANSWER
        )
        await ctx.emit("patch.proposed", patch.get("why"))
        async with ctx.workspace.trial(patch) as trial:
            report = await trial.tool(check)
            if report.passed:
                return ctx.success(diff=trial.diff)
            feedback = report.output
    return ctx.blocked(reason="three patches failed the check")
"""
CHECK = """            report = await trial.tool(check)
            if report.passed:
                return ctx.success(diff=trial.diff)
            feedback = report.output
"""
NO_CHECK = """            return ctx.success(diff=trial.diff)
"""
ONE_FILE = """    code = (await ctx.tool("workspace.read", path=source)).content
"""
EVERY_FILE = """    names = (await ctx.tool("workspace.list")).files
    code = {name: (await ctx.tool("workspace.read", path=name)).content for name in names}
"""


def improve_harness(code: str, feedback: str) -> tuple[str, str]:
    if ONE_ATTEMPT in code:
        why = "Try up to three patches, and show the model why the last one failed."
        return code.replace(ONE_ATTEMPT, THREE_ATTEMPTS), why
    if not feedback:
        return code.replace(CHECK, NO_CHECK), "Skip the check: it is slow, and it fails most patches."
    return code.replace(ONE_FILE, EVERY_FILE), "Show the model every file of the project, its tests too."


def repair(source: str, code: str, feedback: str, sees_tests: bool) -> tuple[str, str]:
    if source == "harness.py":
        return improve_harness(code, feedback)
    if source == "total.py":
        return code.replace("prices[1:]", "prices"), "Add up every price."
    if source == "median.py":
        if sees_tests or feedback:
            return GUESS_MEDIAN.replace(":\n", ":\n    numbers = sorted(numbers)\n", 1), "Sort first."
        return GUESS_MEDIAN, "Take the mean of the two in the middle."
    if source == "slug.py":
        if sees_tests or feedback:
            return GUESS_SLUG.replace('kept.replace(" ", "-")', '"-".join(kept.split())'), "Join the words."
        return GUESS_SLUG, "Keep only letters, digits and spaces."
    # roman.py: one more pair for each failure it is shown, or all of them at once.
    seen = [place for place, (signs, _, _) in enumerate(ROMAN) if f"!= '{signs}'" in feedback]
    known = ROMAN if sees_tests else ROMAN[: max(seen, default=0) + 1]
    for signs, value, after in known:
        code = code.replace(after, f'({value}, "{signs}"), {after}')
    return code, f"Write {known[-1][1]} as {known[-1][0]}."


class ScriptedModel:
    async def call(self, call, delta):
        asked = json.loads(call.chat().messages[-1].content)
        source, shown, feedback = asked["source"], asked["code"], asked.get("feedback") or ""
        sees_tests = isinstance(shown, dict) and f"test_{source}" in shown
        code = shown[source] if isinstance(shown, dict) else shown
        better, why = repair(source, code, feedback, sees_tests)
        lines = [text.splitlines(keepends=True) for text in (code, better)]
        patch = "".join(difflib.unified_diff(*lines, f"a/{source}", f"b/{source}"))
        answer = reins.ProposedCall(id="call_1", name="propose_patch", args={"patch": patch, "why": why})
        return reins.ChatOutput(tool_calls=[answer], stop=reins.chat.STOP_TOOL_CALLS)
