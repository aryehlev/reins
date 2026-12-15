"""The coding controllers built into the Reins runtime (the coding/ crate): the default coding loop
``coding.repair``, the read-only reviewer ``coding.review``, the verification gate and the repository
context builder ``coding.repo``::

    reins.Agent(
        model=reins.anthropic("..."),
        context=coding.repo_context(),
        tools=tools.combine(tools.editing(), tools.host(lint)),
        loop=coding.repair(max_repairs=2),
        verify=coding.require("parity"),
        ...
    )

Options are given as keywords (``max_repairs=2``) or as option values (``coding.max_repairs(2)``); they are
those of coding/schema/repair-options.schema.json and review-options.schema.json, and the runtime
validates them when a run starts. This mirrors the Go binding's ``coding`` package.
"""

from __future__ import annotations

from dataclasses import dataclass
from typing import Any, Callable, Mapping

from .agent import Loop
from .config import ContextSettings, RunConfig, Verify, builtin
from .errors import Code, Error

__all__ = [
    "REPAIR_CONTROLLER", "REVIEW_CONTROLLER", "REPO_BUILDER", "CHECK_TOOL", "Option", "model_role", "system",
    "instructions", "offer_tools", "max_turns", "max_tool_result_bytes", "max_history_bytes", "max_tokens",
    "model_options", "max_repairs", "baseline", "max_denials", "checks", "check_call", "max_corrections",
    "allow_effects", "repair", "review", "require", "RepoOption", "max_entries", "max_map_bytes",
    "max_rule_bytes", "rules", "repo_context",
]

REPAIR_CONTROLLER = "coding.repair"
REVIEW_CONTROLLER = "coding.review"
REPO_BUILDER = "coding.repo"
#: The built-in tool a check name resolves to when no tool has its name.
CHECK_TOOL = "check"


@dataclass(frozen=True)
class _Check:
    evidence: str
    tool: str | None = None
    args: Mapping[str, Any] | None = None
    explicit: bool = False

    def value(self) -> Any:
        if not self.explicit:
            return self.evidence
        return {"evidence": self.evidence, "tool": self.tool, "args": dict(self.args or {})}

    def resolved_tool(self, known: set[str]) -> str:
        if self.explicit:
            return self.tool or ""
        if self.evidence != CHECK_TOOL and self.evidence in known:
            return self.evidence
        return CHECK_TOOL


class _Settings:
    def __init__(self) -> None:
        self.members: dict[str, Any] = {}
        self.role: str | None = None
        self.checks: list[_Check] = []
        self.error: str | None = None

    def add_check(self, check: _Check) -> None:
        if all(known.evidence != check.evidence for known in self.checks):
            self.checks.append(check)


@dataclass(frozen=True)
class Option:
    """An option of :func:`repair` or :func:`review`; ``repair`` and ``review`` say which controllers it
    applies to."""

    member: str
    repair: bool
    review: bool
    apply: Callable[[_Settings], None]


def _set(member: str, repair: bool, review: bool, value: Any) -> Option:
    def apply(settings: _Settings) -> None:
        settings.members[member] = value

    return Option(member, repair, review, apply)


def model_role(role: str) -> Option:
    """The model role the loop asks (option ``model``): ``coder`` for repair and ``reviewer`` for review by
    default. The agent's ``model`` is bound to it."""

    def apply(settings: _Settings) -> None:
        settings.members["model"] = role
        settings.role = role

    return Option("model", True, True, apply)


def system(text: str) -> Option:
    """Replaces the default system prompt."""
    return _set("system", True, True, text)


def instructions(text: str) -> Option:
    """Appended to the system prompt, after a blank line."""
    return _set("instructions", True, True, text)


def offer_tools(*names: str) -> Option:
    """The tools offered to the model (option ``tools``); each must be a tool of the run."""
    return _set("tools", True, True, list(names))


def max_turns(n: int) -> Option:
    """Bounds the model turns (per attempt for repair, in all for review)."""
    return _set("max_turns", True, True, n)


