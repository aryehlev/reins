"""Shared data types of the protocol (section 5) and the results of the host operations (section 8)."""

from __future__ import annotations

import base64
import hashlib
import os
import re
from dataclasses import dataclass, field
from typing import Any, Mapping

from . import _json
from ._record import MISSING, Record, encode
from .errors import Error

__all__ = [
    "Status",
    "Capability",
    "BASE_CAPABILITIES",
    "ALL_CAPABILITIES",
    "ChatFeature",
    "Effect",
    "Isolation",
    "ALLOW",
    "DENY",
    "DEFER",
    "PeerInfo",
    "NamedItem",
    "ProvidedController",
    "ProvidedModel",
    "ToolSpec",
    "Evidence",
    "BoundEvidence",
    "Usage",
    "ModelUsage",
    "ArtifactRef",
    "FileChange",
    "DiffRef",
    "WorkspaceSpec",
    "disposable",
    "local",
    "WorkspaceHandle",
    "Budget",
    "BudgetRemaining",
    "Signal",
    "Task",
    "HelloResult",
    "RunSnapshot",
    "SignalReceipt",
    "ResolveResult",
    "PendingRequest",
    "RunResult",
    "ArtifactChunk",
    "Response",
    "allow",
    "deny",
    "value",
]


class Status:
    """Run states (section 10.1)."""

    RUNNING = "running"
    AWAITING_APPROVAL = "awaiting_approval"
    AWAITING_INPUT = "awaiting_input"
    COMPLETED = "completed"
    FAILED = "failed"
    CANCELLED = "cancelled"

    FINAL = frozenset({COMPLETED, FAILED, CANCELLED})

    @staticmethod
    def final(status: str) -> bool:
        """Whether no further event follows a run in this state."""
        return status in Status.FINAL


class Capability:
    """Protocol capabilities (section 3.3)."""

    MODEL = "model"
    TOOL = "tool"
    FINISH = "finish"
    FAIL = "fail"
    INPUT = "input"
    CHECKPOINT = "checkpoint"
    SIGNAL = "signal"
    EMIT = "emit"
    CHILDREN = "children"
    VERIFY = "verify"
    WORKSPACES = "workspaces"
    BUDGET = "budget"
    #: Member ``deadline_ms`` of the decide request (revision 1.4).
    DEADLINE = "deadline"
    #: Worker capability: a lease of a call of a tool that is not idempotent survives a restart of the runtime
    #: (section 11.6, revision 1.4). A remote worker lists it in its announcement; it is not offered in ``hello``.
    DURABLE_LEASES = "durable_leases"
    #: Worker capability: member ``policies`` of a worker's ``provides`` and policy queries to it (sections 7.2
    #: and 7.8, revision 1.4). :mod:`reins.worker` and the remote worker of :func:`reins.aio.connect_http` list
    #: it themselves when they serve policies.
    POLICIES = "policies"
    #: Host capability: worker entries of kind ``remote`` on a pipe (section 9, revision 1.3).
    REMOTE_WORKERS = "remote_workers"
    #: Host capability: a policy of kind ``worker`` (:func:`reins.worker_policy`) and ``provides.policies`` in a
    #: worker entry without a handshake (section 9, revision 1.4). A host offers it in ``hello`` unless given
    #: capabilities say otherwise.
    WORKER_POLICIES = "worker_policies"
    #: Member ``run_info`` of the decide request (section 6.1, revision 1.4): the run as the runtime resolved it
    #: (:class:`reins.RunInfo`).
    RUN_INFO = "run_info"
    #: Host capability on a host connection, worker capability on a worker's (sections 3.3 and 8.15, revision
    #: 1.4): the host changes what it serves after ``hello`` with ``provide``; a provided controller may name its
    #: capabilities, a provided model its chat features, and context builders and observers may be served. It
    #: never governs a run.
    PROVIDE = "provide"
    #: Host capability on a host connection, worker capability on a worker's (section 7.10, revision 1.4):
    #: artifacts created and read during a call in flight (``put_artifact``, ``artifact``). It never governs a run.
    ARTIFACTS = "artifacts"


#: The host capabilities (section 3.3): negotiated only in the hello of a host connection, they govern what the
#: host may send in its own requests and are never part of the set that governs a run. Over HTTP every host
#: capability is in effect (section 11.4), but ``provide`` and ``put_artifact`` have no HTTP request: a remote
#: worker announces again and uses the lease steps ``artifact_read`` and ``artifact_put``.
HOST_CAPABILITIES: tuple[str, ...] = (
    Capability.REMOTE_WORKERS,
    Capability.WORKER_POLICIES,
    Capability.PROVIDE,
    Capability.ARTIFACTS,
)

