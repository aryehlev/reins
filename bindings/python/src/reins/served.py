"""Controllers, tools, models and policies that a host or a worker serves (sections 6, 7 and 8.12).

Handlers may be coroutine functions (they run on the event loop, and a ``cancel`` notification or the
deadline cancels their task) or plain functions (they run in a thread; ``call.cancelled`` is set when the
call is cancelled or its deadline passes, and their reply is then discarded).

* A **controller** is an object with ``decide(call)`` or a callable ``(call) -> Decision``. It may declare
  ``capabilities`` (the protocol capabilities it handles; a connection that serves it offers no others)
  and a ``description``.
* A **tool** is an object with a ``spec`` (:class:`~reins.ToolSpec`) and ``invoke(call, progress)``;
  :class:`Tool` and :func:`tool` make one from a function. It returns a :class:`ToolResult` or a bare value.
* A **model provider** is an object with ``call(call, delta)`` or a callable ``(call, delta) -> output``.
* A **policy** is an object with ``decide(query)`` or a callable ``(query) -> PolicyDecision``.

Errors: raise :class:`~reins.Error` with a registry or application code; any other exception becomes the
fallback code of the handler kind (``tool_failed``, ``model_failed``, ``internal`` for controllers and
policies) with the exception's text.
"""

from __future__ import annotations

import threading
import time
from dataclasses import dataclass, field
from typing import Any, Awaitable, Callable, Mapping, Protocol, Sequence, Union, runtime_checkable

from ._record import MISSING, Record, encode
from .chat import ChatRequest
from .errors import Code, Error
from .extensions import CallArtifacts, RunInfo
from .types import (
    ALLOW,
    DEFER,
    DENY,
    BoundEvidence,
    Budget,
    BudgetRemaining,
    DiffRef,
    Evidence,
    Signal,
    ToolSpec,
    WorkspaceHandle,
)

__all__ = [
    "MISSING",
    "ControllerEvent",
    "DecideCall",
    "Action",
    "EmitItem",
    "Decision",
    "call_model",
    "call_tool",
    "finish",
    "fail",
    "fail_with",
    "blocked",
    "ask_input",
    "checkpoint",
    "spawn",
    "join",
    "ChildSpec",
    "SpawnedChild",
    "ChildResult",
    "Controller",
    "ToolCall",
    "ToolResult",
    "Tool",
    "tool",
    "ModelCall",
    "ModelProvider",
    "PolicyQuery",
    "PolicyDecision",
    "Policy",
    "policy_allow",
    "policy_deny",
    "policy_defer",
    "Progress",
]



#: The function a handler streams deltas with.
Progress = Callable[[Any], None]


# --- controllers ---------------------------------------------------------------------------------------------


@dataclass
class ControllerEvent:
    """The event of a decide request (section 6.2): ``start``, or the outcome of the previous action, which
    mirrors its ``type`` and ``name`` and holds ``value`` or ``error``."""

    type: str
    name: str | None = None
    value: Any = MISSING
    error: Error | None = None
    evidence: list[BoundEvidence] | None = None
    raw: dict[str, Any] = field(default_factory=dict, repr=False)

    @property
    def failed(self) -> bool:
        return self.error is not None

    def result(self) -> Any:
        """The value, or raise the error."""
        if self.error is not None:
            raise self.error
        return None if self.value is MISSING else self.value

    def to_json(self) -> dict[str, Any]:
        if self.raw:
            return self.raw
        out: dict[str, Any] = {"type": self.type}
        if self.name is not None:
            out["name"] = self.name
        if self.value is not MISSING:
            out["value"] = encode(self.value)
        if self.error is not None:
            out["error"] = self.error.to_json()
        if self.evidence is not None:
            out["evidence"] = encode(self.evidence)
        return out

    @classmethod
    def from_json(cls, value: Mapping[str, Any]) -> "ControllerEvent":
        evidence = value.get("evidence")
        return cls(
            type=value.get("type", ""),
            name=value.get("name"),
            value=value.get("value", MISSING),
            error=Error.from_json(value["error"]) if "error" in value else None,
            evidence=[BoundEvidence.from_json(item) for item in evidence] if isinstance(evidence, list) else None,
            raw=dict(value),
        )


