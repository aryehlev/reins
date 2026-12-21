"""Revision 1.4: the run information a decide request carries (capability ``run_info``, section 6.1), what a host
provides after ``hello`` (host capability ``provide``, section 8.15), context builders and observers (section 7.9)
and artifacts created during a call (capability ``artifacts``, section 7.10).

* :class:`RunInfo` is ``DecideCall.run_info``: the run's tools, the chat features of its model roles, ``verify``,
  ``grants`` and the controller's options, as the runtime that sends the request resolved them. It is not stored
  with the run, so a request sent again after a recovery may carry another value.
* :class:`Provision` and :class:`Withdrawal` are the params of ``provide`` (:meth:`reins.aio.Client.provide`);
  :class:`ProvidedNames` is its answer.
* A **context builder** is an object with ``assemble(request)`` or a callable ``(request) -> ContextValue``; the
  runtime invokes it as ``context:<name>`` with a :class:`ContextRequest` before a model call of a run whose
  configuration names it. An **observer** is an object with ``observe(batch)`` or a callable ``(batch) -> None``;
  the runtime invokes it as ``observer:<name>`` with an :class:`ObserverBatch` of committed, redacted events.
* :class:`ArtifactPut` is an artifact a tool creates during its call (:func:`artifact_put` builds one from
  bytes, text or a JSON value).
"""

from __future__ import annotations

import asyncio
import base64
import hashlib
import threading
import time
from dataclasses import dataclass, field
from typing import Any, Awaitable, Callable, Mapping

from . import _json, _schema
from ._record import Record, encode
from .chat import ChatRequest
from .config import Verify
from .errors import Code, Error
from .events import ContextItem, Event
from .types import ArtifactChunk, ArtifactRef, NamedItem, ProvidedController, ProvidedModel, ToolSpec, WorkspaceHandle

__all__ = [
    "RoleFeatures",
    "RunInfo",
    "Provision",
    "Withdrawal",
    "ProvidedNames",
    "provide_params",
    "ContextRequest",
    "ContextValue",
    "ObserverBatch",
    "ArtifactKind",
    "ArtifactPut",
    "artifact_put",
    "WorkerArtifactParams",
    "CallArtifacts",
    "DEFAULT_ARTIFACT_READ",
    "MAX_ARTIFACT_READ",
]

#: The bytes an artifact read returns when it names no limit (section 7.10).
DEFAULT_ARTIFACT_READ = 65536
#: The most bytes one artifact read may ask for (section 7.10).
MAX_ARTIFACT_READ = 1 << 20


# --- run information -----------------------------------------------------------------------------------------


@dataclass
class RoleFeatures(Record):
    """The chat features (:class:`reins.ChatFeature`) of one model role: those that every binding of the role
    supports, the primary and every fallback."""

    role: str
    features: list[str] = field(default_factory=list)
    extra: dict[str, Any] = field(default_factory=dict, repr=False)


@dataclass
class RunInfo(Record):
    """The member ``run_info`` of a decide request (capability ``run_info``, section 6.1, revision 1.4): the run
    as the runtime that sends the request resolved it. ``tools`` are in the order of ``config.tools`` (a tool the
    runtime could not resolve is absent); ``models`` has one entry per model role; ``verify`` is
    ``config.verify``; ``grants`` is ``config.grants`` (``[]`` when absent); ``options`` is
    ``config.controller.options``. It is computed when the run becomes active and never stored: a controller must
    not let it change the actions it asked for before (a script's journal does not record it)."""

    tools: list[ToolSpec] = field(default_factory=list)
    models: list[RoleFeatures] = field(default_factory=list)
    grants: list[str] = field(default_factory=list)
    verify: Verify | None = None
    options: dict[str, Any] | None = None
    extra: dict[str, Any] = field(default_factory=dict, repr=False)

    def tool(self, name: str) -> ToolSpec | None:
        """The spec of the run's tool with the name, or None."""
        for spec in self.tools:
            if spec.name == name:
                return spec
        return None

    def has_tool(self, name: str) -> bool:
        """Whether the run has the tool."""
        return self.tool(name) is not None

    def tool_names(self) -> list[str]:
        """The names of the run's tools, in their order."""
        return [spec.name for spec in self.tools]

    def features(self, role: str) -> list[str] | None:
        """The chat features of the model role; None when the run has no such role."""
        for entry in self.models:
            if entry.role == role:
                return list(entry.features or [])
        return None

    def supports(self, role: str, feature: str) -> bool:
        """Whether the model role supports the chat feature (:class:`reins.ChatFeature`)."""
        return feature in (self.features(role) or [])

    def verify_require(self) -> list[str]:
        """The evidence names the verification gate requires; empty without a gate."""
        return list(self.verify.require) if self.verify is not None else []


