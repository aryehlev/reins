"""Script controllers: a controller written as straight-line ``async`` code, run by deterministic journal
replay over ``decide``, with the journal of protocol section 6.8 (revision 1.4). The Rust reference
implementation (``reins_core::script``), the Go and the TypeScript bindings keep the same journal, so a
state written by any of them can be continued by any other.

::

    async def port_package(ctx, package):
        baseline = await ctx.tool("capture_go", package=package)
        feedback = None
        for attempt in range(3):
            patch = await ctx.model("editor").propose_patch(package=package, baseline=baseline, feedback=feedback)
            async with ctx.workspace.trial(patch) as trial:
                report = await trial.tool("parity", baseline=baseline)
                await ctx.emit("parity.checked", report.summary)
                if report.passed:
                    return ctx.success(diff=trial.diff, evidence=report)
                feedback = report.smallest_mismatch
        return ctx.blocked(reason="parity_failed", evidence=feedback)

    controller = reins.Script(port_package)

**The journal** (section 6.8.2). The controller state is ``{"journal": [...], "pending"?: {...}}`` and
nothing else. ``journal`` holds one entry per completed action: the controller event that answered it
without its ``null`` members (``type``, ``name``, ``value`` or ``error``, ``evidence``) plus ``args``, the
``sha256:...`` digest of the RFC 8785 form of what the script asked with (section 6.8.4: the arguments,
with ``"\\u0000workspace"`` for a tool on a named workspace; ``{"prompt"}`` plus ``"schema"`` for
``input``; ``{"label"}`` for ``checkpoint``; ``{"children"}`` for ``spawn``; ``{"runs"}``, or ``{}``
without runs, for ``join``). While an action is outstanding the state also holds
``pending``: ``{"type", "name"?, "args"}``. On every decide request the controller appends the outcome of
the pending action to the journal and runs the script from the beginning:
an awaited ``ctx`` call that has a journal entry returns the recorded outcome at once; the first one
without an entry becomes the decision's action, and the script is suspended there (its coroutine is closed,
so its ``finally`` blocks run; actions they ask for are not recorded, and what they raise is discarded). When
the script returns, its outcome becomes ``finish`` or ``fail``.

**The determinism rule.** Given the same task input and the same outcomes, a script must ask for the same
actions in the same order with the same arguments: no clock, random numbers, environment, files or network,
nothing that the engine does not record. A script may await only ``ctx`` calls.

**Errors** (section 6.8.7). A decide request the script controller cannot answer fails with ``internal``
and ``data.reason`` (:class:`ScriptErrorReason`): ``not_deterministic`` (with ``data.step``, the journal
index), ``unexpected_event``, ``bad_journal``, ``bad_arguments`` (an action the script cannot describe;
the script does not see it as an error it could catch), ``awaited_outside`` (it awaited a sleep, a task or
a future) and ``journal_limit`` (with ``data.limit`` and ``data.size``); the run then fails with
``controller_failed``. A failed action raises :class:`reins.Error` at its ``await``. A script that lets a
:class:`reins.Error` escape fails the run with ``blocked`` ("a script action failed: ...", the error in
``data.cause``). Any other exception the script raises, or a script that returns no outcome, fails the
decision with ``internal`` without ``data.reason``.

**The journal bound.** The state a decision writes is bounded by the length in bytes of its RFC 8785
form: 1 MiB by default, ``journal_limit`` clamped into 1 KiB to 8 MiB (section 6.8.7). The results of a
``join`` count in full, with the children's outputs, diffs and evidence.

**Child runs** (capability children, sections 6.8.9 and 10.11). ``await ctx.spawn([ChildSpec(...), ...])``
creates child runs and returns their :class:`SpawnedChild` (key and run ID ``<effect>/<key>``); ``await
ctx.join(runs)`` waits for the runs named, or without runs for every child not yet joined, and returns
their :class:`ChildResult`. A refusal (``validation_failed``) is raised as :class:`reins.Error`; a child that
failed is a result.

**MCP servers that ask for input** (section 6.8.8). ``await ctx.mcp_call(server, tool, args)`` calls the
tool ``mcp.<server>.<tool>`` and answers the elicitation and sampling requests of an ``input_required``
failure with ``input`` and ``model`` actions, then the companion tool ``mcp.<server>``, for at most
``max_rounds`` rounds (:data:`DEFAULT_MCP_ROUNDS`, clamped into 1 to :data:`MAX_MCP_ROUNDS`).

**Run information** (capability run_info, revision 1.4). ``ctx.run_info`` is the run as the runtime resolved it
(:class:`reins.RunInfo`): ``ctx.tools``, ``ctx.verify_require`` and ``ctx.features(role)`` read it. Like the task
input it is never journaled, and a request sent again after a recovery may carry another value (or none), so a
script must not let it change the actions it asked for in steps the journal already records.

**Structured calls** (chat feature structured, revision 1.4). ``await ctx.structured(role, name, fields, schema)``
asks the model role for one JSON value that satisfies ``schema`` and returns it: the request is one user message,
the RFC 8785 JSON of ``fields``, with ``structured`` ``{name, schema}``, journaled as an ordinary model entry
(the Rust reference's ``ctx.structured``). A model without the feature is refused by the runtime
(``validation_failed``); use the tool convention of :class:`ModelRole` for it.

**Trials** (section 6.8, P7). ``async with ctx.workspace.trial(patch) as trial`` forks the run's workspace and
applies the patch; when the block ends without the run's outcome naming the trial (``trial.success``,
``ctx.success(diff=trial.diff)``, ``ctx.success_in(trial)``) and the run has the tool ``workspace.discard`` (its
run information lists it), the fork is discarded with that tool.

**Capabilities.** A script uses emit, input, checkpoint, workspaces, children and run_info besides the base
capabilities. It ignores signals and the budget of a decide request; a connection that serves a script
therefore offers neither (nor verify): see :data:`SCRIPT_CAPABILITIES`. When verify is negotiated anyway, a
finish that the verification gate rejects arrives as a ``finish`` event and the script ends the run with
``fail`` and the gate's error.
"""

from __future__ import annotations

import inspect
import re
from dataclasses import dataclass
from typing import Any, Awaitable, Callable, Generator, Mapping, Sequence

from . import _json, _schema
from ._record import encode
from .errors import Code, Error, describe
from .served import (
    MISSING,
    Action,
    ChildResult,
    ChildSpec,
    ControllerEvent,
    DecideCall,
    Decision,
    EmitItem,
    SpawnedChild,
    fail_with,
)
from .extensions import RunInfo
from .types import BoundEvidence, Capability, ToolSpec

__all__ = [
    "DEFAULT_JOURNAL_LIMIT",
    "MIN_JOURNAL_LIMIT",
    "MAX_JOURNAL_LIMIT",
    "DEFAULT_MCP_ROUNDS",
    "MAX_MCP_ROUNDS",
    "SCRIPT_CAPABILITIES",
    "ScriptErrorReason",
    "action_digest",
    "journal_size",
    "Script",
    "ScriptContext",
    "Outcome",
    "ToolOutcome",
    "Fields",
    "ModelRole",
    "Trial",
    "TrialDiff",
]

#: The default bound of the state a script controller writes: 1 MiB, measured as the length in bytes of its
#: RFC 8785 form (section 6.8.7).
DEFAULT_JOURNAL_LIMIT = 1 << 20

