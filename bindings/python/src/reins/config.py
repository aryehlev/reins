"""The run configuration (section 9)."""

from __future__ import annotations

from dataclasses import dataclass, field
from typing import TYPE_CHECKING, Any, Mapping, Sequence

from ._record import Record, encode
from .types import ALLOW, DENY, DEFER, Budget, NamedItem, ProvidedController, ProvidedModel, ToolSpec

if TYPE_CHECKING:  # pragma: no cover
    from .served import ModelProvider, Policy

__all__ = [
    "RunConfig",
    "ControllerSpec",
    "builtin",
    "hosted",
    "from_worker",
    "ModelTarget",
    "ModelBinding",
    "served_model",
    "anthropic",
    "openai",
    "replay",
    "env_from",
    "WorkerProvides",
    "Worker",
    "remote_worker",
    "PolicyRule",
    "PolicyConfig",
    "static_policy",
    "host_policy",
    "served_policy",
    "Verify",
    "ContextSettings",
    "Deadlines",
    "ALLOW",
    "DENY",
    "DEFER",
]


@dataclass
class ControllerSpec(Record):
    """Which controller runs: ``builtin`` (with options), ``host`` (served by the host) or ``worker``."""

    kind: str
    name: str
    worker: str | None = None
    options: dict[str, Any] | None = None
    extra: dict[str, Any] = field(default_factory=dict, repr=False)


def builtin(name: str, options: Mapping[str, Any] | None = None) -> ControllerSpec:
    """A controller built into the runtime, such as ``coding.repair``."""
    return ControllerSpec(kind="builtin", name=name, options=dict(options) if options is not None else None)


def hosted(name: str) -> ControllerSpec:
    """A controller the host serves on its connection."""
    return ControllerSpec(kind="host", name=name)


def from_worker(name: str, worker: str) -> ControllerSpec:
    """A controller a worker of the run configuration serves."""
    return ControllerSpec(kind="worker", name=name, worker=worker)


@dataclass
class ModelTarget(Record):
    """A fallback target of a model role."""

    provider: str
    model: str | None = None
    options: dict[str, Any] | None = None
    extra: dict[str, Any] = field(default_factory=dict, repr=False, kw_only=True)


@dataclass
class ModelBinding(ModelTarget):
    """What serves a model role. ``fallback`` holds the targets to try next, which may be bindings without
    fallbacks of their own. ``served`` is a model the host serves under the name ``provider``; the composition
    API (:class:`reins.Agent`) serves it on its connection, also when the binding is a fallback."""

    fallback: list[ModelTarget] | None = None
    served: Any = field(default=None, repr=False, compare=False, kw_only=True)

    def to_json(self) -> dict[str, Any]:
        out = Record.to_json(self)
        out.pop("served", None)
        return out


def served_model(provider: str, model: "ModelProvider") -> ModelBinding:
    """A model the host serves as ``provider``."""
    return ModelBinding(provider=provider, served=model)


def anthropic(model: str) -> ModelBinding:
    """A model of the built-in ``anthropic`` provider."""
    return ModelBinding(provider="anthropic", model=model)


def openai(model: str, base_url: str) -> ModelBinding:
    """A model of the built-in OpenAI-compatible provider at base_url, which the runtime's endpoint
    allowlist must list (``allow_endpoints`` of :func:`reins.aio.connect`)."""
    return ModelBinding(provider="openai", model=model, options={"base_url": base_url})


def replay(provider: str) -> ModelBinding:
    """A replay provider of the runtime's settings (``models.replay``)."""
    return ModelBinding(provider=provider)


def env_from(name: str) -> dict[str, str]:
    """A worker environment value copied from the runtime's environment, which the runtime allows only for
    the names of ``allow_env_from`` (``--allow-env-from``)."""
    return {"from": name}