#: The capabilities every connection has.
BASE_CAPABILITIES: tuple[str, ...] = (Capability.MODEL, Capability.TOOL, Capability.FINISH, Capability.FAIL)

#: Every controller capability of version 1, in the order of section 3.3 (not the host capabilities
#: ``remote_workers``, ``worker_policies``, ``provide`` and ``artifacts`` or the worker capabilities
#: ``durable_leases`` and ``policies``).
ALL_CAPABILITIES: tuple[str, ...] = (
    Capability.MODEL,
    Capability.TOOL,
    Capability.FINISH,
    Capability.FAIL,
    Capability.INPUT,
    Capability.CHECKPOINT,
    Capability.SIGNAL,
    Capability.EMIT,
    Capability.CHILDREN,
    Capability.VERIFY,
    Capability.WORKSPACES,
    Capability.BUDGET,
    Capability.DEADLINE,
    Capability.RUN_INFO,
)


class ChatFeature:
    """Features of the canonical chat shapes (section 7.7, revision 1.4) that a model provider declares
    (:class:`ProvidedModel`) and a run's model role has (:meth:`reins.RunInfo.features`)."""

    #: Member ``structured`` of a chat request: one JSON value that satisfies a schema.
    STRUCTURED = "structured"
    #: Image blocks (:class:`reins.chat.ImageBlock`).
    IMAGE = "image"
    #: Document blocks (:class:`reins.chat.DocumentBlock`).
    DOCUMENT = "document"

    ALL = (STRUCTURED, IMAGE, DOCUMENT)


class Effect:
    """Side-effect classes a tool declares (section 5.2)."""

    FS_READ = "fs.read"
    FS_WRITE = "fs.write"
    EXEC = "exec"
    NET = "net"
    MODEL = "model"


class Isolation:
    """Isolation levels a tool may require (section 10.12)."""

    NONE = "none"
    PROCESS = "process"
    SANDBOX = "sandbox"


#: Policy decisions (section 10.4).
ALLOW = "allow"
DENY = "deny"
DEFER = "defer"


@dataclass
class PeerInfo(Record):
    """Name and version of an implementation, for diagnostics."""

    name: str
    version: str
    extra: dict[str, Any] = field(default_factory=dict, repr=False)


@dataclass
class NamedItem(Record):
    """A controller, model, policy, context builder or observer a peer serves."""

    name: str
    description: str | None = None
    extra: dict[str, Any] = field(default_factory=dict, repr=False)


@dataclass
class ProvidedController(Record):
    """A controller a host or a worker provides (revision 1.4): a :class:`NamedItem` with the capabilities the
    controller handles, which need the capability ``provide``. ``capabilities`` ``None`` means the set of the
    connection or announcement; an empty list means the base capabilities only (it is sent as ``[]``)."""

    name: str
    description: str | None = None
    capabilities: list[str] | None = None
    extra: dict[str, Any] = field(default_factory=dict, repr=False)


@dataclass
class ProvidedModel(Record):
    """A model a host or a worker provides (revision 1.4): a :class:`NamedItem` with the chat features
    (:class:`ChatFeature`) the model supports, which need the capability ``provide``. ``None`` means none: the
    runtime never sends it a request that uses one."""

    name: str
    description: str | None = None
    features: list[str] | None = None
    extra: dict[str, Any] = field(default_factory=dict, repr=False)


@dataclass
class ToolSpec(Record):
    """A tool specification (section 5.2). ``effects`` lists every side-effect class the tool can cause.

    ``path_args`` (protocol 1.3) are JSON Pointers into the arguments, each to a string or a list of
    strings holding a workspace-relative path the call touches: with them, policy rules with
    ``paths`` match the tool's calls and its approval requests carry the paths. Without them the
    runtime cannot tell which paths a call touches.
    """

    name: str
    description: str = ""
    input_schema: Any = field(default_factory=lambda: {"type": "object"})
    output_schema: Any = None
    effects: list[str] = field(default_factory=list)
    idempotent: bool = False
    isolation: str | None = None
    path_args: list[str] | None = None
    extra: dict[str, Any] = field(default_factory=dict, repr=False)


@dataclass
class Evidence(Record):
    """An observation a tool returns (section 5.3)."""

    name: str
    passed: bool
    summary: str | None = None
    data: Any = None
    extra: dict[str, Any] = field(default_factory=dict, repr=False)


@dataclass
class BoundEvidence(Record):
    """Evidence the engine bound to the call, effect and workspace revision that produced it (section 5.3)."""

    name: str
    passed: bool
    call: str = ""
    effect: str = ""
    tool: str = ""
    summary: str | None = None
    #: :data:`reins.MISSING` when absent; ``None`` is an explicit ``null``, which is kept.
    data: Any = MISSING
    workspace: str | None = None
    revision: str | None = None
    extra: dict[str, Any] = field(default_factory=dict, repr=False)