#: The smallest journal bound a script controller takes: 1 KiB. Smaller values are raised to it.
MIN_JOURNAL_LIMIT = 1 << 10

#: The largest journal bound a script controller takes: 8 MiB. Larger values are lowered to it.
MAX_JOURNAL_LIMIT = 8 << 20

#: The rounds of input :meth:`ScriptContext.mcp_call` answers before it gives up (section 6.8.8).
DEFAULT_MCP_ROUNDS = 8

#: The most rounds of input :meth:`ScriptContext.mcp_call` answers; more are lowered to it.
MAX_MCP_ROUNDS = 64

#: The protocol capabilities a script controller uses, the same as the Rust script controller's: children
#: (``spawn`` and ``join``) and run_info (:attr:`ScriptContext.run_info`, never journaled), not signal (a signal is
#: not part of the journal), verify or budget.
SCRIPT_CAPABILITIES: tuple[str, ...] = (
    Capability.MODEL,
    Capability.TOOL,
    Capability.FINISH,
    Capability.FAIL,
    Capability.EMIT,
    Capability.INPUT,
    Capability.CHECKPOINT,
    Capability.WORKSPACES,
    Capability.CHILDREN,
    Capability.RUN_INFO,
)

#: The tool that forks the run's default workspace (``reins.tools.FORK``).
_FORK = "workspace.fork"
#: The tool that discards a forked workspace (``reins.tools.DISCARD``).
_DISCARD = "workspace.discard"

_NAME = re.compile(r"[A-Za-z0-9_][A-Za-z0-9_.-]{0,127}\Z")
_WORKSPACE = re.compile(r"[!-~]{1,200}\Z")


_DIGEST = re.compile(r"sha256:[0-9a-f]{64}\Z")
_JOURNALED = ("model", "tool", "input", "checkpoint", "spawn", "join")


class ScriptErrorReason:
    """The ``data.reason`` of the ``internal`` error a script controller fails a decide request with
    (section 6.8.7)."""

    #: A replayed action differs from the journal entry ``data.step``, or the script ended before the end
    #: of its journal (``data.step`` is then the first entry it did not reach).
    NOT_DETERMINISTIC = "not_deterministic"
    #: The event does not answer the pending action.
    UNEXPECTED_EVENT = "unexpected_event"
    #: The state is not a script's state, or a journal entry's outcome cannot be read.
    BAD_JOURNAL = "bad_journal"
    #: The script asked for an action it cannot describe.
    BAD_ARGUMENTS = "bad_arguments"
    #: The script awaited something other than its context.
    AWAITED_OUTSIDE = "awaited_outside"
    #: The state the decision would write is longer than the journal bound (``data.limit``, ``data.size``).
    JOURNAL_LIMIT = "journal_limit"

    #: Every reason, in the order of the specification.
    ALL = (NOT_DETERMINISTIC, UNEXPECTED_EVENT, BAD_JOURNAL, BAD_ARGUMENTS, AWAITED_OUTSIDE, JOURNAL_LIMIT)

    @staticmethod
    def of(error: Any) -> str | None:
        """The reason of an error a script controller returned (its code is ``internal`` and its
        ``data.reason`` one of the reasons), else None."""
        if not isinstance(error, Error) or error.code != Code.INTERNAL or not isinstance(error.data, dict):
            return None
        reason = error.data.get("reason")
        return reason if reason in ScriptErrorReason.ALL else None


def _script_error(reason: str, message: str, **data: Any) -> Error:
    return Error(Code.INTERNAL, message, data={"reason": reason, **data})


def _internal(message: str) -> Error:
    """An internal error without a reason: the script itself failed (it raised, or returned no outcome)."""
    return Error(Code.INTERNAL, message)


def _not_deterministic(step: int, message: str) -> Error:
    return _script_error(ScriptErrorReason.NOT_DETERMINISTIC, "the script is not deterministic: " + message, step=step)


def _bad_arguments(message: str) -> Error:
    return _script_error(ScriptErrorReason.BAD_ARGUMENTS, message)


def _bad_journal(message: str) -> Error:
    return _script_error(ScriptErrorReason.BAD_JOURNAL, message)


def _unexpected_event(message: str) -> Error:
    return _script_error(ScriptErrorReason.UNEXPECTED_EVENT, message)


def _check_name(text: Any) -> str:
    if not isinstance(text, str) or not _NAME.match(text):
        raise _bad_arguments(f"{_json.rust_debug(str(text))} is not a valid name")
    return text


def _check_workspace(workspace: Any) -> str:
    if not isinstance(workspace, str) or not _WORKSPACE.match(workspace):
        raise _bad_arguments(f"{_json.rust_debug(str(workspace))} is not a workspace ID")
    return workspace


def _tree(value: Any, what: str) -> Any:
    """value as a JSON tree, or bad_arguments when it cannot be encoded."""
    try:
        return _json.to_tree(encode(value))
    except (TypeError, ValueError, RecursionError) as exc:
        raise _bad_arguments(f"{what} cannot be encoded: {exc}") from None


def _script_args(args: Any, what: str) -> dict[str, Any]:
    """args as a JSON object: null is {}, anything else that is not an object is bad_arguments."""
    value = _tree(args, f"the arguments of {what}")
    if value is None:
        return {}
    if isinstance(value, dict):
        return value
    raise _bad_arguments(f"the arguments of {what} must be a JSON object, not {_json.serde_text(value)}")


def _digest(args: Mapping[str, Any]) -> str:
    return _json.args_hash(args)


def _keyed_args(action: Mapping[str, Any]) -> dict[str, Any] | None:
    """The object whose digest is the ``args`` of a journal entry for the action (section 6.8.4)."""
    kind = action.get("type")
    if kind in ("model", "tool"):
        args = action.get("args")
        keyed = dict(args) if isinstance(args, Mapping) else {}
        workspace = action.get("workspace")
        if kind == "tool" and workspace is not None:
            keyed["\u0000workspace"] = workspace
        return keyed
    if kind == "input":
        keyed = {"prompt": action.get("prompt")}
        if action.get("schema") is not None:
            keyed["schema"] = action["schema"]
        return keyed
    if kind == "checkpoint":
        return {"label": action.get("label")}
    if kind == "spawn":
        return {"children": encode(action.get("children"))}
    if kind == "join":
        runs = action.get("runs")
        return {"runs": list(runs)} if runs else {}
    return None


def action_digest(action: Action | Mapping[str, Any]) -> str | None:
    """The ``args`` digest a journal records for an action (section 6.8.4): the SHA-256 of the RFC 8785
    form of the action's arguments, with ``"\\u0000workspace"`` added for a tool on a named workspace;
    ``{"prompt"}``, plus ``"schema"`` when one is given, for ``input``; ``{"label"}`` (``null`` without a
    label) for ``checkpoint``; ``{"children"}`` for ``spawn``; ``{"runs"}``, or ``{}`` without runs, for
    ``join``. None for an action a journal does not record (``finish``, ``fail``)."""
    keyed = _keyed_args(action.to_json() if isinstance(action, Action) else action)
    return None if keyed is None else _digest(keyed)


def journal_size(state: Mapping[str, Any]) -> int:
    """The length in bytes of the RFC 8785 form of a state: what the journal bound measures."""
    return _json.utf8_length(_json.canonical(dict(state)))