@dataclass
class DecideCall:
    """One decide request (section 6.1)."""

    id: str
    run: str
    input: Any
    #: The controller state, an object as the runtime sends it.
    state: Any
    event: ControllerEvent
    controller: str | None = None
    signals: list[Signal] = field(default_factory=list)
    budget: BudgetRemaining | None = None
    #: The milliseconds the runtime waits for the reply, as the request carries them (capability deadline,
    #: section 6.1); None without the capability.
    deadline_ms: int | None = None
    #: The run as the runtime that sends the request resolved it (capability ``run_info``, section 6.1, revision
    #: 1.4); None without the capability. It is not stored with the run: a request sent again after a recovery may
    #: carry another value.
    run_info: RunInfo | None = None
    #: When the runtime stops waiting, on the :func:`time.monotonic` clock: ``deadline_ms`` after the request
    #: arrived; None without a deadline. A served controller's task is cancelled then, and the request is
    #: answered ``deadline_exceeded``.
    deadline: float | None = field(default=None, compare=False)
    cancelled: threading.Event = field(default_factory=threading.Event, repr=False, compare=False)
    #: The artifacts the controller may read while the request is in flight (section 7.10, revision 1.4): those
    #: the request names and those of the run's descendants. A decide request creates none. None when the
    #: request did not arrive on a connection (a script replaying its journal).
    artifacts: CallArtifacts | None = field(default=None, repr=False, compare=False)

    @classmethod
    def from_json(cls, message: Mapping[str, Any]) -> "DecideCall":
        deadline_ms = message.get("deadline_ms")
        if isinstance(deadline_ms, bool) or not isinstance(deadline_ms, int):
            deadline_ms = None
        return cls(
            id=message["id"],
            run=message.get("run", ""),
            input=message.get("input"),
            state=message.get("state", {}),
            event=ControllerEvent.from_json(message.get("event") or {"type": "start"}),
            controller=message.get("controller"),
            signals=[Signal.from_json(item) for item in message.get("signals", [])],
            budget=BudgetRemaining.from_json(message["budget"]) if isinstance(message.get("budget"), dict) else None,
            deadline_ms=deadline_ms,
            run_info=RunInfo.from_json(message["run_info"]) if isinstance(message.get("run_info"), dict) else None,
            deadline=None if deadline_ms is None else time.monotonic() + deadline_ms / 1000.0,
        )

    def remaining(self) -> float | None:
        """Seconds left before the deadline (never negative), or None without one."""
        return None if self.deadline is None else max(0.0, self.deadline - time.monotonic())

    def to_json(self) -> dict[str, Any]:
        out: dict[str, Any] = {
            "v": 1,
            "op": "decide",
            "id": self.id,
            "run": self.run,
            "input": encode(self.input),
            "state": encode(self.state),
            "event": self.event.to_json(),
        }
        if self.controller is not None:
            out["controller"] = self.controller
        if self.signals:
            out["signals"] = encode(self.signals)
        if self.budget is not None:
            out["budget"] = self.budget.to_json()
        if self.deadline_ms is not None:
            out["deadline_ms"] = self.deadline_ms
        if self.run_info is not None:
            out["run_info"] = self.run_info.to_json()
        return out


@dataclass
class ChildSpec(Record):
    """A child run to create with ``spawn`` (capability children, section 10.11): its ``key`` (a name,
    unique among the children of one spawn) and its task ``input`` (``None`` is ``null``), and optionally
    its ``controller`` (``None``: the parent's), ``budget`` and ``grants`` (``None``: the parent's; an
    empty list: none)."""

    key: str
    input: Any = field(default=None, metadata={"null": True})
    controller: str | None = None
    budget: Budget | None = None
    grants: list[str] | None = None
    extra: dict[str, Any] = field(default_factory=dict, repr=False)


@dataclass
class SpawnedChild(Record):
    """A child run a ``spawn`` created: its key and its run ID (``<effect>/<key>``)."""

    key: str
    run: str
    extra: dict[str, Any] = field(default_factory=dict, repr=False)