@dataclass
class WorkerProvides(Record):
    """What a worker serves, for a worker without a handshake."""

    #: Controllers the worker serves; an item's ``capabilities`` needs the worker capability ``provide``
    #: (revision 1.4).
    controllers: list[ProvidedController] | None = None
    tools: list[ToolSpec] | None = None
    #: Models the worker serves; an item's ``features`` needs the worker capability ``provide`` (revision 1.4).
    models: list[ProvidedModel] | None = None
    #: Policies the worker serves (revision 1.4); they need the host capability ``worker_policies``.
    policies: list[NamedItem] | None = None
    #: Context builders the worker serves as ``context:<name>`` (section 7.9, revision 1.4); with the worker
    #: capability ``provide``.
    context_builders: list[NamedItem] | None = None
    #: Observers the worker serves as ``observer:<name>`` (section 7.9, revision 1.4); with the worker capability
    #: ``provide``.
    observers: list[NamedItem] | None = None
    extra: dict[str, Any] = field(default_factory=dict, repr=False)


@dataclass
class Worker(Record):
    """A worker of the run (section 9): a process the runtime starts from ``command`` (kind ``process``, the
    default), or with ``kind="remote"`` a remote worker that announces itself to the runtime's HTTP endpoint
    under this entry's name and leases its requests (section 11.6; :func:`remote_worker`). ``env`` maps
    each variable of a process to a literal string or to :func:`env_from` ``(NAME)``; nothing else of the
    runtime's environment reaches the worker."""

    command: list[str] | None = None
    handshake: bool | None = None
    env: dict[str, Any] | None = None
    provides: WorkerProvides | None = None
    kind: str | None = None
    extra: dict[str, Any] = field(default_factory=dict, repr=False)


def remote_worker() -> Worker:
    """The ``workers`` entry of a remote worker: ``{"kind": "remote"}`` (section 11.6)."""
    return Worker(kind="remote")


@dataclass
class PolicyRule(Record):
    """A rule of a static policy; the first rule that matches decides."""

    decision: str
    tool: str | None = None
    effect: str | None = None
    paths: list[str] | None = None
    deadline_ms: int | None = None
    extra: dict[str, Any] = field(default_factory=dict, repr=False)


@dataclass
class PolicyConfig:
    """The policy of a run: static (``default`` and ``rules``), served by the host (``host``) or served by a
    worker of the run (``worker`` and ``name``, revision 1.4)."""

    default: str = DENY
    rules: list[PolicyRule] = field(default_factory=list)
    host: str | None = None
    served: Any = field(default=None, repr=False, compare=False)
    #: The key in ``workers`` of the worker that serves the policy ``name`` (:func:`worker_policy`).
    worker: str | None = None
    name: str | None = None

    def to_json(self) -> dict[str, Any]:
        if self.worker:
            return {"kind": "worker", "worker": self.worker, "name": self.name}
        if self.host:
            return {"kind": "host", "name": self.host}
        out: dict[str, Any] = {"default": self.default or DENY}
        if self.rules:
            out["rules"] = [encode(rule) for rule in self.rules]
        return out

    @classmethod
    def from_json(cls, value: Mapping[str, Any]) -> "PolicyConfig":
        if value.get("kind") == "host":
            return cls(host=value.get("name"))
        if value.get("kind") == "worker":
            return cls(worker=value.get("worker"), name=value.get("name"))
        return cls(
            default=value.get("default", DENY),
            rules=[PolicyRule.from_json(rule) for rule in value.get("rules", [])],
        )


def static_policy(default: str, *rules: PolicyRule) -> PolicyConfig:
    """A static policy: the first matching rule decides, else ``default``."""
    return PolicyConfig(default=default, rules=list(rules))


def host_policy(name: str) -> PolicyConfig:
    """A policy the host serves under name (it must serve it on its connection)."""
    return PolicyConfig(host=name)


def served_policy(name: str, policy: "Policy") -> PolicyConfig:
    """A policy the host serves under name; the composition API serves it on its connection."""
    return PolicyConfig(host=name, served=policy)