# --- provide -------------------------------------------------------------------------------------------------

_KINDS = ("controllers", "tools", "models", "policies", "context_builders", "observers")


@dataclass
class Provision(Record):
    """What a host adds with ``provide`` (``HostProvision``, section 8.15): an item whose kind and name the host
    already provides replaces it. Context builders and observers are served as the adapter capabilities
    ``context:<name>`` and ``observer:<name>``."""

    controllers: list[ProvidedController] | None = None
    tools: list[ToolSpec] | None = None
    models: list[ProvidedModel] | None = None
    policies: list[NamedItem] | None = None
    context_builders: list[NamedItem] | None = None
    observers: list[NamedItem] | None = None
    extra: dict[str, Any] = field(default_factory=dict, repr=False)

    def empty(self) -> bool:
        """Whether the provision adds nothing."""
        return not any(getattr(self, kind) for kind in _KINDS)

    def to_json(self) -> dict[str, Any]:
        """The lists that are not empty."""
        out = super().to_json()
        return {key: value for key, value in out.items() if not (key in _KINDS and value == [])}


@dataclass
class Withdrawal(Record):
    """The names a host stops providing with ``provide`` (``HostWithdrawal``, section 8.15), per kind. A name the
    host does not provide is ignored."""

    controllers: list[str] | None = None
    tools: list[str] | None = None
    models: list[str] | None = None
    policies: list[str] | None = None
    context_builders: list[str] | None = None
    observers: list[str] | None = None
    extra: dict[str, Any] = field(default_factory=dict, repr=False)

    def empty(self) -> bool:
        """Whether the withdrawal names nothing."""
        return not any(getattr(self, kind) for kind in _KINDS)

    def to_json(self) -> dict[str, Any]:
        """The lists that are not empty, each without repeats."""
        out: dict[str, Any] = {}
        for kind in _KINDS:
            names = getattr(self, kind)
            if names:
                out[kind] = list(dict.fromkeys(names))
        return out


@dataclass
class ProvidedNames(Record):
    """The names a host connection provides after a ``provide``, per kind, each list sorted (``ProvideResult``)."""

    controllers: list[str] = field(default_factory=list)
    tools: list[str] = field(default_factory=list)
    models: list[str] = field(default_factory=list)
    policies: list[str] = field(default_factory=list)
    context_builders: list[str] = field(default_factory=list)
    observers: list[str] = field(default_factory=list)
    extra: dict[str, Any] = field(default_factory=dict, repr=False)


def provide_params(provision: Provision | None = None, withdrawal: Withdrawal | None = None) -> dict[str, Any]:
    """The params of ``provide``: the provision and the withdrawal that are not empty. Both empty is
    ``invalid_message``: a ``provide`` changes something (``ProvideParams`` has at least one member)."""
    params: dict[str, Any] = {}
    if provision is not None and not provision.empty():
        params["provides"] = provision.to_json()
    if withdrawal is not None and not withdrawal.empty():
        params["withdraw"] = withdrawal.to_json()
    if not params:
        raise Error(Code.INVALID_MESSAGE, "a provide needs something to provide or to withdraw", data={"path": "/params"})
    return params


# --- context builders and observers --------------------------------------------------------------------------