@dataclass
class ChildResult(Record):
    """The final result of a child run, as a ``join`` returns it (section 10.11): its terminal
    ``status``, the ``output`` of its finish (:data:`MISSING` when it has none), the diffs of its
    workspaces, its evidence with its original binding, and the ``error`` it failed or was cancelled
    with."""

    key: str
    run: str
    status: str
    diffs: list[DiffRef] = field(default_factory=list)
    evidence: list[BoundEvidence] = field(default_factory=list)
    output: Any = MISSING
    error: Error | None = None
    extra: dict[str, Any] = field(default_factory=dict, repr=False)


_ACTION_TYPES = ("model", "tool", "finish", "fail", "input", "checkpoint", "spawn", "join")


@dataclass
class Action:
    """The one action a decision proposes (section 6.4). Build it with :func:`call_model`,
    :func:`call_tool`, :func:`finish`, :func:`fail`, :func:`blocked`, :func:`ask_input`,
    :func:`checkpoint`, :func:`spawn` or :func:`join`."""

    type: str
    name: str | None = None
    args: Any = None
    workspace: str | None = None
    output: Any = MISSING
    error: Error | None = None
    prompt: str | None = None
    schema: Any = None
    deadline_ms: int | None = None
    label: str | None = None
    children: list[ChildSpec] | None = None
    runs: list[str] | None = None
    extra: dict[str, Any] = field(default_factory=dict, repr=False)

    def to_json(self) -> dict[str, Any]:
        if not self.type:
            raise ValueError("an action without a type")
        if self.type not in _ACTION_TYPES:
            raise ValueError(f"unknown action type {self.type!r}")
        out: dict[str, Any] = {"type": self.type}
        if self.type in ("model", "tool"):
            out["name"] = self.name
            args = encode(self.args) if self.args is not None else {}
            if not isinstance(args, dict):
                raise ValueError(f"the arguments of a {self.type} action must be a JSON object")
            out["args"] = args
            if self.workspace:
                out["workspace"] = self.workspace
        elif self.type == "finish":
            if self.output is not MISSING:
                out["output"] = encode(self.output)
            if self.workspace:
                out["workspace"] = self.workspace
        elif self.type == "fail":
            if self.error is None:
                raise ValueError("a fail action needs an error")
            out["error"] = self.error.to_json()
        elif self.type == "input":
            out["prompt"] = self.prompt or ""
            if self.schema is not None:
                out["schema"] = encode(self.schema)
            if self.deadline_ms is not None:
                out["deadline_ms"] = self.deadline_ms
        elif self.type == "checkpoint":
            if self.label is not None:
                out["label"] = self.label
        elif self.type == "spawn":
            out["children"] = encode(self.children or [])
        elif self.type == "join":
            # No runs means every child not yet joined: the member is absent.
            if self.runs:
                out["runs"] = list(self.runs)
        out.update(self.extra)
        return out

    @classmethod
    def from_json(cls, value: Mapping[str, Any]) -> "Action":
        known = {"type", "name", "args", "workspace", "output", "error", "prompt", "schema", "deadline_ms", "label", "children", "runs"}
        return cls(
            type=value.get("type", ""),
            name=value.get("name"),
            args=value.get("args"),
            workspace=value.get("workspace"),
            output=value.get("output", MISSING),
            error=Error.from_json(value["error"]) if "error" in value else None,
            prompt=value.get("prompt"),
            schema=value.get("schema"),
            deadline_ms=value.get("deadline_ms"),
            label=value.get("label"),
            children=[ChildSpec.from_json(child) for child in value["children"]] if "children" in value else None,
            runs=value.get("runs"),
            extra={key: member for key, member in value.items() if key not in known},
        )


def call_model(role: str, args: Any = None) -> Action:
    """Ask the model role for output."""
    return Action(type="model", name=role, args=args if args is not None else {})


def call_tool(name: str, args: Any = None, *, workspace: str | None = None) -> Action:
    """Execute a tool on the run's default workspace, or on another workspace of the run (capability
    workspaces)."""
    return Action(type="tool", name=name, args=args if args is not None else {}, workspace=workspace)


def finish(output: Any = MISSING, *, workspace: str | None = None) -> Action:
    """Complete the run, with the candidate revision of workspace when given (capability workspaces)."""
    return Action(type="finish", output=output, workspace=workspace)