@dataclass
class Usage(Record):
    """What a run used so far (section 5.1)."""

    steps: int = 0
    input_tokens: int = 0
    output_tokens: int = 0
    cost_usd: float = 0
    elapsed_ms: int = 0
    extra: dict[str, Any] = field(default_factory=dict, repr=False)


@dataclass
class ModelUsage(Record):
    """Token use of one model call (section 7.7)."""

    input_tokens: int = 0
    output_tokens: int = 0
    cache_read_tokens: int | None = None
    cache_write_tokens: int | None = None
    reasoning_tokens: int | None = None
    cost_usd: float | None = None
    extra: dict[str, Any] = field(default_factory=dict, repr=False)


@dataclass
class ArtifactRef(Record):
    """The descriptor of an artifact (section 5.4)."""

    ref: str
    kind: str
    bytes: int
    media_type: str | None = None
    digest: str | None = None
    extra: dict[str, Any] = field(default_factory=dict, repr=False)


@dataclass
class FileChange(Record):
    """One file of a diff."""

    path: str
    change: str
    from_: str | None = field(default=None, metadata={"json": "from"})
    extra: dict[str, Any] = field(default_factory=dict, repr=False)


@dataclass
class DiffRef(Record):
    """A diff between two workspace revisions, stored as an artifact (section 5.4)."""

    ref: str
    workspace: str
    base_revision: str
    revision: str
    bytes: int | None = None
    digest: str | None = None
    files: list[FileChange] | None = None
    extra: dict[str, Any] = field(default_factory=dict, repr=False)


@dataclass
class WorkspaceSpec(Record):
    """The workspace of a task (section 8.3): ``local`` works in ``root`` itself, ``disposable`` in a copy
    of it that the run's end discards. ``grants`` are the effects the run may cause in it."""

    kind: str
    root: str | None = None
    grants: list[str] | None = None
    options: dict[str, Any] | None = None
    extra: dict[str, Any] = field(default_factory=dict, repr=False)


def _absolute(root: str) -> str:
    """A relative path, against the current directory. The runtime may be on another system, so a path that is
    absolute by the rules of POSIX or of Windows stays as it is. So does one with a drive or a leading backslash
    that is not absolute (``C:x``, ``\\x``), and an empty one: the runtime refuses them, where a guess could mean
    another directory."""
    return root if re.match(r"[/\\]|[A-Za-z]:|\Z", root) else os.path.abspath(root)


def disposable(root: str | os.PathLike[str], *grants: str) -> WorkspaceSpec:
    """A disposable copy of the directory root, with the effects granted. A relative root is taken from the
    current directory of this process."""
    return WorkspaceSpec(kind="disposable", root=_absolute(os.fspath(root)), grants=list(grants) or None)


def local(root: str | os.PathLike[str], *grants: str) -> WorkspaceSpec:
    """The directory root itself, with the effects granted. A relative root is taken from the current directory
    of this process."""
    return WorkspaceSpec(kind="local", root=_absolute(os.fspath(root)), grants=list(grants) or None)


@dataclass
class WorkspaceHandle(Record):
    """The scoped workspace handle of one call (section 5.5)."""

    id: str
    kind: str
    revision: str
    grants: list[str] = field(default_factory=list)
    root: str | None = None
    extra: dict[str, Any] = field(default_factory=dict, repr=False)


@dataclass
class Budget(Record):
    """The budget of a run (section 9)."""

    max_steps: int | None = None
    max_tokens: int | None = None
    max_elapsed_ms: int | None = None
    max_cost_usd: float | None = None
    max_concurrency: int | None = None
    extra: dict[str, Any] = field(default_factory=dict, repr=False)


@dataclass
class BudgetRemaining(Record):
    """What is left of a budget, sent with a decide request (capability budget)."""

    steps: int | None = None
    tokens: int | None = None
    elapsed_ms: int | None = None
    cost_usd: float | None = None
    extra: dict[str, Any] = field(default_factory=dict, repr=False)


@dataclass
class Signal(Record):
    """A correction or constraint the host supplied (section 10.6)."""

    id: str
    input: Any = None
    extra: dict[str, Any] = field(default_factory=dict, repr=False)


_MISSING: Any = object()