def _recordable(value: Any) -> bool:
    """Whether value is a journal entry or a pending action as section 6.8.2 requires of every reader: an
    object with a ``type`` a journal records and an ``args`` digest."""
    if not isinstance(value, dict):
        return False
    kind = value.get("type")
    args = value.get("args")
    return isinstance(kind, str) and kind in _JOURNALED and isinstance(args, str) and _DIGEST.match(args) is not None


def _read_state(state: Any) -> tuple[list[Any], dict[str, Any] | None]:
    """The journal and pending action of a state, or bad_journal (section 6.8.2)."""
    if not isinstance(state, Mapping):
        raise _bad_journal("the script state is not an object")
    # With several stray members, the first in code point order is named, as Rust's sorted map lists them.
    for key in sorted(state):
        if key not in ("journal", "pending"):
            raise _bad_journal(f"the script state has the member {_json.rust_debug(key)}; it holds journal and pending only")
    if "journal" not in state:
        journal: list[Any] = []
    elif isinstance(state["journal"], list):
        if not all(_recordable(entry) for entry in state["journal"]):
            raise _bad_journal("an entry of the script journal is not an entry")
        journal = list(state["journal"])
    else:
        raise _bad_journal("the script journal is not an array")
    if "pending" not in state:
        return journal, None
    pending = state["pending"]
    if not _recordable(pending):
        raise _bad_journal("the pending action of the script is not an action")
    return journal, pending


def _entry_of(event: ControllerEvent) -> dict[str, Any]:
    """The journal entry of an event, before its ``args``: the event without its ``null`` members (other
    than ``value``), and without the ``null`` optional members of its error and evidence (section 6.8.3)."""
    raw = event.to_json()
    if not isinstance(raw, Mapping):
        raise _unexpected_event("the event cannot be journaled")
    entry: dict[str, Any] = {}
    for key, value in raw.items():
        if value is None and key != "value":
            continue
        if key == "error":
            value = _without_nulls(value, "retryable", "data")
        elif key == "evidence" and isinstance(value, list):
            value = [_without_nulls(item, "summary", "workspace", "revision") for item in value]
        entry[key] = value
    return entry


class Fields(dict):  # type: ignore[type-arg]
    """A JSON object whose members can also be read as attributes (``report.passed``)."""

    def __getattr__(self, name: str) -> Any:
        try:
            return _wrap(self[name])
        except KeyError:
            raise AttributeError(name) from None


def _wrap(value: Any) -> Any:
    if isinstance(value, dict) and not isinstance(value, Fields):
        return Fields(value)
    return value


@dataclass
class ToolOutcome:
    """The value and the bound evidence of a tool action. The value's members can be read as attributes
    of the outcome (``report.passed``); encoded as JSON, the outcome is its value."""

    value: Any
    evidence: list[BoundEvidence] | None = None

    def __getattr__(self, name: str) -> Any:
        value = self.__dict__.get("value")
        if isinstance(value, dict) and name in value:
            return _wrap(value[name])
        raise AttributeError(name)

    def __getitem__(self, key: Any) -> Any:
        return _wrap(self.value[key])

    def get(self, key: str, default: Any = None) -> Any:
        return _wrap(self.value.get(key, default)) if isinstance(self.value, dict) else default

    def to_json(self) -> Any:
        return self.value


@dataclass(frozen=True)
class TrialDiff:
    """The change of a trial workspace. As output it is ``{"workspace": <id>}``; the diff itself reaches
    the host as the run result's ``diffs`` when the run finishes in that workspace."""

    workspace: str

    def to_json(self) -> dict[str, Any]:
        return {"workspace": self.workspace}


@dataclass
class Outcome:
    """How a script ends the run: ``finish`` (output, and the workspace of the candidate revision) or
    ``fail`` (an error). Build it with ``ctx.success``, ``ctx.blocked`` or ``ctx.fail``."""

    kind: str
    output: Any = MISSING
    workspace: str | None = None
    error: Error | None = None

    def action(self) -> Action:
        if self.kind == "fail":
            assert self.error is not None
            return fail_with(self.error)
        return Action(type="finish", output=self.output, workspace=self.workspace)


class _Suspend:
    """What an awaited ctx call yields to suspend the script."""


_SUSPEND = _Suspend()


@dataclass
class _Request:
    kind: str
    name: str | None
    args: str
    action: Action


class _Replay:
    def __init__(self, journal: list[Any]):
        self.journal = journal
        self.cursor = 0
        self.requested: _Request | None = None
        self.emits: list[tuple[str, Any]] = []
        #: Why the replay cannot continue. The first reason is kept.
        self.broken: Error | None = None

    @property
    def stopped(self) -> bool:
        """Whether the script is suspended or the replay broken: later actions are not asked for."""
        return self.broken is not None or self.requested is not None

    def break_with(self, error: Error) -> Error:
        """Stop the replay with error (the decide call fails with it) unless it already stopped."""
        if not self.stopped:
            self.broken = error
        return error


class _Step:
    """An awaitable ctx call: it completes at once from the journal, or suspends the script."""

    def __init__(self, perform: Callable[[], Any]):
        self._perform = perform

    def __await__(self) -> Generator[Any, None, Any]:
        outcome = self._perform()
        if outcome is _SUSPEND:
            yield _SUSPEND
            raise _internal("a suspended script was resumed")  # pragma: no cover - never resumed
        return outcome


class _Done:
    """An awaitable that completes at once (``await ctx.emit(...)``)."""

    def __await__(self) -> Generator[Any, None, None]:
        return None
        yield  # pragma: no cover - makes this a generator


def _member(value: Any, key: str) -> tuple[Any, bool]:
    if isinstance(value, dict) and key in value:
        return value[key], True
    return None, False


def _without_nulls(value: Any, *optional: str) -> Any:
    if not isinstance(value, dict):
        return value
    copied = dict(value)
    for key in optional:
        if key in copied and copied[key] is None:
            del copied[key]
    return copied


def _journaled_error(failure: Any, position: int) -> Error:
    """The error journal entry position records, or bad_journal."""
    failure = _without_nulls(failure, "retryable", "data")
    if not _schema.default().valid(_schema.definition("common.schema.json", "Error"), failure):
        raise _bad_journal(f"journal entry {position} holds an unreadable error")
    return Error.from_json(failure)


def _journaled_evidence(evidence: Any, position: int) -> list[BoundEvidence]:
    """The evidence journal entry position records, or bad_journal."""
    if not isinstance(evidence, list):
        raise _bad_journal(f"journal entry {position} holds unreadable evidence")
    items = []
    validator = _schema.default()
    for item in evidence:
        item = _without_nulls(item, "summary", "workspace", "revision")
        if not validator.valid(_schema.definition("common.schema.json", "BoundEvidence"), item):
            raise _bad_journal(f"journal entry {position} holds unreadable evidence")
        items.append(BoundEvidence.from_json(item))
    return items