def fail(code: str, message: str, data: Mapping[str, Any] | None = None) -> Action:
    """End the run as failed."""
    return Action(type="fail", error=Error(code, message, data=data))


def fail_with(error: Error) -> Action:
    """End the run as failed with the error."""
    return Action(type="fail", error=error)


def blocked(message: str, data: Mapping[str, Any] | None = None) -> Action:
    """Give up: fail with ``blocked``."""
    return Action(type="fail", error=Error(Code.BLOCKED, message, data=data))


def ask_input(prompt: str, schema: Any = None, *, deadline_ms: int | None = None) -> Action:
    """Ask the host for information and suspend (capability input)."""
    return Action(type="input", prompt=prompt, schema=schema, deadline_ms=deadline_ms)


def checkpoint(label: str | None = None) -> Action:
    """Record an explicit recovery point (capability checkpoint)."""
    return Action(type="checkpoint", label=label)


def spawn(*children: ChildSpec) -> Action:
    """Start child runs (capability children)."""
    return Action(type="spawn", children=list(children))


def join(*runs: str) -> Action:
    """Wait for child runs (capability children); no runs means every child not yet joined."""
    return Action(type="join", runs=list(runs))


@dataclass
class EmitItem(Record):
    """A custom event to publish with the decision (capability emit)."""

    name: str
    data: Any = MISSING

    def to_json(self) -> dict[str, Any]:
        out: dict[str, Any] = {"name": self.name}
        if self.data is not MISSING:
            out["data"] = encode(self.data)
        return out


@dataclass
class Decision:
    """A controller's reply: the next state (``None`` means ``{}``), one action, and custom events."""

    action: Action
    state: Mapping[str, Any] | None = None
    emit: Sequence[EmitItem] = ()


@runtime_checkable
class Controller(Protocol):
    """A served controller: ``decide(call)`` returns the :class:`Decision` (or an awaitable of it). A plain
    function ``(call) -> Decision`` serves as well."""

    def decide(self, call: DecideCall) -> Decision | Awaitable[Decision]: ...


# --- tools ---------------------------------------------------------------------------------------------------


@dataclass
class ToolCall:
    """One ``invoke`` of a served tool (section 7.3). ``deadline`` is on the :func:`time.monotonic` clock."""

    id: str
    run: str
    tool: str
    args: dict[str, Any]
    deadline: float
    effect: str | None = None
    workspace: WorkspaceHandle | None = None
    options: Any = None
    cancelled: threading.Event = field(default_factory=threading.Event, repr=False, compare=False)
    #: The artifacts the call creates and reads while it is in flight (section 7.10, revision 1.4):
    #: ``await call.artifacts.put_value("log", text)`` and ``await call.artifacts.read(ref)``. None for a call
    #: that did not arrive on a connection.
    artifacts: CallArtifacts | None = field(default=None, repr=False, compare=False)

    def remaining(self) -> float:
        """Seconds left before the deadline."""
        return max(0.0, self.deadline - time.monotonic())


@dataclass
class ToolResult:
    """What a tool returns: the value and its observations."""

    value: Any = None
    evidence: list[Evidence] = field(default_factory=list)


ToolHandler = Callable[[ToolCall, Progress], Any]


class Tool:
    """A tool served from a function ``handler(call, progress)``, sync or async."""

    def __init__(self, spec: ToolSpec | Mapping[str, Any], handler: ToolHandler):
        self.spec = spec if isinstance(spec, ToolSpec) else ToolSpec.from_json(dict(spec))
        self.handler = handler

    def invoke(self, call: ToolCall, progress: Progress) -> Any:
        return self.handler(call, progress)

    def __repr__(self) -> str:
        return f"Tool({self.spec.name!r})"


def tool(
    name: str,
    *,
    description: str = "",
    input_schema: Any = None,
    output_schema: Any = None,
    effects: Sequence[str] = (),
    idempotent: bool = False,
    isolation: str | None = None,
    path_args: Sequence[str] | None = None,
) -> Callable[[ToolHandler], Tool]:
    """Decorator: a :class:`Tool` from a function ``(call, progress) -> ToolResult | value``.

    ``path_args`` are JSON Pointers into the arguments that name the paths a call touches
    (:class:`ToolSpec`)."""

    def wrap(handler: ToolHandler) -> Tool:
        spec = ToolSpec(
            name=name,
            description=description,
            input_schema=input_schema if input_schema is not None else {"type": "object"},
            output_schema=output_schema,
            effects=list(effects),
            idempotent=idempotent,
            isolation=isolation,
            path_args=list(path_args) if path_args is not None else None,
        )
        return Tool(spec, handler)

    return wrap


