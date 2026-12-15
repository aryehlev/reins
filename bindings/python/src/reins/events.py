"""Run events (sections 8.13 and 8.14).

:func:`Event.from_json` returns the class of the event's type, with typed members; an event type this
version of the package does not know becomes an :class:`UnknownEvent`. Every event keeps the object it was
read from in ``raw`` (unknown members included), and ``to_json`` writes that object back unchanged.
"""

from __future__ import annotations

from dataclasses import dataclass, field
from typing import Any, ClassVar

from ._record import Record
from .errors import Error
from .types import BoundEvidence, DiffRef, ModelUsage, Usage

__all__ = [
    "EVENT_TYPES",
    "Event",
    "UnknownEvent",
    "EventsPage",
    "ActionSummary",
    "ContextItem",
    "RunStarted",
    "RunStatusChanged",
    "RunResumed",
    "RunCompleted",
    "RunFailed",
    "RunCancelled",
    "StepDecided",
    "ModelStarted",
    "ModelDelta",
    "ModelCompleted",
    "ModelFailed",
    "ToolStarted",
    "ToolProgress",
    "ToolCompleted",
    "ToolFailed",
    "PolicyDecided",
    "ApprovalRequested",
    "ApprovalResolved",
    "ApprovalExpired",
    "ApprovalInvalidated",
    "InputRequested",
    "InputResolved",
    "InputExpired",
    "SignalAccepted",
    "SignalDelivered",
    "CheckpointSaved",
    "EvidenceRecorded",
    "ContextAssembled",
    "EffectReconciled",
    "BudgetExceeded",
    "ChildStarted",
    "ChildFinished",
    "Custom",
]


@dataclass
class Event(Record):
    """An event of a run. ``seq`` orders a run's durable events; ephemeral events (``model.delta``,
    ``tool.progress``) carry the seq of the last durable event and are not stored."""

    TYPE: ClassVar[str] = ""

    type: str = ""
    run: str = ""
    seq: int = 0
    ts: str | None = None
    ephemeral: bool | None = None
    extra: dict[str, Any] = field(default_factory=dict, repr=False)
    raw: dict[str, Any] = field(default_factory=dict, repr=False, compare=False)

    @property
    def known(self) -> bool:
        """Whether the event type is one of the catalogue (section 8.14)."""
        return self.type in _CLASSES

    @property
    def is_ephemeral(self) -> bool:
        return bool(self.ephemeral)

    def get(self, member: str, default: Any = None) -> Any:
        """A member of the event as it was received."""
        return self.raw.get(member, default)

    def to_json(self) -> dict[str, Any]:
        if self.raw:
            return self.raw
        out = Record.to_json(self)
        out.pop("raw", None)
        if not out.get("type"):
            out["type"] = self.TYPE
        return out

    @classmethod
    def from_json(cls, value: Any) -> "Event":  # type: ignore[override]
        if isinstance(value, Event):
            return value
        if not isinstance(value, dict) or not isinstance(value.get("type"), str) or not value["type"]:
            raise TypeError("an event is a JSON object with a type")
        target = _CLASSES.get(value["type"], UnknownEvent)
        members = {key: member for key, member in value.items() if key != "raw"}
        event = Record.from_json.__func__(target, members)  # type: ignore[attr-defined]
        if "raw" in value:
            event.extra["raw"] = value["raw"]
        event.raw = value
        return event


@dataclass
class UnknownEvent(Event):
    """An event of a type this version of the package does not know; its members are in ``extra`` and
    ``raw``."""


@dataclass
class EventsPage(Record):
    """A page of events (section 8.4): pass ``next`` as ``after`` to read on."""

    events: list[Event] = field(default_factory=list)
    next: int = 0
    status: str = ""
    done: bool = False
    extra: dict[str, Any] = field(default_factory=dict, repr=False)


@dataclass
class ActionSummary(Record):
    type: str = ""
    name: str | None = None
    extra: dict[str, Any] = field(default_factory=dict, repr=False)


@dataclass
class ContextItem(Record):
    source: str = ""
    bytes: int = 0
    selected: bool = False
    ref: str | None = None
    tokens: int | None = None
    reason: str | None = None
    extra: dict[str, Any] = field(default_factory=dict, repr=False)