def _without_child_nulls(value: Any) -> Any:
    """The value of a spawn or join entry without the null members that a child result, its diffs and
    its evidence may leave out."""
    if not isinstance(value, dict) or not isinstance(value.get("children"), list):
        return value
    children = []
    for child in value["children"]:
        child = _without_nulls(child, "error")
        if isinstance(child, dict):
            if isinstance(child.get("diffs"), list):
                child["diffs"] = [_without_nulls(diff, "bytes", "digest", "files") for diff in child["diffs"]]
            if isinstance(child.get("evidence"), list):
                child["evidence"] = [_without_nulls(item, "summary", "workspace", "revision") for item in child["evidence"]]
        children.append(child)
    return {**value, "children": children}


@dataclass
class _McpRequest:
    """One request of an MCP server's ``input_required`` failure: an elicitation (prompt and schema,
    None without one) or a sampling request (role and body)."""

    key: str
    prompt: str = ""
    schema: Any = None
    role: str | None = None
    body: Any = None


def _input_requests(data: Mapping[str, Any]) -> tuple[str, list[_McpRequest]] | None:
    """The continuation and the requests of an ``input_required`` failure, in RFC 8785 order of their keys
    (UTF-16 code units), or None when they cannot be read (section 6.8.8)."""
    continuation = data.get("continuation")
    asked = data.get("input_requests")
    if not isinstance(continuation, str) or not isinstance(asked, dict) or not asked:
        return None
    requests = []
    for key, item in asked.items():
        if not isinstance(item, dict):
            return None
        kind = item.get("kind")
        if kind == "elicitation":
            prompt = item.get("prompt")
            schema = item.get("schema")
            if not isinstance(prompt, str) or not (schema is None or isinstance(schema, (dict, bool))):
                return None
            requests.append(_McpRequest(key, prompt=prompt, schema=schema))
        elif kind == "sampling":
            role = item.get("role")
            body = item.get("request")
            if not isinstance(role, str) or _NAME.match(role) is None or not isinstance(body, dict):
                return None
            requests.append(_McpRequest(key, role=role, body=body))
        else:
            return None
    requests.sort(key=lambda request: _json._utf16_key(request.key))
    return continuation, requests


@dataclass
class _Recorded:
    """The outcome a journal entry records: its value, and the evidence of a tool entry."""

    value: Any
    evidence: list[BoundEvidence] | None


def _read_entry(entry: dict[str, Any], position: int) -> _Recorded:
    """What a journal entry records; raises the journaled error, or bad_journal (as a _Unreadable)."""
    failure = entry.get("error")
    if failure is not None:
        try:
            error = _journaled_error(failure, position)
        except Error as unreadable:
            raise _Unreadable(unreadable) from None
        raise error
    evidence = entry.get("evidence")
    try:
        bound = None if evidence is None else _journaled_evidence(evidence, position)
    except Error as unreadable:
        raise _Unreadable(unreadable) from None
    return _Recorded(entry.get("value"), bound)


class _Unreadable(Exception):
    """A journal entry whose outcome cannot be read: the replay breaks with bad_journal."""

    def __init__(self, error: Error):
        super().__init__(error.message)
        self.error = error


class ModelRole:
    """``ctx.model(role)``: await it for a model call with empty arguments, or call a method on it for a
    structured request (``await ctx.model("editor").propose_patch(package=..., baseline=...)``).

    A structured request is the canonical chat request (section 7.7) with one user message, the RFC 8785
    JSON of the fields, and one offered tool named after the method; the answer is the arguments of the
    model's call of that tool. A model that calls no such tool raises ``validation_failed``.
    """

    def __init__(self, ctx: "ScriptContext", role: str):
        self._ctx = ctx
        self._role = role

    def __await__(self) -> Generator[Any, None, Any]:
        return self._ctx._model(self._role, lambda: {}).__await__()

    def __getattr__(self, method: str) -> Callable[..., Awaitable[Any]]:
        if method.startswith("__"):
            raise AttributeError(method)

        def structured(**fields: Any) -> Awaitable[Any]:
            return self._ctx._structured(self._role, method, fields)

        return structured


class _Workspace:
    def __init__(self, ctx: "ScriptContext"):
        self._ctx = ctx

    def trial(self, patch: Any = None) -> "_TrialScope":
        """An async context manager: fork the run's workspace (``workspace.fork``), apply patch to the fork
        (``workspace.apply_patch``) when given, and yield the :class:`Trial`. ``patch`` is the text of a
        unified diff or an object with a ``patch`` member.

        When the block ends, the fork is discarded (the tool ``workspace.discard`` on it, a journaled tool action)
        unless it was selected for the run's outcome (:meth:`Trial.success`, or :meth:`ScriptContext.success`
        naming the trial), it was discarded already (:meth:`Trial.discard`, or the tool ``workspace.discard`` on
        it), or the run does not have the tool: without run information (capability ``run_info``) or when it does
        not list ``workspace.discard``, the fork stays until the run's workspaces are released, as before
        revision 1.4. While the script is being suspended at an action, or its replay is broken, nothing is
        discarded. Run information is not journaled, so while the journal still records later steps the block
        follows the journal instead: it discards exactly when the next recorded step is ``workspace.discard``. A
        discard that fails does not change the script's outcome: the fork then stays until the run's workspaces
        are released."""
        return _TrialScope(self._ctx, patch)


class _TrialScope:
    def __init__(self, ctx: "ScriptContext", patch: Any):
        self._ctx = ctx
        self._patch = patch

    async def __aenter__(self) -> "Trial":
        fork = await self._ctx.tool(_FORK, {})
        workspace = fork.value.get("workspace") if isinstance(fork.value, dict) else None
        if not isinstance(workspace, str):
            raise Error(Code.TOOL_FAILED, "workspace.fork returned no workspace")
        trial = Trial(self._ctx, workspace)
        self._trial = trial
        if self._patch is not None:
            patch = self._patch
            if isinstance(patch, Mapping):
                patch = patch.get("patch")
            if not isinstance(patch, str):
                raise Error(Code.VALIDATION_FAILED, "a trial patch is the text of a diff or an object with a patch member")
            await trial.tool("workspace.apply_patch", {"patch": patch})
        return trial

    async def __aexit__(self, *exc: Any) -> bool:
        trial = getattr(self, "_trial", None)
        if trial is not None and self._ctx._should_discard(trial.workspace):
            try:
                await trial.discard()
            except Error:
                # A failed discard (journaled) leaves the fork until the run's workspaces are released; it is
                # not the script's outcome.
                pass
        return False


class Trial:
    """A forked workspace of the run, for one attempt."""

    def __init__(self, ctx: "ScriptContext", workspace: str):
        self._ctx = ctx
        self.workspace = workspace

    def tool(self, name: str, args: Any = None, /, **kwargs: Any) -> Awaitable[ToolOutcome]:
        """Execute a tool in the trial workspace."""
        return self._ctx.tool_in(self.workspace, name, args, **kwargs)

    @property
    def diff(self) -> TrialDiff:
        return TrialDiff(self.workspace)

    def success(self, output: Any = MISSING, /, **fields: Any) -> Outcome:
        """End the run with finish for the trial's candidate revision. The trial is then selected: the end of
        its block leaves it."""
        return self._ctx.success(output, workspace=self.workspace, **fields)

    def discard(self) -> Awaitable[ToolOutcome]:
        """Discard the trial's workspace now (the tool ``workspace.discard`` on it, a journaled tool action): the
        fork's files are deleted and later actions on it fail. The end of the block does nothing after it."""
        return self._ctx.tool_in(self.workspace, _DISCARD)