@dataclass
class ContextRequest:
    """One ``invoke`` of a served context builder (``ContextArgs``, section 7.9): the model action to assemble the
    context for. ``args`` are the action's args, usually a :class:`reins.chat.ChatRequest` (:meth:`chat`);
    ``max_tokens`` and ``max_bytes`` are ``config.context.max_tokens`` and ``max_bytes`` (None when absent);
    ``options`` are ``config.context.options``; ``workspace`` is the run's default workspace with at most the
    grant ``fs.read`` (None when the run may not read it): a builder never writes. ``deadline`` is on the
    :func:`time.monotonic` clock."""

    id: str
    run: str
    builder: str
    role: str
    args: dict[str, Any]
    deadline: float
    effect: str | None = None
    max_tokens: int | None = None
    max_bytes: int | None = None
    options: Any = None
    workspace: WorkspaceHandle | None = None
    cancelled: threading.Event = field(default_factory=threading.Event, repr=False, compare=False)

    @classmethod
    def from_invoke(cls, message: Mapping[str, Any], builder: str, deadline: float) -> "ContextRequest":
        """The request of an ``invoke`` of ``context:<builder>`` whose args validate against ``ContextArgs``."""
        args = message.get("args") or {}
        handles = message.get("handles") or {}
        workspace = handles.get("workspace")
        return cls(
            id=message.get("id", ""),
            run=message.get("run", ""),
            builder=builder,
            role=args.get("role", ""),
            args=args.get("args") or {},
            deadline=deadline,
            effect=message.get("effect"),
            max_tokens=args.get("max_tokens"),
            max_bytes=args.get("max_bytes"),
            options=message.get("options"),
            workspace=WorkspaceHandle.from_json(workspace) if isinstance(workspace, dict) else None,
        )

    def chat(self) -> ChatRequest:
        """The args read as the canonical chat request."""
        return ChatRequest.from_json(self.args)

    def remaining(self) -> float:
        """Seconds left before the deadline."""
        return max(0.0, self.deadline - time.monotonic())


@dataclass
class ContextValue(Record):
    """What a context builder returns (section 7.9): the assembled ``args`` of the model call (a JSON object,
    which must stay a chat request when it was one: a :class:`reins.chat.ChatRequest` or a dict), the ``items``
    the builder considered, as the event ``context.assembled`` reports them, and the estimated size in tokens."""

    args: Any = field(default_factory=dict)
    items: list[ContextItem] = field(default_factory=list)
    tokens: int | None = None
    extra: dict[str, Any] = field(default_factory=dict, repr=False)


@dataclass
class ObserverBatch:
    """One ``invoke`` of a served observer (``ObserverArgs``, section 7.9): committed, redacted events of one run,
    oldest first and never empty, and ``dropped``, the events of the run dropped since the previous batch because
    the runtime's queue was full (0 for none). An observer cannot change a run; an error is logged by the runtime
    and the batch is not sent again."""

    id: str
    run: str
    observer: str
    events: list[Event]
    deadline: float
    dropped: int = 0
    cancelled: threading.Event = field(default_factory=threading.Event, repr=False, compare=False)

    @classmethod
    def from_invoke(cls, message: Mapping[str, Any], observer: str, deadline: float) -> "ObserverBatch":
        """The batch of an ``invoke`` of ``observer:<observer>`` whose args validate against ``ObserverArgs``."""
        args = message.get("args") or {}
        dropped = args.get("dropped")
        return cls(
            id=message.get("id", ""),
            run=message.get("run", ""),
            observer=observer,
            events=[Event.from_json(item) for item in args.get("events") or []],
            deadline=deadline,
            dropped=dropped if isinstance(dropped, int) and not isinstance(dropped, bool) else 0,
        )


# --- artifacts -----------------------------------------------------------------------------------------------


class ArtifactKind:
    """The kinds of an artifact a host or a worker creates (section 7.10): never ``diff``, which only the runtime
    creates from a workspace."""

    #: One JSON text.
    JSON = "json"
    #: UTF-8 text.
    TEXT = "text"
    #: UTF-8 text, a log.
    LOG = "log"
    #: Bytes, sent as base64.
    BINARY = "binary"

    ALL = (JSON, TEXT, LOG, BINARY)


@dataclass
class ArtifactPut(Record):
    """An artifact a host or a worker creates during a call (``ArtifactPut``, section 7.10). ``encoding`` is
    ``utf8`` (None means ``utf8``: ``content`` is the text itself) or ``base64``, which ``binary`` requires. Build
    it with :func:`artifact_put`."""

    kind: str
    content: str
    encoding: str | None = None
    media_type: str | None = None
    extra: dict[str, Any] = field(default_factory=dict, repr=False)

    def data(self) -> bytes:
        """The artifact's bytes."""
        if self.encoding == "base64":
            return base64.b64decode(self.content, validate=True)
        return self.content.encode("utf-8")