@dataclass
class RunStarted(Event):
    TYPE: ClassVar[str] = "run.started"
    controller: str = ""
    workspace: str | None = None
    workspace_revision: str | None = None
    parent: str | None = None


@dataclass
class RunStatusChanged(Event):
    TYPE: ClassVar[str] = "run.status"
    status: str = ""
    previous: str | None = None


@dataclass
class RunResumed(Event):
    TYPE: ClassVar[str] = "run.resumed"
    revision: int = 0
    status: str = ""
    pending: list[str] = field(default_factory=list)


@dataclass
class RunCompleted(Event):
    TYPE: ClassVar[str] = "run.completed"
    output: Any = None
    diffs: list[DiffRef] = field(default_factory=list)
    evidence: list[BoundEvidence] = field(default_factory=list)
    usage: Usage = field(default_factory=Usage)


@dataclass
class RunFailed(Event):
    TYPE: ClassVar[str] = "run.failed"
    error: Error | None = None
    usage: Usage = field(default_factory=Usage)


@dataclass
class RunCancelled(Event):
    TYPE: ClassVar[str] = "run.cancelled"
    reason: str | None = None
    usage: Usage = field(default_factory=Usage)


@dataclass
class StepDecided(Event):
    TYPE: ClassVar[str] = "step.decided"
    revision: int = 0
    effect: str = ""
    action: ActionSummary = field(default_factory=ActionSummary)


@dataclass
class ModelStarted(Event):
    TYPE: ClassVar[str] = "model.started"
    call: str = ""
    effect: str = ""
    name: str = ""
    provider: str = ""
    model: str | None = None
    attempt: int | None = None


@dataclass
class ModelDelta(Event):
    TYPE: ClassVar[str] = "model.delta"
    call: str = ""
    name: str = ""
    delta: Any = None
    coalesced: int | None = None


@dataclass
class ModelCompleted(Event):
    TYPE: ClassVar[str] = "model.completed"
    call: str = ""
    effect: str = ""
    name: str = ""
    provider: str | None = None
    model: str | None = None
    usage: ModelUsage | None = None
    stop: str | None = None
    value: Any = None
    value_ref: str | None = None
    duration_ms: int | None = None


@dataclass
class ModelFailed(Event):
    TYPE: ClassVar[str] = "model.failed"
    call: str = ""
    effect: str = ""
    name: str = ""
    provider: str | None = None
    model: str | None = None
    error: Error | None = None
    fallback: str | None = None


@dataclass
class ToolStarted(Event):
    TYPE: ClassVar[str] = "tool.started"
    call: str = ""
    effect: str = ""
    tool: str = ""
    args: Any = None
    args_ref: str | None = None
    workspace: str | None = None
    workspace_revision: str | None = None


@dataclass
class ToolProgress(Event):
    TYPE: ClassVar[str] = "tool.progress"
    call: str = ""
    tool: str = ""
    delta: Any = None
    coalesced: int | None = None


@dataclass
class ToolCompleted(Event):
    TYPE: ClassVar[str] = "tool.completed"
    call: str = ""
    effect: str = ""
    tool: str = ""
    value: Any = None
    value_ref: str | None = None
    workspace_revision: str | None = None
    duration_ms: int | None = None


@dataclass
class ToolFailed(Event):
    TYPE: ClassVar[str] = "tool.failed"
    call: str | None = None
    effect: str = ""
    tool: str = ""
    error: Error | None = None
    duration_ms: int | None = None


@dataclass
class PolicyDecided(Event):
    TYPE: ClassVar[str] = "policy.decided"
    effect: str = ""
    tool: str = ""
    decision: str = ""
    reason: str | None = None
    rule: int | None = None
    request: str | None = None


@dataclass
class ApprovalRequested(Event):
    TYPE: ClassVar[str] = "approval.requested"
    id: str = ""
    tool: str = ""
    effect: str | None = None
    workspace: str | None = None
    workspace_revision: str | None = None
    patch_ref: str | None = None
    args: Any = None
    args_ref: str | None = None
    args_hash: str | None = None
    effects: list[str] | None = None
    paths: list[str] | None = None
    base_hashes: dict[str, Any] | None = None
    expires_at: str | None = None
    reason: str | None = None