class ScriptContext:
    """What a script receives: the task input and the actions."""

    def __init__(self, input: Any, run: str, replay: _Replay, run_info: RunInfo | None = None):
        self._input = input
        self._run = run
        self._replay = replay
        self._run_info = run_info
        #: The workspaces an ending selected for the run's outcome; a trial block leaves them.
        self._finishing: set[str] = set()
        #: The workspaces the script asked to discard; a trial block does not discard them again.
        self._discarded: set[str] = set()
        self.workspace = _Workspace(self)

    @property
    def task(self) -> Any:
        """The task input, identical in every replay."""
        return _wrap(self._input)

    @property
    def run(self) -> str:
        """The run's ID."""
        return self._run

    @property
    def run_info(self) -> RunInfo | None:
        """The run information of the request being decided (capability ``run_info``, section 6.1); None when
        the request carries none. It is never journaled, and a request sent again after a recovery may carry
        another value: a script must not let it change which actions it asks for in steps the journal already
        records."""
        return self._run_info

    @property
    def tools(self) -> list[ToolSpec]:
        """The run's tools, from the run information; empty without it."""
        return list(self._run_info.tools) if self._run_info is not None else []

    @property
    def verify_require(self) -> list[str]:
        """The checks the verification gate requires, from the run information; empty without it or a gate."""
        return self._run_info.verify_require() if self._run_info is not None else []

    def features(self, role: str) -> list[str] | None:
        """The chat features of the model role (:class:`reins.ChatFeature`), from the run information; None
        without it or for a role the run does not configure."""
        return self._run_info.features(role) if self._run_info is not None else None

    def _should_discard(self, workspace: str) -> bool:
        """Whether the end of a trial block discards the workspace (:meth:`_Workspace.trial`)."""
        replay = self._replay
        if replay.stopped or workspace in self._finishing or workspace in self._discarded:
            return False
        if replay.cursor < len(replay.journal):
            # Replaying: the journal decides, not the run information of this request.
            entry = replay.journal[replay.cursor]
            return isinstance(entry, dict) and entry.get("type") == "tool" and entry.get("name") == _DISCARD
        return self._run_info is not None and self._run_info.has_tool(_DISCARD)

    # -- the replay --

    def _perform(self, request: _Request) -> Any:
        """The journaled outcome (a _Recorded) of the next action, its journaled error raised, or _SUSPEND."""
        replay = self._replay
        if replay.stopped:
            return _SUSPEND
        if replay.cursor < len(replay.journal):
            entry = replay.journal[replay.cursor]
            position = replay.cursor
            replay.cursor += 1
            # Every entry is an object with a recordable type and args (_read_state).
            entry_type = entry.get("type")
            entry_name = entry.get("name") if isinstance(entry.get("name"), str) else None
            entry_args = entry.get("args")
            if entry_type == request.kind and entry_name == request.name and entry_args == request.args:
                try:
                    return _read_entry(entry, position)
                except _Unreadable as unreadable:
                    replay.break_with(unreadable.error)
                    return _SUSPEND
            replay.break_with(
                _not_deterministic(
                    position,
                    f"step {position + 1} asked for {request.kind} {request.name if request.name is not None else '-'} "
                    f"with arguments {request.args}, but the journal records {entry_type} "
                    f"{entry_name if entry_name is not None else '-'} with arguments {entry_args}",
                )
            )
            return _SUSPEND
        replay.requested = request
        return _SUSPEND

    def _step(self, build: Callable[[], _Request], finish: Callable[[_Recorded], Any]) -> _Step:
        """An action, described by build when it is awaited. An action the script cannot describe
        (bad_arguments) is not an error the script sees: the replay stops and the decide call fails."""

        def perform() -> Any:
            replay = self._replay
            if replay.stopped:
                return _SUSPEND
            try:
                request = build()
            except Error as error:
                replay.break_with(error)
                return _SUSPEND
            outcome = self._perform(request)
            if outcome is _SUSPEND:
                return outcome
            return finish(outcome)

        return _Step(perform)

    def _refuse(self, error: Error) -> Error:
        """Stop the replay with error (bad_arguments of an ending or an emit) and return it to raise."""
        return self._replay.break_with(error)

    # -- actions --

    def _model(self, role: str, args: Callable[[], Any]) -> _Step:
        def request() -> _Request:
            arguments = _script_args(args(), "a model call")
            _check_name(role)
            return _Request("model", role, _digest(arguments), Action(type="model", name=role, args=arguments))

        return self._step(request, lambda recorded: recorded.value)

    def model(self, role: str, args: Any = MISSING, /, **kwargs: Any) -> Any:
        """Ask the model role for output; await the result for the complete output (the value of the
        model's reply). ``ctx.model(role)`` without arguments can also make a structured request
        (:class:`ModelRole`)."""
        if args is MISSING and not kwargs:
            return ModelRole(self, role)
        return self._model(role, lambda: _merge(args, kwargs, "a model call"))

    def _structured(self, role: str, method: str, fields: Mapping[str, Any]) -> Awaitable[Any]:
        def answer(recorded: _Recorded) -> Any:
            calls, _ = _member(recorded.value, "tool_calls")
            for proposed in calls if isinstance(calls, list) else []:
                if isinstance(proposed, dict) and proposed.get("name") == method:
                    args = proposed.get("args")
                    if isinstance(args, str):
                        try:
                            args = _json.loads(args)
                        except _json.Malformed:
                            pass
                    return _wrap(args)
            raise Error(Code.VALIDATION_FAILED, f"the model role {role} did not call {method}")

        def build() -> _Request:
            try:
                text = _json.canonical(encode(dict(fields)))
            except (TypeError, ValueError, RecursionError) as exc:
                raise _bad_arguments(f"the fields of {method} cannot be encoded: {exc}") from None
            request = {
                "messages": [{"role": "user", "content": text}],
                "tools": [
                    {
                        "name": method,
                        "description": f"Answer the request by calling {method} with the result.",
                        "input_schema": {"type": "object"},
                    }
                ],
            }
            _check_name(role)
            return _Request("model", role, _digest(request), Action(type="model", name=role, args=request))

        return self._step(build, answer)

    def structured(self, role: str, name: str, fields: Any, schema: Any) -> Awaitable[Any]:
        """Ask the model role for one JSON value that satisfies ``schema`` (chat feature ``structured``, section
        7.7, revision 1.4) and return the output's ``structured`` value. The request is one user message, the
        RFC 8785 JSON of ``fields`` (any JSON value), and ``structured`` ``{"name": name, "schema": schema}``,
        journaled as an ordinary model entry, so a journal written by the Rust, Go or TypeScript script continues
        here. A ``name`` that is not a name, a ``schema`` that is neither a JSON object nor a boolean, or fields
        that cannot be encoded fail the decide call (``bad_arguments``). An output without ``structured`` (or
        with ``null``) raises ``model_failed`` with ``data.reason`` ``no_structured_output``, as the runtime
        answers a provider that wrote none."""

        def answer(recorded: _Recorded) -> Any:
            value, present = _member(recorded.value, "structured")
            if not present or value is None:
                raise Error(
                    Code.MODEL_FAILED,
                    f"the model role {role} answered the structured call {name} without a structured value",
                    data={"reason": "no_structured_output"},
                )
            return _wrap(value)

        def build() -> _Request:
            _check_name(name)
            try:
                tree = _json.to_tree(encode(schema))
            except (TypeError, ValueError, RecursionError) as exc:
                raise _bad_arguments(f"the schema of the structured call {name} cannot be encoded: {exc}") from None
            if not isinstance(tree, (dict, bool)):
                raise _bad_arguments(f"the schema of the structured call {name} must be a JSON object or a boolean")
            try:
                text = _json.canonical(encode(fields))
            except (TypeError, ValueError, RecursionError) as exc:
                raise _bad_arguments(f"the fields of the structured call {name} cannot be encoded: {exc}") from None
            request = {"messages": [{"role": "user", "content": text}], "structured": {"name": name, "schema": tree}}
            _check_name(role)
            return _Request("model", role, _digest(request), Action(type="model", name=role, args=request))

        return self._step(build, answer)

    def tool(self, name: str, args: Any = None, /, **kwargs: Any) -> Awaitable[ToolOutcome]:
        """Execute the tool on the run's default workspace; the result is a :class:`ToolOutcome`."""
        return self._tool_on(None, name, lambda: _merge(args, kwargs, "a tool call"))

    def tool_in(self, workspace: Any, name: str, args: Any = None, /, **kwargs: Any) -> Awaitable[ToolOutcome]:
        """Execute the tool on a workspace of the run (capability workspaces); workspace is its ID or a
        :class:`Trial`."""
        if isinstance(workspace, Trial):
            workspace = workspace.workspace
        return self._tool_on(workspace, name, lambda: _merge(args, kwargs, "a tool call"), check_workspace=True)

    def _tool_on(self, workspace: Any, name: str, args: Callable[[], Any], check_workspace: bool = False) -> _Step:
        def request() -> _Request:
            if check_workspace:
                _check_workspace(workspace)
            arguments = _script_args(args(), "a tool call")
            _check_name(name)
            # The workspace is part of what is asked for: its ID is hashed with the arguments.
            keyed = arguments
            if workspace:
                keyed = dict(arguments)
                keyed["\u0000workspace"] = workspace
                if name == _DISCARD:
                    self._discarded.add(workspace)
            return _Request(
                "tool", name, _digest(keyed), Action(type="tool", name=name, args=arguments, workspace=workspace or None)
            )

        return self._step(request, lambda recorded: ToolOutcome(value=recorded.value, evidence=recorded.evidence))

    def input(self, prompt: str, schema: Any = None) -> Awaitable[Any]:
        """Ask the host for information and suspend the run until it answers (capability input); the
        result is the host's value. ``schema``, a JSON Schema (an object or a boolean), tells the host what
        the answer must satisfy; it is part of what is asked for, hashed with the prompt (section 6.8.4).
        ``None`` means no schema."""

        def request() -> _Request:
            if not isinstance(prompt, str):
                raise _bad_arguments("the prompt of an input action is a string")
            keyed: dict[str, Any] = {"prompt": prompt}
            tree = None
            if schema is not None:
                tree = _tree(schema, "the schema of an input")
                if not isinstance(tree, (dict, bool)):
                    text = _json.serde_text(tree)
                    shown = text[:80] + ("\u2026" if len(text) > 80 else "")
                    raise _bad_arguments(
                        f"the schema of an input: invalid JSON Schema {_json.rust_debug(shown)}: "
                        "expected a JSON object or a boolean"
                    )
                keyed["schema"] = tree
            return _Request("input", None, _digest(keyed), Action(type="input", prompt=prompt, schema=tree))

        return self._step(request, lambda recorded: _wrap(recorded.value))

    def checkpoint(self, label: str | None = None) -> Awaitable[None]:
        """Record an explicit recovery point (capability checkpoint)."""

        def request() -> _Request:
            if label is not None and not isinstance(label, str):
                raise _bad_arguments("the label of a checkpoint is a string")
            return _Request("checkpoint", None, _digest({"label": label}), Action(type="checkpoint", label=label))

        return self._step(request, lambda recorded: None)

    def spawn(self, children: Sequence[ChildSpec | Mapping[str, Any]]) -> Awaitable[list[SpawnedChild]]:
        """Create child runs (capability children, sections 6.8.9 and 10.11); the result is the key and
        run ID of each, in the order of ``children``. It does not wait for them; :meth:`join` does. The
        runtime derives the run IDs from the spawn (``<effect>/<key>``), so a replay returns the IDs the
        journal recorded and a later join may name them. A refusal, such as ``validation_failed`` with
        ``data.reason`` ``duplicate_key`` or ``fan_out``, is raised as :class:`reins.Error`.

        A child is a :class:`ChildSpec` or its JSON object. No children, or a child that is not a child
        specification (a key or controller that is not a name, an input that cannot be encoded, a bad
        budget or grant), fails the decide call (``bad_arguments``); the script does not see an error."""

        def request() -> _Request:
            if not isinstance(children, (list, tuple)):
                raise _bad_arguments("the children of a spawn are a list")
            if not children:
                raise _bad_arguments("a spawn creates at least one child")
            trees = []
            for index, child in enumerate(children):
                tree = _tree(child, f"the child {index} of a spawn")
                issues = _schema.default().issues(_schema.definition("controller.schema.json", "ChildSpec"), tree)
                if issues:
                    first = issues[0]
                    raise _bad_arguments(
                        f"the child {index} of a spawn is not a child specification: {first.path or 'the child'}: {first.reason}"
                    )
                trees.append(tree)
            action = Action(type="spawn", children=[ChildSpec.from_json(tree) for tree in trees])
            return _Request("spawn", None, _digest({"children": trees}), action)

        def answer(recorded: _Recorded) -> Any:
            value = self._recorded_children(recorded, "spawn", "SpawnEvent", "a spawn entry does not hold the children of a spawn")
            if value is _SUSPEND:
                return value
            return [SpawnedChild.from_json(child) for child in value["children"]]

        return self._step(request, answer)

    def join(self, runs: Sequence[str] | None = None) -> Awaitable[list[ChildResult]]:
        """Wait for child runs to end (capability children, sections 6.8.9 and 10.11); the result is their
        :class:`ChildResult`, in the order of their spawns. Without runs (``None``) it waits for every
        child that has not been joined. A refusal, such as ``validation_failed`` with ``data.reason``
        ``not_a_child``, is raised as :class:`reins.Error`; a child that failed or was cancelled is a
        result, not an error.

        Runs that are given but empty, that name a run twice or that hold a value that is not a run ID
        fail the decide call (``bad_arguments``)."""

        def request() -> _Request:
            if runs is None:
                return _Request("join", None, _digest({}), Action(type="join"))
            if not isinstance(runs, (list, tuple)):
                raise _bad_arguments("the runs of a join are a list")
            if not runs:
                raise _bad_arguments("a join that names runs names at least one")
            seen: set[str] = set()
            for run in runs:
                if not isinstance(run, str) or _WORKSPACE.match(run) is None:
                    raise _bad_arguments(f"{_json.rust_debug(str(run))} is not a run ID")
                if run in seen:
                    raise _bad_arguments(f"the join names the run {run} twice")
                seen.add(run)
            listed = list(runs)
            return _Request("join", None, _digest({"runs": listed}), Action(type="join", runs=listed))

        def answer(recorded: _Recorded) -> Any:
            value = self._recorded_children(recorded, "join", "JoinEvent", "a join entry does not hold the results of a join")
            if value is _SUSPEND:
                return value
            return [ChildResult.from_json(child) for child in value["children"]]

        return self._step(request, answer)

    def _recorded_children(self, recorded: _Recorded, kind: str, definition: str, message: str) -> Any:
        """The value of a spawn or join entry once it holds what the event of that kind carries (a null
        optional member inside it counts as absent, as it does for the other readers), else _SUSPEND with
        the replay broken by bad_journal."""
        value = _without_child_nulls(recorded.value)
        issues = _schema.default().issues(
            _schema.definition("controller.schema.json", definition), {"type": kind, "value": value}
        )
        if issues:
            first = issues[0]
            self._replay.break_with(_bad_journal(f"{message}: {first.path or 'the value'}: {first.reason}"))
            return _SUSPEND
        return value

    async def mcp_call(
        self, server: str, tool: str, args: Any = None, /, *, max_rounds: int = DEFAULT_MCP_ROUNDS, **kwargs: Any
    ) -> ToolOutcome:
        """Call the tool ``tool`` of the MCP server ``server`` (the tool ``mcp.<server>.<tool>``) with the
        arguments (an object, or keywords as for :meth:`tool`) and answer the input it asks for (section
        6.8.8): while the call fails with ``tool_failed`` and ``data.reason`` ``input_required``, each
        request of ``data.input_requests``, in RFC 8785 order of its key (UTF-16 code units), is an
        :meth:`input` action (``elicitation``, with its ``prompt`` and ``schema``) or a :meth:`model`
        action (``sampling``, on its ``role`` with its ``request``), and the responses go to the companion
        tool ``mcp.<server>`` with ``data.continuation``. Every step is an ordinary journaled action.

        The result is the outcome that ends the loop: the tool's :class:`ToolOutcome`, else its error (an
        ``input_required`` whose requests cannot be read included) or the error of an input or model
        action is raised. After ``max_rounds`` rounds (:data:`DEFAULT_MCP_ROUNDS`, clamped into 1 to
        :data:`MAX_MCP_ROUNDS`) a server that still asks raises ``blocked``. ``max_rounds`` is not a tool
        argument; a tool that takes one gets it in the arguments object."""
        if isinstance(max_rounds, bool) or not isinstance(max_rounds, int):
            raise self._refuse(_bad_arguments("the max_rounds of an MCP call is an integer"))
        rounds = min(max(max_rounds, 1), MAX_MCP_ROUNDS)
        companion = f"mcp.{server}"
        call = self.tool(f"{companion}.{tool}", args, **kwargs)
        answered = 0
        while True:
            try:
                return await call
            except Error as error:
                failure = error
            data = failure.data if failure.code == Code.TOOL_FAILED and isinstance(failure.data, dict) else None
            if data is None or data.get("reason") != "input_required":
                raise failure
            if answered == rounds:
                raise Error(Code.BLOCKED, f"the MCP server {server} kept asking for input after {rounds} rounds")
            read = _input_requests(data)
            if read is None:
                raise failure
            continuation, requests = read
            responses: dict[str, Any] = {}
            for request in requests:
                if request.role is not None:
                    responses[request.key] = await self.model(request.role, request.body)
                else:
                    responses[request.key] = await self.input(request.prompt, request.schema)
            answered += 1
            call = self.tool(companion, {"continuation": continuation, "responses": responses})

    def emit(self, name: str, data: Any = MISSING) -> Awaitable[None]:
        """Publish a custom event with the next decision (capability emit), with ``data`` when it is given
        (``None`` is ``null``). Events emitted while recorded steps are replayed were published when those
        steps were decided and are not repeated. A name that is not a valid name fails the decide call
        (``bad_arguments``). The call takes effect at once; awaiting it is optional."""
        replay = self._replay
        if replay.stopped:
            return _Done()
        try:
            _check_name(name)
            if replay.cursor == len(replay.journal):
                replay.emits.append((name, MISSING if data is MISSING else _tree(data, f"the data of the custom event {name}")))
        except Error as error:
            replay.break_with(error)
        return _Done()

    # -- outcomes --

    def success(self, output: Any = MISSING, /, *, workspace: Any = None, **fields: Any) -> Outcome:
        """End the run with finish. The output is ``output``, or the keyword fields as an object. The run
        finishes with the candidate revision of ``workspace`` (an ID or a :class:`Trial`) when given, else
        of the trial whose ``diff`` or which is among the fields, else of the default workspace. An ending
        the script cannot describe fails the decide call (``bad_arguments``)."""
        if output is not MISSING and fields:
            raise self._refuse(_bad_arguments("success takes an output or fields, not both"))
        value = output if output is not MISSING else (dict(fields) if fields else None)
        if workspace is None:
            found = {item.workspace for item in fields.values() if isinstance(item, (Trial, TrialDiff))}
            if isinstance(output, (Trial, TrialDiff)):
                found.add(output.workspace)
            if len(found) > 1:
                raise self._refuse(_bad_arguments("the output names more than one trial workspace; pass workspace="))
            workspace = found.pop() if found else None
        if isinstance(workspace, (Trial, TrialDiff)):
            workspace = workspace.workspace
        try:
            if workspace is not None:
                _check_workspace(workspace)
            encoded = _tree(value, "the output")
        except Error as error:
            raise self._refuse(error) from None
        if workspace is not None:
            self._finishing.add(workspace)
        return Outcome("finish", output=encoded, workspace=workspace)

    def success_in(self, workspace: Any, output: Any = MISSING, /, **fields: Any) -> Outcome:
        """End the run with finish for the candidate revision of a workspace (capability workspaces)."""
        return self.success(output, workspace=workspace, **fields)

    def blocked(self, message: str | None = None, data: Any = None, /, **fields: Any) -> Outcome:
        """Give up: fail with ``blocked``. ``data`` that is an object becomes the error's data, ``None``
        means none, any other value becomes ``data.detail``; keyword fields join the data. Without a
        message, the message is the ``reason`` field."""
        try:
            value = _tree(data, "the data")
            extra = _tree(dict(fields), "the data")
        except Error as error:
            raise self._refuse(error) from None
        if value is None:
            members = None
        elif isinstance(value, dict):
            members = value
        else:
            members = {"detail": value}
        if extra:
            members = {**(members or {}), **extra}
        if message is None:
            reason = fields.get("reason")
            message = reason if isinstance(reason, str) else "the script is blocked"
        if not isinstance(message, str):
            raise self._refuse(_bad_arguments("the reason of blocked is a string"))
        return Outcome("fail", error=Error(Code.BLOCKED, message, data=members))

    def fail(self, error: Error) -> Outcome:
        """End the run with fail and the error."""
        if not isinstance(error, Error):
            raise self._refuse(_bad_arguments("fail needs an Error"))
        return Outcome("fail", error=error)