def artifact_put(kind: str, content: Any, media_type: str | None = None) -> ArtifactPut:
    """An artifact of ``kind`` (:class:`ArtifactKind`):

    * ``json``: a JSON text (``str`` or ``bytes``, which must parse) or any other value, written as its JSON text;
    * ``text`` and ``log``: ``str``, or ``bytes`` that are UTF-8;
    * ``binary``: ``bytes``, sent as base64.

    Anything else is ``invalid_message``. ``media_type``, when given, must not be empty."""
    if media_type is not None and (not isinstance(media_type, str) or media_type == ""):
        raise Error(Code.INVALID_MESSAGE, "the media type of an artifact is a non-empty string", data={"path": "/media_type"})
    if kind == ArtifactKind.JSON:
        if isinstance(content, (bytes, bytearray)):
            try:
                content = bytes(content).decode("utf-8")
            except UnicodeDecodeError:
                raise Error(Code.INVALID_MESSAGE, "a json artifact is UTF-8", data={"path": "/content"}) from None
        if isinstance(content, str):
            try:
                _json.parse_strict(content.encode("utf-8"))
            except _json.Malformed as exc:
                raise Error(Code.INVALID_MESSAGE, f"a json artifact is one JSON text: {exc}", data={"path": "/content"}) from None
            text = content
        else:
            try:
                text = _json.dumps_text(encode(content))
            except (TypeError, ValueError, RecursionError) as exc:
                raise Error(Code.INVALID_MESSAGE, f"the json artifact cannot be encoded: {exc}", data={"path": "/content"}) from None
        return ArtifactPut(kind, text, None, media_type)
    if kind in (ArtifactKind.TEXT, ArtifactKind.LOG):
        if isinstance(content, (bytes, bytearray)):
            try:
                content = bytes(content).decode("utf-8")
            except UnicodeDecodeError:
                raise Error(Code.INVALID_MESSAGE, f"a {kind} artifact is UTF-8; use binary", data={"path": "/content"}) from None
        if not isinstance(content, str):
            raise Error(Code.INVALID_MESSAGE, f"a {kind} artifact is text, not {type(content).__name__}", data={"path": "/content"})
        return ArtifactPut(kind, content, None, media_type)
    if kind == ArtifactKind.BINARY:
        if not isinstance(content, (bytes, bytearray, memoryview)):
            raise Error(Code.INVALID_MESSAGE, f"a binary artifact is bytes, not {type(content).__name__}", data={"path": "/content"})
        return ArtifactPut(kind, base64.b64encode(bytes(content)).decode("ascii"), "base64", media_type)
    raise Error(
        Code.INVALID_MESSAGE,
        f"kind: {_json.dumps_text(kind) if isinstance(kind, str) else type(kind).__name__} is not one of "
        + ", ".join(ArtifactKind.ALL),
        data={"path": "/kind"},
    )


@dataclass
class WorkerArtifactParams(Record):
    """The params of the worker request ``artifact`` (section 7.10): ``invoke``, the request in flight the read
    belongs to, and the artifact; ``run`` None means the run of the request, ``offset`` None means 0 and ``limit``
    None means :data:`DEFAULT_ARTIFACT_READ` (at most :data:`MAX_ARTIFACT_READ`; 0 returns the descriptor
    only)."""

    invoke: str
    ref: str
    run: str | None = None
    offset: int | None = None
    limit: int | None = None
    extra: dict[str, Any] = field(default_factory=dict, repr=False)


def _segment(value: str) -> str:
    from ._http import segment

    return segment(value)


def lease_artifact_read(worker_path: str, lease: str, params: WorkerArtifactParams) -> tuple[str, str]:
    """The lease step ``artifact_read`` (section 11.6): ``GET <worker path>/leases/<lease>/artifacts/<ref>`` with
    ``offset``, ``limit`` and ``run`` in the query, in that order, when given. Returns the method and the target."""
    target = f"{worker_path}/leases/{_segment(lease)}/artifacts/{_segment(params.ref)}"
    query: list[str] = []
    if params.offset is not None:
        query.append(f"offset={int(params.offset)}")
    if params.limit is not None:
        query.append(f"limit={int(params.limit)}")
    if params.run is not None:
        query.append(f"run={_segment(params.run)}")
    return "GET", target + ("?" + "&".join(query) if query else "")