@dataclass
class Task:
    """What a run is asked to do.

    ``goal`` is the task in words: it becomes the member ``task`` of the controller input, next to the
    members of ``input`` (which must then be an object or ``None``). Without a goal, ``input`` is the
    controller input verbatim. ``controller`` names a controller that the host serves several of.
    """

    goal: str = ""
    input: Any = None
    workspace: WorkspaceSpec | Mapping[str, Any] | None = None
    controller: str | None = None

    def controller_input(self) -> Any:
        """The controller input the task becomes."""
        if not self.goal:
            return encode(self.input)
        members: dict[str, Any] = {}
        if self.input is not None:
            value = encode(self.input)
            if not isinstance(value, dict):
                raise TypeError(f"the input of a task with a goal must be a JSON object, not {_json.kind(value)}")
            members.update(value)
        members["task"] = self.goal
        return members

    def to_json(self) -> dict[str, Any]:
        out: dict[str, Any] = {"input": self.controller_input()}
        if self.workspace is not None:
            out["workspace"] = encode(self.workspace)
        if self.controller:
            out["controller"] = self.controller
        return out


@dataclass
class HelloResult(Record):
    """The runtime's answer to ``hello``."""

    protocol: int
    runtime: PeerInfo
    capabilities: list[str]
    extra: dict[str, Any] = field(default_factory=dict, repr=False)


@dataclass
class RunSnapshot(Record):
    """The state of a run after start, cancel or resume: its ID, status and the last event's seq."""

    run: str
    status: str
    seq: int
    extra: dict[str, Any] = field(default_factory=dict, repr=False)


@dataclass
class SignalReceipt(Record):
    """The ID the runtime gave a signal and the seq of its ``signal.accepted`` event."""

    signal: str
    seq: int
    extra: dict[str, Any] = field(default_factory=dict, repr=False)


@dataclass
class ResolveResult(Record):
    """The outcome of ``resolve``."""

    run: str
    request: str
    status: str
    seq: int
    extra: dict[str, Any] = field(default_factory=dict, repr=False)


@dataclass
class PendingRequest(Record):
    """An approval or input request a run waits for (section 8.10). ``kind`` is ``approval`` or ``input``."""

    kind: str
    id: str
    seq: int = 0
    tool: str | None = None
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
    reason: str | None = None
    prompt: str | None = None
    schema: Any = None
    expires_at: str | None = None
    extra: dict[str, Any] = field(default_factory=dict, repr=False)


@dataclass
class RunResult(Record):
    """The result of a run (section 8.10). ``output`` is ``None`` unless the run completed with one."""

    run: str
    status: str
    output: Any = None
    diffs: list[DiffRef] = field(default_factory=list)
    evidence: list[BoundEvidence] = field(default_factory=list)
    usage: Usage = field(default_factory=Usage)
    error: Error | None = None
    pending: list[PendingRequest] = field(default_factory=list)
    extra: dict[str, Any] = field(default_factory=dict, repr=False)

    @property
    def final(self) -> bool:
        return Status.final(self.status)


@dataclass
class ArtifactChunk(Record):
    """One chunk of an artifact (section 8.11). ``encoding`` is ``utf8`` or ``base64``."""

    artifact: ArtifactRef
    offset: int
    next: int
    eof: bool
    encoding: str
    content: str
    extra: dict[str, Any] = field(default_factory=dict, repr=False)

    def data(self) -> bytes:
        """The chunk's bytes."""
        if self.encoding == "base64":
            return base64.b64decode(self.content, validate=True)
        return self.content.encode("utf-8")


def _artifact_digest(content: bytes) -> str:
    return "sha256:" + hashlib.sha256(content).hexdigest()


@dataclass(frozen=True)
class Response:
    """The answer to a pending request: :func:`allow` or :func:`deny` an approval request, :func:`value`
    for an input request."""

    decision: str | None = None
    reason: str | None = None
    identity: str | None = None
    value: Any = _MISSING

    def to_json(self) -> dict[str, Any]:
        if self.value is not _MISSING:
            if self.reason is not None:
                raise ValueError("an input response has no reason")
            out: dict[str, Any] = {"value": encode(self.value)}
        elif self.decision in (ALLOW, DENY):
            out = {"decision": self.decision}
            if self.reason is not None:
                out["reason"] = self.reason
        else:
            raise ValueError("an empty response; use allow(), deny() or value(...)")
        if self.identity is not None:
            out["identity"] = self.identity
        return out


def allow(*, reason: str | None = None, identity: str | None = None) -> Response:
    """Approve an approval request."""
    return Response(decision=ALLOW, reason=reason, identity=identity)


def deny(*, reason: str | None = None, identity: str | None = None) -> Response:
    """Deny an approval request."""
    return Response(decision=DENY, reason=reason, identity=identity)


def value(answer: Any, *, identity: str | None = None) -> Response:
    """Answer an input request with a value."""
    return Response(value=answer, identity=identity)