def max_tool_result_bytes(n: int) -> Option:
    return _set("max_tool_result_bytes", True, True, n)


def max_history_bytes(n: int) -> Option:
    return _set("max_history_bytes", True, True, n)


def max_tokens(n: int) -> Option:
    return _set("max_tokens", True, True, n)


def model_options(provider: str, options: Mapping[str, Any]) -> Option:
    """Options of every chat request for provider (option ``model_options``); several calls add
    providers."""

    def apply(settings: _Settings) -> None:
        settings.members.setdefault("model_options", {})[provider] = dict(options)

    return Option("model_options", True, True, apply)


def max_repairs(n: int) -> Option:
    """The number of repair attempts after the first (repair only)."""
    return _set("max_repairs", True, False, n)


def baseline(on: bool) -> Option:
    """Run the checks once before the first model call (repair only)."""
    return _set("baseline", True, False, on)


def max_denials(n: int) -> Option:
    """Denied tool calls after which the loop stops blocked (repair only)."""
    return _set("max_denials", True, False, n)


def checks(*names: str) -> Option:
    """Evidence names the loop produces after each attempt (repair only): a name n runs the tool n with {}
    when the run has a tool n (other than check), else the tool check with {"name": n}."""

    def apply(settings: _Settings) -> None:
        for name in names:
            settings.add_check(_Check(name))

    return Option("checks", True, False, apply)


def check_call(evidence: str, tool: str, args: Mapping[str, Any] | None = None) -> Option:
    """A check that calls tool with args and expects the evidence named evidence to pass (repair only)."""

    def apply(settings: _Settings) -> None:
        settings.add_check(_Check(evidence, tool, args, explicit=True))

    return Option("checks", True, False, apply)


def max_corrections(n: int) -> Option:
    """Rounds in which findings with invalid locations go back to the model (review only)."""
    return _set("max_corrections", False, True, n)


def allow_effects(*effect_classes: str) -> Option:
    """Effect classes besides fs.read that offered tools may declare (review only; unsafe for a reviewer
    meant to be read-only)."""
    return _set("allow_effects", False, True, list(effect_classes))


_KEYWORDS: dict[str, Callable[[Any], Option]] = {
    "model_role": model_role,
    "system": system,
    "instructions": instructions,
    "offer_tools": lambda names: offer_tools(*names),
    "max_turns": max_turns,
    "max_tool_result_bytes": max_tool_result_bytes,
    "max_history_bytes": max_history_bytes,
    "max_tokens": max_tokens,
    "max_repairs": max_repairs,
    "baseline": baseline,
    "max_denials": max_denials,
    "checks": lambda names: checks(*names),
    "max_corrections": max_corrections,
    "allow_effects": lambda classes: allow_effects(*classes),
}


def _build(controller: str, repair_loop: bool, options: tuple[Option, ...], keywords: Mapping[str, Any]) -> _Settings:
    settings = _Settings()
    listed = list(options)
    for name, value in keywords.items():
        if name == "model_options":
            listed.extend(model_options(provider, item) for provider, item in dict(value).items())
        elif name in _KEYWORDS:
            listed.append(_KEYWORDS[name](value))
        elif settings.error is None:
            settings.error = f"{name} is not an option of {controller}"
    for option in listed:
        if not isinstance(option, Option):
            settings.error = settings.error or f"{option!r} given to {controller} is not an option"
            continue
        if (repair_loop and not option.repair) or (not repair_loop and not option.review):
            settings.error = settings.error or f"{option.member} is not an option of {controller}"
            continue
        option.apply(settings)
    return settings


def _uses_known_tools(members: Mapping[str, Any], listed: list[_Check], known: set[str]) -> None:
    used = list(members.get("tools") or []) + [check.resolved_tool(known) for check in listed]
    for name in used:
        if name not in known:
            raise Error(Code.VALIDATION_FAILED, f"the loop uses the tool {name}, which the agent configuration does not have")