def _merge(args: Any, kwargs: Mapping[str, Any], what: str) -> Any:
    if not kwargs:
        return None if args is MISSING else args
    if args is not MISSING and args is not None:
        if not isinstance(args, Mapping):
            raise _bad_arguments(f"the arguments of {what} are a JSON object or keywords, not both")
        return {**args, **kwargs}
    return dict(kwargs)


ScriptFunction = Callable[..., Awaitable[Any]]


class Script:
    """A controller from a script: ``async def script(ctx, ...)``. Parameters after ``ctx`` are filled
    from the members of the task input with their names (``async def port_package(ctx, package)``)."""

    capabilities: tuple[str, ...] = SCRIPT_CAPABILITIES

    def __init__(self, script: ScriptFunction, *, journal_limit: int = DEFAULT_JOURNAL_LIMIT, description: str | None = None):
        if not inspect.iscoroutinefunction(script):
            raise TypeError("a script is an async function: async def script(ctx, ...)")
        if isinstance(journal_limit, bool) or not isinstance(journal_limit, int):
            raise TypeError("journal_limit is a number of bytes")
        self.script = script
        #: The journal bound in effect, in bytes: the value given, clamped into MIN_JOURNAL_LIMIT to
        #: MAX_JOURNAL_LIMIT (section 6.8.7).
        self.journal_limit = min(max(journal_limit, MIN_JOURNAL_LIMIT), MAX_JOURNAL_LIMIT)
        self.description = description or (inspect.getdoc(script) or "").split("\n")[0] or None
        parameters = list(inspect.signature(script).parameters.values())[1:]
        self._parameters = [
            (parameter.name, parameter.default)
            for parameter in parameters
            if parameter.kind in (parameter.POSITIONAL_OR_KEYWORD, parameter.KEYWORD_ONLY)
        ]

    def with_journal_limit(self, limit: int) -> "Script":
        """The controller with the state it writes bounded to limit bytes of its RFC 8785 form, clamped into
        :data:`MIN_JOURNAL_LIMIT` to :data:`MAX_JOURNAL_LIMIT`."""
        return Script(self.script, journal_limit=limit, description=self.description)

    async def decide(self, call: DecideCall) -> Decision:
        return self.decide_now(call)

    def decide_now(self, call: DecideCall) -> Decision:
        """The decision for one call (section 6.8.5). Raises :class:`reins.Error` when the script cannot
        decide: ``internal`` with a :class:`ScriptErrorReason` in ``data.reason``."""
        journal, pending = _read_state(call.state)
        event = call.event
        if event.type == "start":
            if pending is not None:
                raise _unexpected_event("a start event for a script that already ran")
        elif pending is not None:
            # The outcome of the previous action completes the pending journal entry.
            waited = pending.get("type")
            waited_name = pending.get("name") if isinstance(pending.get("name"), str) else None
            name = event.name if isinstance(event.name, str) else None
            if event.type != waited or name != waited_name:
                raise _unexpected_event(
                    f"the outcome of {event.type} {name if name is not None else '-'} arrived while the script "
                    f"waited for {waited} {waited_name if waited_name is not None else '-'}"
                )
            entry = _entry_of(event)
            entry["args"] = pending["args"]
            journal.append(entry)
        elif event.type == "finish" and event.error is not None:
            # A finish the verification gate rejected (capability verify): the run fails with the gate's
            # error, as it does when verify is not negotiated. Its state is measured too.
            return self._decision({"journal": journal}, fail_with(event.error), [])
        else:
            raise _unexpected_event(f"a {event.type} event without a pending script action")

        replay = _Replay(journal)
        ctx = ScriptContext(call.input, call.run, replay, call.run_info)
        kwargs = self._arguments(call.input)
        returned = False
        result: Any = None
        failure: Error | None = None
        raised: BaseException | None = None
        foreign = False
        coroutine = self.script(ctx, **kwargs)
        try:
            while True:
                yielded = coroutine.send(None)
                if yielded is not _SUSPEND:
                    foreign = True
                break
        except StopIteration as stop:
            returned = True
            result = stop.value
        except Error as exc:
            returned = True
            failure = exc
        except Exception as exc:  # noqa: BLE001 - the script's own failure
            raised = exc
        finally:
            # Suspending closes the coroutine, which runs its finally blocks and __aexit__ methods.
            # What they raise there (a name the suspended action never bound, a reins.Error of the
            # cleanup, a RuntimeError for an action they await) is not the script's outcome: it is
            # discarded, as Rust drops a suspended future and TypeScript never settles its promise.
            try:
                coroutine.close()
            except (KeyboardInterrupt, SystemExit):
                raise
            except BaseException:  # noqa: BLE001 - cleanup code of a suspended script
                pass
        if replay.broken is not None:
            raise replay.broken
        if raised is not None:
            raise _internal(f"the script raised {type(raised).__name__}: {describe(raised)}")
        next_state: dict[str, Any] | None = None
        if returned:
            if replay.cursor < len(replay.journal):
                raise _not_deterministic(
                    replay.cursor,
                    f"the script ended after {replay.cursor} steps, but the journal records {len(replay.journal)}",
                )
            if failure is not None:
                from ._peer import error_for

                cause = error_for(failure, Code.INTERNAL)
                action = fail_with(
                    Error(Code.BLOCKED, "a script action failed: " + cause.message, data={"cause": cause.to_json()})
                )
            elif not isinstance(result, Outcome):
                raise _internal("the script returned no outcome; end it with ctx.success, ctx.blocked or ctx.fail")
            else:
                action = result.action()
        elif replay.requested is not None and not foreign:
            action = replay.requested.action
            next_state = {"type": replay.requested.kind, "args": replay.requested.args}
            if replay.requested.name is not None:
                next_state["name"] = replay.requested.name
        else:
            raise _script_error(
                ScriptErrorReason.AWAITED_OUTSIDE,
                "the script awaited something other than its context; scripts may only await ctx calls",
            )
        new_state: dict[str, Any] = {"journal": replay.journal}
        if next_state is not None:
            new_state["pending"] = next_state
        return self._decision(new_state, action, [EmitItem(name, data) for name, data in replay.emits])

    def _decision(self, state: dict[str, Any], action: Action, emits: list[EmitItem]) -> Decision:
        """The decision, once its state is known to fit the journal bound (section 6.8.7)."""
        try:
            size = journal_size(state)
        except (TypeError, ValueError) as exc:
            raise _bad_journal(f"the script state cannot be encoded: {exc}") from None
        if size > self.journal_limit:
            raise _script_error(
                ScriptErrorReason.JOURNAL_LIMIT,
                f"the script journal needs {size} bytes, more than its limit of {self.journal_limit} bytes",
                limit=self.journal_limit,
                size=size,
            )
        return Decision(action, state=state, emit=emits)

    def _arguments(self, task: Any) -> dict[str, Any]:
        out: dict[str, Any] = {}
        for name, default in self._parameters:
            if isinstance(task, dict) and name in task:
                out[name] = _wrap(task[name])
            elif default is inspect.Parameter.empty:
                raise _internal(f"the script's parameter {name} has no member of that name in the task input")
        return out


def decide_call(
    state: Mapping[str, Any],
    event: Mapping[str, Any],
    *,
    input: Any = None,
    run: str = "run_1",
    id: str = "run_1/1",
    run_info: RunInfo | Mapping[str, Any] | None = None,
) -> DecideCall:
    """A decide call from its parts, for tests and tools that drive a script directly."""
    info = RunInfo.from_json(dict(run_info)) if isinstance(run_info, Mapping) else run_info
    return DecideCall(id=id, run=run, input=input, state=dict(state), event=ControllerEvent.from_json(dict(event)), run_info=info)