def lease_artifact_put(worker_path: str, lease: str, put: ArtifactPut) -> tuple[str, str, dict[str, Any]]:
    """The lease step ``artifact_put`` (section 11.6): ``POST <worker path>/leases/<lease>/artifacts`` with the
    :class:`ArtifactPut` as the body. Returns the method, the target and the body."""
    return "POST", f"{worker_path}/leases/{_segment(lease)}/artifacts", put.to_json()



# --- artifacts of a call in flight ---------------------------------------------------------------------------

#: The params of a put, without ``invoke``, to the result (an ``ArtifactRef`` as JSON).
PutArtifact = Callable[[dict[str, Any]], Awaitable[Any]]
#: ``(ref, run, offset, limit)`` to the result (an ``ArtifactResult`` as JSON).
ReadArtifact = Callable[[str, "str | None", "int | None", "int | None"], Awaitable[Any]]


class CallArtifacts:
    """The artifacts of one request in flight (section 7.10, revision 1.4): ``call.artifacts`` of a served tool
    (:class:`reins.ToolCall`) and of a served controller (:class:`reins.DecideCall`, which reads but creates
    none). It is valid while the handler runs.

    * On the host connection :meth:`put` is the host operation ``put_artifact`` naming the call's invoke (host
      capability ``artifacts``; the runtime answers ``unsupported_capability`` without it) and :meth:`read` the
      host operation ``artifact`` (section 8.11).
    * A worker on a pipe sends the worker requests ``put_artifact`` and ``artifact`` once the worker capability
      ``artifacts`` is negotiated, which :mod:`reins.worker` does when the runtime offers it; before, both fail
      with ``unsupported_capability`` (``data.capability`` ``artifacts``) without sending anything.
    * A remote worker (:func:`reins.worker.serve_http`, :func:`reins.aio.connect_http`) uses the lease steps
      ``artifact_put`` and ``artifact_read`` of the request's lease (section 11.6).

    The runtime bounds what a call may put and read (``artifacts.*`` settings): over a bound it answers
    ``validation_failed`` with ``data.reason`` ``too_large`` or ``too_many``, ``data.limit``, ``data.bound`` and,
    for ``too_large``, ``data.size``. A read of an artifact the request does not name, which the call did not
    create, is ``not_found``. The coroutine methods run on the connection's event loop; a handler that runs in a
    thread (a plain function) uses the ``*_sync`` methods, which block until the answer."""

    def __init__(
        self,
        invoke: str,
        run: str,
        *,
        create: bool,
        put: PutArtifact,
        read: ReadArtifact,
        loop: Any = None,
    ):
        #: The request in flight the artifacts belong to: the invoke or decide request's id on its connection
        #: (on the host connection, ``<run>/<call>``); over HTTP the lease.
        self.invoke = invoke
        #: The run of the request.
        self.run = run
        #: Whether the request may create artifacts: a tool's invoke may, a decide request may not.
        self.create = create
        self._put = put
        self._read = read
        self._loop = loop

    async def put(self, put: ArtifactPut) -> ArtifactRef:
        """Create the artifact (:func:`artifact_put` builds one); its descriptor. Putting the same content twice
        gives the same reference (artifacts are content-addressed). A kind a peer may not create (``diff``) or
        a put that does not validate is ``invalid_message`` with ``data.path``, before anything is sent."""
        if not isinstance(put, ArtifactPut):
            raise TypeError(f"put takes an ArtifactPut (reins.artifact_put builds one), not {type(put).__name__}")
        if not self.create:
            raise Error(
                Code.CONFLICT,
                "a decide request reads artifacts but creates none",
                data={"reason": "not_in_flight", "invoke": self.invoke},
            )
        params = put.to_json()
        issues = _schema.default().issues(
            _schema.definition("adapter.schema.json", "PutArtifactParams"), {"invoke": self.invoke, **params}
        )
        if issues:
            first = issues[0]
            raise Error(Code.INVALID_MESSAGE, f"the artifact put is not valid: {first.path or 'the params'}: {first.reason}", data={"path": first.path})
        return ArtifactRef.from_json(await self._put(params))

    async def put_value(self, kind: str, content: Any, media_type: str | None = None) -> ArtifactRef:
        """:meth:`put` of :func:`artifact_put` ``(kind, content, media_type)``."""
        return await self.put(artifact_put(kind, content, media_type))

    async def read(self, ref: str, *, run: str | None = None, offset: int | None = None, limit: int | None = None) -> ArtifactChunk:
        """One chunk of an artifact of the request's run, or of ``run`` when it is a descendant (section 7.10):
        ``offset`` None means 0, ``limit`` None means :data:`DEFAULT_ARTIFACT_READ` (at most
        :data:`MAX_ARTIFACT_READ`; 0 reads the descriptor only)."""
        if limit is not None and (isinstance(limit, bool) or not isinstance(limit, int) or not 0 <= limit <= MAX_ARTIFACT_READ):
            raise Error(Code.INVALID_MESSAGE, f"limit is 0 to {MAX_ARTIFACT_READ}", data={"path": "/limit"})
        if offset is not None and (isinstance(offset, bool) or not isinstance(offset, int) or offset < 0):
            raise Error(Code.INVALID_MESSAGE, "offset is an integer, at least 0", data={"path": "/offset"})
        return ArtifactChunk.from_json(await self._read(ref, run, offset, limit))

    async def read_all(self, ref: str, *, run: str | None = None) -> tuple[bytes, ArtifactRef]:
        """A whole artifact, read in chunks of :data:`MAX_ARTIFACT_READ` bytes, checked against its descriptor
        (size and digest; a mismatch is ``internal`` with ``data.reason`` ``artifact_mismatch``). Every chunk
        counts toward the runtime's ``artifacts.call_reads``."""
        content = bytearray()
        offset = 0
        while True:
            chunk = await self.read(ref, run=run, offset=offset, limit=MAX_ARTIFACT_READ)
            data = chunk.data()
            if chunk.offset != offset or len(data) != chunk.next - chunk.offset:
                raise Error(Code.INTERNAL, f"the artifact {ref} was read at {offset} but its chunk runs from {chunk.offset} to {chunk.next}", data={"ref": ref, "reason": "artifact_mismatch"})
            content += data
            if chunk.eof:
                digest = chunk.artifact.digest
                if len(content) != chunk.artifact.bytes or (digest and digest != "sha256:" + hashlib.sha256(content).hexdigest()):
                    raise Error(Code.INTERNAL, f"the artifact {ref} does not match its descriptor", data={"ref": ref, "reason": "artifact_mismatch"})
                return bytes(content), chunk.artifact
            if chunk.next <= offset:
                raise Error(Code.INTERNAL, "the artifact read made no progress", data={"ref": ref, "reason": "artifact_mismatch"})
            offset = chunk.next

    def _blocking(self, coroutine: Any) -> Any:
        loop = self._loop
        if loop is None:
            coroutine.close()
            raise RuntimeError("these artifacts have no event loop")
        try:
            running = asyncio.get_running_loop()
        except RuntimeError:
            running = None
        if running is loop:
            coroutine.close()
            raise RuntimeError("a coroutine handler awaits put, read and read_all; the *_sync methods are for handlers that run in a thread")
        return asyncio.run_coroutine_threadsafe(coroutine, loop).result()

    def put_sync(self, put: ArtifactPut) -> ArtifactRef:
        """:meth:`put` from a handler that runs in a thread."""
        return self._blocking(self.put(put))

    def put_value_sync(self, kind: str, content: Any, media_type: str | None = None) -> ArtifactRef:
        """:meth:`put_value` from a handler that runs in a thread."""
        return self._blocking(self.put_value(kind, content, media_type))

    def read_sync(self, ref: str, *, run: str | None = None, offset: int | None = None, limit: int | None = None) -> ArtifactChunk:
        """:meth:`read` from a handler that runs in a thread."""
        return self._blocking(self.read(ref, run=run, offset=offset, limit=limit))

    def read_all_sync(self, ref: str, *, run: str | None = None) -> tuple[bytes, ArtifactRef]:
        """:meth:`read_all` from a handler that runs in a thread."""
        return self._blocking(self.read_all(ref, run=run))

    def __repr__(self) -> str:
        return f"CallArtifacts(invoke={self.invoke!r}, run={self.run!r}, create={self.create})"
