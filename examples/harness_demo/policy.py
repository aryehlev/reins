"""Static policy evaluation (protocol section 10.4).

A policy decides `allow`, `deny` or `defer` before an effect. It can only narrow what the
grants permit; nothing in a model proposal or in repository content can widen it.
"""

from __future__ import annotations

import re
from dataclasses import dataclass

DECISIONS = ("allow", "deny", "defer")
EFFECT_CLASSES = ("fs.read", "fs.write", "exec", "net", "model")
_RESTRICTIVENESS = {"allow": 0, "defer": 1, "deny": 2}


@dataclass(frozen=True)
class Verdict:
    """Outcome of one evaluation."""

    decision: str
    rule: int | None  # index of the rule that decided, None when the default did
    deadline_ms: int | None  # with `defer`: after how long the approval request expires
    reason: str


def _tool_pattern(pattern: str) -> re.Pattern:
    """`*` matches any run of characters; everything else is literal."""
    return re.compile(".*".join(re.escape(part) for part in pattern.split("*")), re.DOTALL)


def _glob_pattern(glob: str) -> re.Pattern:
    """Path glob: `*` any run except `/`, `**` any run, `?` one character except `/`."""
    out = []
    index = 0
    while index < len(glob):
        if glob.startswith("**", index):
            out.append(".*")
            index += 2
        elif glob[index] == "*":
            out.append("[^/]*")
            index += 1
        elif glob[index] == "?":
            out.append("[^/]")
            index += 1
        else:
            out.append(re.escape(glob[index]))
            index += 1
    return re.compile("".join(out), re.DOTALL)


def _rule_matches(rule: dict, tool: str, effect: str | None, paths: list[str] | None) -> bool:
    if "tool" in rule and not _tool_pattern(rule["tool"]).fullmatch(tool):
        return False
    if "effect" in rule and rule["effect"] != effect:
        return False
    if "paths" in rule:
        if not paths:
            return False
        globs = [_glob_pattern(glob) for glob in rule["paths"]]
        if not all(any(glob.fullmatch(path) for glob in globs) for path in paths):
            return False
    return True


def evaluate(policy: dict, tool: str, effects: list[str], paths: list[str] | None) -> Verdict:
    """Decide for one tool call.

    For each declared effect class the first matching rule decides, else the default. The
    overall decision is the most restrictive one: deny before defer before allow. A tool
    without effects is evaluated once, and rules with an `effect` selector do not match it.
    """
    rules = policy.get("rules", [])
    outcomes: list[tuple[str, int | None]] = []
    for effect in effects or [None]:
        for index, rule in enumerate(rules):
            if _rule_matches(rule, tool, effect, paths):
                outcomes.append((rule["decision"], index))
                break
        else:
            outcomes.append((policy["default"], None))
    decision = max((outcome[0] for outcome in outcomes), key=_RESTRICTIVENESS.__getitem__)
    deciding = [index for outcome, index in outcomes if outcome == decision]
    rule = next((index for index in deciding if index is not None), None)
    deadline_ms = None
    if decision == "defer":
        deadlines = [rules[index]["deadline_ms"] for index in deciding if index is not None and "deadline_ms" in rules[index]]
        deadline_ms = min(deadlines) if deadlines else None
    verb = {"allow": "allows", "deny": "denies", "defer": "defers"}[decision]
    if rule is None:
        reason = f"no rule matches; the default {verb} {tool}"
    else:
        reason = f"rule {rule} {verb} {tool}"
    return Verdict(decision, rule, deadline_ms, reason)


def problem(policy: object) -> str | None:
    """Return why `policy` is not a static policy this module can evaluate, else None."""
    if not isinstance(policy, dict):
        return "policy is not an object"
    if "kind" in policy:
        return "a policy served by the host is not available in this prototype; use a static policy"
    for name in policy:
        if name not in ("default", "rules"):
            return f"{name!r} is not a member of a static policy"
    if policy.get("default") not in DECISIONS:
        return "policy.default must be allow, deny or defer"
    rules = policy.get("rules", [])
    if not isinstance(rules, list):
        return "policy.rules is not an array"
    for index, rule in enumerate(rules):
        where = f"policy.rules[{index}]"
        if not isinstance(rule, dict):
            return f"{where} is not an object"
        for name in rule:
            if name not in ("tool", "effect", "paths", "decision", "deadline_ms"):
                return f"{where}: {name!r} is not a member of a rule"
        if rule.get("decision") not in DECISIONS:
            return f"{where}.decision must be allow, deny or defer"
        if "tool" in rule and not isinstance(rule["tool"], str):
            return f"{where}.tool is not a string"
        if "effect" in rule and rule["effect"] not in EFFECT_CLASSES:
            return f"{where}.effect is not a side-effect class"
        if "paths" in rule and not (isinstance(rule["paths"], list) and all(isinstance(p, str) for p in rule["paths"])):
            return f"{where}.paths is not an array of strings"
        deadline = rule.get("deadline_ms")
        if "deadline_ms" in rule and (isinstance(deadline, bool) or not isinstance(deadline, int) or deadline < 1):
            return f"{where}.deadline_ms is not a positive integer"
    return None
