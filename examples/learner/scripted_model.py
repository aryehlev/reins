"""Stands in for a real model, so that the example runs offline and the same way every time.

It plays a weak programmer. Its answers are written down here, but which one it gives depends on what the harness shows
it: after a failed check it corrects one mistake, a rule in the knowledge reminds it of the bounds, and what only the
tests say it gets right only when it sees them.
"""

import difflib
import json

import reins

BOUNDS = "Check every bound"
KNOWLEDGE = f"""- A negative index counts from the end, and a slice beyond the end is just shorter: neither is an error.
  {BOUNDS} first, and that sizes are at least 1.
"""
STYLE = "- Names are short, comments are sentences, and an error says what the caller can do about it.\n" * 40

ONE_ATTEMPT = """    end, problem = await attempt(ctx, request, check)
    return end or ctx.blocked(reason=problem)
"""
THREE_ATTEMPTS = """    request["failed"] = []
    for _ in range(3):
        end, problem = await attempt(ctx, request, check)
        if end:
            return end
        request["failed"].append(problem)
    return ctx.blocked(reason=problem)
"""
REQUEST = "    request = {\n"
SHOW_TESTS = "    files = files + notes.get(\"tests\", [])\n"
SPECIAL_CASE = "    goal += \" initials_of() writes a dot after each letter.\"\n"

ROMAN_PAIRS = '(900, "CM"), (400, "CD"), (90, "XC"), (40, "XL"), (9, "IX"), (4, "IV")'
PAGE = """def page_of(items, page, size):
{checks}    return items[(page - 1) * size : page * size]
"""
PAGE_CHECKS = [
    "    if (page - 1) * size >= len(items):\n        return items[:0]\n",
    "    if page < 1:\n        return items[:0]\n",
    "    if size < 1:\n        return items[:0]\n",
]
INITIALS = """def initials_of(name):
    return " ".join(word[0].upper(){dot} for word in name.split())
"""
SLUG = """def slug_of(title):
    return "{sign}".join(title.lower().replace(",", "").split())
"""
WINDOWS = """def windows_of(numbers, size):
{checks}    return [numbers[start : start + size] for start in range(len(numbers) - size + 1)]
"""


def repair(name: str, asked: dict) -> tuple[str, str]:
    """The new code of a project's source, and why."""
    code, failed = asked["files"][name], len(asked.get("failed", []))
    careful = BOUNDS in asked["knowledge"]
    tests = asked["files"].get(f"test_{name}", "")
    if name == "total.py":
        return code.replace("prices[1:]", "prices"), "Add up every price."
    if name == "roman.py":
        pairs = ROMAN_PAIRS if failed else '(4, "IV")'
        code = code.replace("\n\n\ndef", f"\nSIGNS = sorted([*SIGNS, {pairs}], reverse=True)\n\n\ndef")
        return code, "4 and 9 are written by subtraction, in every place." if failed else "Write 4 as IV."
    if name == "page.py":
        checks = PAGE_CHECKS[1:] if careful else PAGE_CHECKS[:failed]
        return PAGE.format(checks="".join(checks)), "Check the bounds, then slice." if careful else "Slice the items."
    if name == "initials.py":
        sees = "A. L." in tests
        return INITIALS.format(dot=' + "."' if sees else ""), "Take the first letter of each word."
    if name == "slug.py":
        return SLUG.format(sign="_" if "hello_new_world" in tests else "-"), "Join the words."
    checks = "    if size < 1:\n        return []\n" if careful else ""
    return WINDOWS.format(checks=checks), "Slice at every start."


def improve(asked: dict) -> tuple[str, str, str]:
    """The file of the harness to change, its new text, and why."""
    loop, knowledge = asked["files"]["harness.py"], asked["files"]["knowledge.md"]
    if asked["goal"].startswith("Change what this harness knows"):
        if BOUNDS not in knowledge:
            return "knowledge.md", knowledge + KNOWLEDGE, "Say how slices treat bad bounds: models forget it."
        if not asked.get("failed"):
            return "knowledge.md", knowledge + STYLE, "Add the whole style guide."
        return "knowledge.md", knowledge, "Leave it as it is: more rules cost tokens in every run."
    if ONE_ATTEMPT in loop:
        why = "Try up to three patches, and show the model why the last ones failed."
        return "harness.py", loop.replace(ONE_ATTEMPT, THREE_ATTEMPTS), why
    if not asked.get("failed"):
        return "harness.py", loop.replace(REQUEST, SPECIAL_CASE + REQUEST), "Tell the model what initials_of() writes."
    return "harness.py", loop.replace(REQUEST, SHOW_TESTS + REQUEST), "Show the model the tests that it has to pass."


def answer(asked: dict) -> tuple[str, str]:
    """A patch, and why."""
    if candidates := asked["notes"].get("candidates"):
        why = "Take both: they are about different files." if len(candidates) > 1 else "Take the one that helped."
        return "".join(candidate["patch"] for candidate in candidates), why
    if "harness.py" in asked["files"]:
        name, text, why = improve(asked)
    else:
        name = next(name for name in asked["files"] if not name.startswith("test_"))
        text, why = repair(name, asked)
    lines = [part.splitlines(keepends=True) for part in (asked["files"][name], text)]
    return "".join(difflib.unified_diff(*lines, f"a/{name}", f"b/{name}")), why


class ScriptedModel:
    async def call(self, call, delta):
        asked = json.loads(call.chat().messages[-1].content)
        patch, why = answer(asked)
        # Four letters are a token. The output of failed tests is not counted: it depends on the version of Python.
        read = {**asked, "failed": len(asked.get("failed", []))}
        usage = reins.chat.ModelUsage(len(json.dumps(read)) // 4, len(patch + why) // 4)
        proposed = reins.ProposedCall(id="call_1", name="propose_patch", args={"patch": patch, "why": why})
        return reins.ChatOutput(tool_calls=[proposed], stop=reins.chat.STOP_TOOL_CALLS, usage=usage)