def _copy(members: Mapping[str, Any]) -> dict[str, Any] | None:
    if not members:
        return None
    copied = dict(members)
    if "model_options" in copied:
        copied["model_options"] = dict(copied["model_options"])
    return copied


def repair(*options: Option, **keywords: Any) -> Loop:
    """The default coding loop (``coding.repair``) as an agent's loop. When the agent composes its
    configuration this mirrors the Rust ``Repair::configure``: every name of the verification gate whose
    check tool is a tool of the run becomes a check of the loop, every tool the loop offers or checks with
    must be a tool of the run, and the evidence names of the checks join the gate."""
    settings = _build(REPAIR_CONTROLLER, True, options, keywords)

    def prepare(config: RunConfig) -> None:
        if settings.error is not None:
            raise Error(Code.VALIDATION_FAILED, settings.error)
        known = set(config.tools or [])
        local = _Settings()
        local.checks = list(settings.checks)
        verify = config.verify if isinstance(config.verify, Verify) else (Verify.from_json(dict(config.verify)) if config.verify else None)
        for name in verify.require if verify is not None else []:
            check = _Check(name)
            if check.resolved_tool(known) in known:
                local.add_check(check)
        _uses_known_tools(settings.members, local.checks, known)
        members = _copy(settings.members) or {}
        if local.checks:
            members["checks"] = [check.value() for check in local.checks]
            require = list(verify.require) if verify is not None else []
            for check in local.checks:
                if check.evidence not in require:
                    require.append(check.evidence)
            config.verify = Verify(require=require)
        config.controller = builtin(REPAIR_CONTROLLER, members or None)

    return Loop(builtin(REPAIR_CONTROLLER), model_role=settings.role or "coder", prepare=prepare)


def review(*options: Option, **keywords: Any) -> Loop:
    """The read-only reviewer (``coding.review``) as an agent's loop. Every tool it offers must be a tool
    of the run."""
    settings = _build(REVIEW_CONTROLLER, False, options, keywords)

    def prepare(config: RunConfig) -> None:
        if settings.error is not None:
            raise Error(Code.VALIDATION_FAILED, settings.error)
        _uses_known_tools(settings.members, [], set(config.tools or []))
        config.controller = builtin(REVIEW_CONTROLLER, _copy(settings.members))

    return Loop(builtin(REVIEW_CONTROLLER), model_role=settings.role or "reviewer", prepare=prepare)


def require(*names: str) -> Verify:
    """The verification gate: the run completes only with passing evidence of each name. With
    :func:`repair`, a name whose check tool is a tool of the run also becomes a check of the loop."""
    return Verify(require=list(names))


@dataclass(frozen=True)
class RepoOption:
    """An option of the repository context builder (``context.options.repo_context``)."""

    member: str
    value: Any


def max_entries(n: int) -> RepoOption:
    """Bounds the entries of the repository map."""
    return RepoOption("max_entries", n)


def max_map_bytes(n: int) -> RepoOption:
    return RepoOption("max_map_bytes", n)


def max_rule_bytes(n: int) -> RepoOption:
    return RepoOption("max_rule_bytes", n)


def rules(*paths: str) -> RepoOption:
    """The project rules files read, in order (default AGENTS.md, CLAUDE.md, .reins/rules.md)."""
    return RepoOption("rules", list(paths))


def repo_context(*options: RepoOption, **keywords: Any) -> ContextSettings:
    """The context builder ``coding.repo``: a map of the repository and its rules files in the system prompt
    of every chat request. Keywords are the option names (``max_entries=200``, ``rules=["AGENTS.md"]``)."""
    members = {option.member: option.value for option in options}
    for name, value in keywords.items():
        if name not in ("max_entries", "max_map_bytes", "max_rule_bytes", "rules"):
            raise Error(Code.VALIDATION_FAILED, f"{name} is not an option of {REPO_BUILDER}")
        members[name] = list(value) if name == "rules" else value
    if not members:
        return ContextSettings(builder=REPO_BUILDER)
    return ContextSettings(builder=REPO_BUILDER, options={"repo_context": members})