# --- models --------------------------------------------------------------------------------------------------


@dataclass
class ModelCall:
    """One ``invoke`` of a served model provider. ``role`` is the role of the run configuration that the
    call serves; ``model`` and ``options`` come from that role's binding."""

    id: str
    run: str
    provider: str
    args: dict[str, Any]
    deadline: float
    effect: str | None = None
    role: str | None = None
    model: str | None = None
    options: Any = None
    cancelled: threading.Event = field(default_factory=threading.Event, repr=False, compare=False)

    def chat(self) -> ChatRequest:
        """The arguments as the canonical chat request."""
        return ChatRequest.from_json(self.args)

    def remaining(self) -> float:
        return max(0.0, self.deadline - time.monotonic())


@runtime_checkable
class ModelProvider(Protocol):
    """A served model provider: ``call(call, delta)`` returns a :class:`reins.ChatOutput` (or a JSON object) and
    may stream deltas with ``delta(item)``. A plain function ``(call, delta)`` serves as well."""

    def call(self, call: ModelCall, delta: Progress) -> Any: ...


# --- policies ------------------------------------------------------------------------------------------------


@dataclass
class PolicyQuery(Record):
    """The effect a served policy decides on (section 7.8)."""

    effect: str
    tool: str
    args: dict[str, Any]
    args_hash: str
    effects: list[str]
    workspace: str | None = None
    workspace_revision: str | None = None
    paths: list[str] | None = None
    patch_ref: str | None = None
    extra: dict[str, Any] = field(default_factory=dict, repr=False)
    #: The run that asks; not a member of the query.
    run: str = field(default="", metadata={"skip": True})
    #: When the runtime stops waiting for the decision, on the :func:`time.monotonic` clock: the invocation's
    #: ``deadline_ms`` after it arrived; None for a query built by hand. Not a member of the query. A served
    #: policy's task is cancelled then, and the query is answered ``deadline_exceeded`` (which denies).
    deadline: float | None = field(default=None, compare=False, metadata={"skip": True})
    #: Set when the runtime cancels the query (section 7.8) or its deadline passes, as for a tool call. Not a
    #: member of the query.
    cancelled: threading.Event = field(default_factory=threading.Event, repr=False, compare=False, metadata={"skip": True})

    def remaining(self) -> float | None:
        """Seconds left before the deadline (never negative), or None without one."""
        return None if self.deadline is None else max(0.0, self.deadline - time.monotonic())


@dataclass
class PolicyDecision(Record):
    """A policy's answer: ``allow``, ``deny`` or ``defer`` (an approval request, expiring after
    ``deadline_ms`` when given)."""

    decision: str
    reason: str | None = None
    deadline_ms: int | None = None


def policy_allow(reason: str | None = None) -> PolicyDecision:
    """Allow the effect."""
    return PolicyDecision(ALLOW, reason)


def policy_deny(reason: str | None = None) -> PolicyDecision:
    """Deny the effect."""
    return PolicyDecision(DENY, reason)


def policy_defer(reason: str | None = None, deadline: float | None = None) -> PolicyDecision:
    """Ask the host for approval; the request expires after deadline seconds when given."""
    deadline_ms = None if deadline is None else max(1, int(deadline * 1000))
    return PolicyDecision(DEFER, reason, deadline_ms)


@runtime_checkable
class Policy(Protocol):
    """A served policy: ``decide(query)`` returns a :class:`PolicyDecision` (or an awaitable of it). A plain
    function ``(query) -> PolicyDecision`` serves as well."""

    def decide(self, query: PolicyQuery) -> PolicyDecision | Awaitable[PolicyDecision]: ...


ControllerLike = Union[Controller, Callable[[DecideCall], Any]]
ModelLike = Union[ModelProvider, Callable[[ModelCall, Progress], Any]]
PolicyLike = Union[Policy, Callable[[PolicyQuery], Any]]