@dataclass
class ApprovalResolved(Event):
    TYPE: ClassVar[str] = "approval.resolved"
    id: str = ""
    decision: str = ""
    identity: str | None = None
    reason: str | None = None
    tool: str | None = None
    effect: str | None = None


@dataclass
class ApprovalExpired(Event):
    TYPE: ClassVar[str] = "approval.expired"
    id: str = ""
    tool: str | None = None
    effect: str | None = None


@dataclass
class ApprovalInvalidated(Event):
    TYPE: ClassVar[str] = "approval.invalidated"
    id: str = ""
    tool: str | None = None
    effect: str | None = None
    paths: list[str] | None = None
    workspace_revision: str | None = None
    reason: str | None = None


@dataclass
class InputRequested(Event):
    TYPE: ClassVar[str] = "input.requested"
    id: str = ""
    prompt: str = ""
    schema: Any = None
    expires_at: str | None = None
    effect: str | None = None


@dataclass
class InputResolved(Event):
    TYPE: ClassVar[str] = "input.resolved"
    id: str = ""
    identity: str | None = None


@dataclass
class InputExpired(Event):
    TYPE: ClassVar[str] = "input.expired"
    id: str = ""


@dataclass
class SignalAccepted(Event):
    TYPE: ClassVar[str] = "signal.accepted"
    signal: str = ""


@dataclass
class SignalDelivered(Event):
    TYPE: ClassVar[str] = "signal.delivered"
    signal: str = ""
    revision: int = 0


@dataclass
class CheckpointSaved(Event):
    TYPE: ClassVar[str] = "checkpoint.saved"
    revision: int = 0
    label: str | None = None
    effect: str | None = None


@dataclass
class EvidenceRecorded(Event):
    TYPE: ClassVar[str] = "evidence.recorded"
    evidence: BoundEvidence | None = None


@dataclass
class ContextAssembled(Event):
    TYPE: ClassVar[str] = "context.assembled"
    effect: str = ""
    name: str = ""
    builder: str | None = None
    items: list[ContextItem] = field(default_factory=list)
    bytes: int = 0
    tokens: int | None = None


@dataclass
class EffectReconciled(Event):
    TYPE: ClassVar[str] = "effect.reconciled"
    effect: str = ""
    tool: str = ""
    outcome: str = ""


@dataclass
class BudgetExceeded(Event):
    TYPE: ClassVar[str] = "budget.exceeded"
    limit: str = ""
    max: float = 0
    used: float = 0


@dataclass
class ChildStarted(Event):
    TYPE: ClassVar[str] = "child.started"
    child: str = ""
    key: str = ""
    effect: str | None = None


@dataclass
class ChildFinished(Event):
    TYPE: ClassVar[str] = "child.finished"
    child: str = ""
    key: str = ""
    status: str = ""


@dataclass
class Custom(Event):
    TYPE: ClassVar[str] = "custom"
    name: str = ""
    data: Any = None
    revision: int | None = None


_CLASSES: dict[str, type[Event]] = {
    cls.TYPE: cls
    for cls in (
        RunStarted,
        RunStatusChanged,
        RunResumed,
        RunCompleted,
        RunFailed,
        RunCancelled,
        StepDecided,
        ModelStarted,
        ModelDelta,
        ModelCompleted,
        ModelFailed,
        ToolStarted,
        ToolProgress,
        ToolCompleted,
        ToolFailed,
        PolicyDecided,
        ApprovalRequested,
        ApprovalResolved,
        ApprovalExpired,
        ApprovalInvalidated,
        InputRequested,
        InputResolved,
        InputExpired,
        SignalAccepted,
        SignalDelivered,
        CheckpointSaved,
        EvidenceRecorded,
        ContextAssembled,
        EffectReconciled,
        BudgetExceeded,
        ChildStarted,
        ChildFinished,
        Custom,
    )
}

#: The event types of the catalogue (section 8.14).
EVENT_TYPES: tuple[str, ...] = tuple(_CLASSES)