def worker_policy(worker: str, name: str) -> PolicyConfig:
    """The policy ``name`` that the worker ``worker`` (its key in the run's ``workers``) serves: ``{"kind":
    "worker", "worker": ..., "name": ...}`` (protocol sections 7.8 and 9, revision 1.4). The worker is a process
    worker or a remote worker that provides the policy under the worker capability ``policies``
    (:mod:`reins.worker`, or ``policies=`` of :func:`reins.aio.connect_http`). Its policy queries are ``invoke``
    requests of ``policy:<name>`` on the worker's connection, or leased to a remote worker; an error, or no
    answer within the query's deadline, counts as deny. It needs the host capability ``worker_policies``, which
    a client offers on a pipe unless given capabilities say otherwise and which is always in effect over HTTP;
    without it ``start`` fails with ``unsupported_capability``."""
    return PolicyConfig(worker=worker, name=name)


@dataclass
class Verify(Record):
    """The verification gate: evidence names that must have passed before ``finish``."""

    require: list[str]
    extra: dict[str, Any] = field(default_factory=dict, repr=False)


@dataclass
class ContextSettings(Record):
    """Context assembly settings (section 9)."""

    builder: str | None = None
    max_tokens: int | None = None
    max_bytes: int | None = None
    options: dict[str, Any] | None = None
    extra: dict[str, Any] = field(default_factory=dict, repr=False)


@dataclass
class Deadlines(Record):
    """Per-call deadlines in milliseconds."""

    decide_ms: int | None = None
    model_ms: int | None = None
    tool_ms: int | None = None
    extra: dict[str, Any] = field(default_factory=dict, repr=False)


@dataclass
class RunConfig:
    """The run configuration (section 9). ``extensions`` are top-level members whose names start with
    ``x_``. Every field takes the dataclass of this module or the equivalent JSON object."""

    controller: ControllerSpec | Mapping[str, Any]
    models: Mapping[str, ModelBinding | Mapping[str, Any]] | None = None
    tools: Sequence[str] | None = None
    workers: Mapping[str, Worker | Mapping[str, Any]] | None = None
    policy: PolicyConfig | Mapping[str, Any] | None = None
    verify: Verify | Mapping[str, Any] | None = None
    context: ContextSettings | Mapping[str, Any] | None = None
    budget: Budget | Mapping[str, Any] | None = None
    grants: Sequence[str] | None = None
    deadlines: Deadlines | Mapping[str, Any] | None = None
    version: int = 1
    extensions: dict[str, Any] = field(default_factory=dict)

    def to_json(self) -> dict[str, Any]:
        out: dict[str, Any] = {"version": self.version or 1, "controller": encode(self.controller)}
        members = {
            "models": self.models,
            "tools": list(self.tools) if self.tools is not None else None,
            "workers": self.workers,
            "policy": self.policy,
            "verify": self.verify,
            "context": self.context,
            "budget": self.budget,
            "grants": list(self.grants) if self.grants is not None else None,
            "deadlines": self.deadlines,
        }
        for name, member in members.items():
            if member is not None:
                out[name] = encode(member)
        for name, member in self.extensions.items():
            if not name.startswith("x_"):
                raise ValueError(f"the extension member {name!r} of a run configuration must start with x_")
            out[name] = encode(member)
        return out

    @classmethod
    def from_json(cls, value: Mapping[str, Any]) -> "RunConfig":
        return cls(
            controller=ControllerSpec.from_json(value["controller"]),
            models={role: ModelBinding.from_json(binding) for role, binding in value["models"].items()}
            if "models" in value
            else None,
            tools=list(value["tools"]) if "tools" in value else None,
            workers={name: Worker.from_json(worker) for name, worker in value["workers"].items()}
            if "workers" in value
            else None,
            policy=PolicyConfig.from_json(value["policy"]) if "policy" in value else None,
            verify=Verify.from_json(value["verify"]) if "verify" in value else None,
            context=ContextSettings.from_json(value["context"]) if "context" in value else None,
            budget=Budget.from_json(value["budget"]) if "budget" in value else None,
            grants=list(value["grants"]) if "grants" in value else None,
            deadlines=Deadlines.from_json(value["deadlines"]) if "deadlines" in value else None,
            version=value.get("version", 1),
            extensions={name: member for name, member in value.items() if name.startswith("x_")},
        )
