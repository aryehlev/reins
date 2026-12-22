"""Composition: an :class:`Agent` puts a model, tools, a loop, a verification gate, a policy and a store
together into the run configuration of each run it starts, and serves what those parts need.

::

    agent = reins.Agent(
        model=reins.anthropic("model-a"),
        context=coding.repo_context(),
        tools=tools.combine(tools.editing(), tools.host(lint)),
        loop=coding.repair(max_repairs=2),
        verify=coding.require("parity"),
        policy=reins.static_policy(reins.ALLOW),
        grants=[reins.Effect.FS_READ, reins.Effect.FS_WRITE, reins.Effect.EXEC],
        store=reins.sqlite_store("runs.db"),
        max_steps=24,
    )
    async with agent:
        run = await agent.start(reins.Task(goal="Make add() add.", workspace=reins.disposable("repo")))
        result = await run.wait()

This mirrors the Go binding's ``reins.New(reins.Config{...})``. The agent is asynchronous (it is built on
:mod:`reins.aio`).
"""

from __future__ import annotations

import asyncio
import inspect
from dataclasses import dataclass, field, replace
from typing import Any, Callable, Iterable, Mapping, Sequence

from . import _http, aio
from .config import (
    ContextSettings,
    ControllerSpec,
    Deadlines,
    ModelBinding,
    PolicyConfig,
    RunConfig,
    Verify,
    Worker,
    builtin,
    from_worker,
    hosted,
)
from .errors import Code, Error
from .events import EventsPage
from .script import Script
from .types import (
    BASE_CAPABILITIES,
    ArtifactChunk,
    ArtifactRef,
    Budget,
    DiffRef,
    ResolveResult,
    Response,
    RunResult,
    RunSnapshot,
    SignalReceipt,
    Task,
)
from .vdiff import VerifiedDiff

__all__ = [
    "Agent",
    "Loop",
    "Run",
    "ToolSet",
    "builtin_loop",
    "host_loop",
    "worker_loop",
    "memory_store",
    "sqlite_store",
]


def memory_store() -> str:
    """The runtime's in-memory store (its default): runs end with the runtime process."""
    return "memory"


def sqlite_store(path: str) -> str:
    """A SQLite store at path: runs survive the runtime process and can be resumed by another one."""
    return "sqlite:" + str(path)


def _same_served(a: Any, b: Any) -> bool:
    """Whether two served implementations are the same one: one object, or two tools or scripts made alike from
    one function."""
    if a is b:
        return True
    if inspect.ismethod(a) or type(a) is not type(b):
        return bool(inspect.ismethod(b) and a == b)  # each look at a method of an object makes a new value
    if isinstance(a, Script):
        return a.journal_limit == b.journal_limit and _same_served(a.script, b.script)
    handler = getattr(a, "handler", None)
    return (
        handler is not None
        and _same_served(handler, getattr(b, "handler", None))
        and getattr(a, "spec", None) == getattr(b, "spec", None)
    )


class ToolSet:
    """The tools of a run: names of the runtime's built-in tools, tools this host serves, and tools of
    worker processes. Build one with :mod:`reins.tools` (``tools.editing()``, ``tools.host(...)``,
    ``tools.worker(...)``) and join sets with :func:`reins.tools.combine` or :meth:`with_`."""

    def __init__(
        self,
        names: Iterable[str] = (),
        served: Iterable[Any] = (),
        workers: Mapping[str, Worker] | None = None,
        error: str | None = None,
    ):
        self.names: list[str] = list(names)
        self.served: list[Any] = list(served)
        self.workers: dict[str, Worker] = dict(workers or {})
        #: The first problem found while building the set, reported when the agent composes its runs.
        self.error = error

    @classmethod
    def builtin(cls, *names: str) -> "ToolSet":
        return cls(names)

    @classmethod
    def host(cls, *served: Any) -> "ToolSet":
        error = None
        names = []
        kept = []
        for tool in served:
            spec = getattr(tool, "spec", None)
            if spec is None or not callable(getattr(tool, "invoke", None)):
                error = error or f"{tool!r} is not a tool: it needs a spec and an invoke method"
                continue
            names.append(spec.name)
            kept.append(tool)
        return cls(names, kept, error=error)

    @classmethod
    def worker(cls, name: str, worker: Worker, *tools: str) -> "ToolSet":
        return cls(tools, workers={name: worker})

    def with_(self, other: "ToolSet") -> "ToolSet":
        """Both sets; a name in both is listed once, and two different host tools of one name are an
        error."""
        error = self.error or other.error
        names: list[str] = []
        for name in self.names + other.names:
            if name not in names:
                names.append(name)
        served: dict[str, Any] = {}
        for tool in self.served + other.served:
            name = tool.spec.name
            if name in served:
                if not _same_served(served[name], tool) and error is None:
                    error = f"two different host tools are named {name!r}"
                continue
            served[name] = tool
        return ToolSet(names, served.values(), {**self.workers, **other.workers}, error)

    def has(self, name: str) -> bool:
        return name in self.names

    def __repr__(self) -> str:
        return f"ToolSet({self.names!r})"


@dataclass
class Loop:
    """The controller of an agent's runs: built into the runtime (:func:`reins.coding.repair`,
    :func:`reins.coding.review`, :func:`builtin_loop`), served by this host (:func:`host_loop`, for example
    a :class:`reins.Script`) or by a worker (:func:`worker_loop`)."""

    controller: ControllerSpec
    #: Controllers this host serves for the loop, by name.
    serve: dict[str, Any] = field(default_factory=dict)
    #: Worker processes the loop needs.
    workers: dict[str, Worker] = field(default_factory=dict)
    #: The model role the loop asks, which the agent's ``model`` is bound to (default ``coder``).
    model_role: str | None = None
    #: Adjusts the composed configuration, for example to keep the loop's checks and the gate in step.
    prepare: Callable[[RunConfig], None] | None = None


def builtin_loop(name: str, options: Mapping[str, Any] | None = None) -> Loop:
    """A controller built into the runtime (``one-pass``, ``repair``, ``coding.repair``,
    ``coding.review``)."""
    return Loop(builtin(name, options))


def host_loop(name: str, controller: Any) -> Loop:
    """A controller this host serves under name, for example a :class:`reins.Script`. The runtime the agent
    starts offers only the capabilities every served controller declares it handles: with a script, a
    signal to the run fails with ``unsupported_capability`` instead of reaching a script that would drop
    it."""
    return Loop(hosted(name), serve={name: controller})


def worker_loop(name: str, worker_name: str, worker: Worker) -> Loop:
    """The controller name of the worker process worker_name."""
    return Loop(from_worker(name, worker_name), workers={worker_name: worker})


class Agent:
    """Starts runs of one composed configuration (the Go binding's ``reins.New``).

    Everything but ``runtime``, ``runtime_options``, ``client`` and ``store`` becomes the
    :class:`reins.RunConfig` of each run. ``store`` (:func:`memory_store`, :func:`sqlite_store`) is a
    setting of the runtime process: the agent passes it as ``--store`` to the runtime it starts, and it
    cannot be combined with ``client``. ``runtime`` and ``runtime_options`` (keyword arguments of
    :func:`reins.aio.connect`) start that runtime on first use; the agent adds what it serves (the loop's
    controllers, host tools, served models and policy). ``client`` is an existing connection to use
    instead: the agent serves on it what the configuration needs and the connection does not serve yet, and
    refuses it when that is not possible (``client.can_serve``). The agent does not close it.
    """

    def __init__(
        self,
        *,
        loop: Loop | None = None,
        model: ModelBinding | None = None,
        models: Mapping[str, ModelBinding] | None = None,
        context: ContextSettings | None = None,
        tools: ToolSet | None = None,
        verify: Verify | None = None,
        policy: PolicyConfig | None = None,
        grants: Sequence[str] = (),
        max_steps: int = 0,
        budget: Budget | None = None,
        deadlines: Deadlines | None = None,
        workers: Mapping[str, Worker] | None = None,
        store: str | None = None,
        runtime: str | None = None,
        runtime_options: Mapping[str, Any] | None = None,
        client: aio.Client | None = None,
    ):
        self.loop = loop
        self.model = model
        self.models = dict(models or {})
        self.context = context
        self.tools = tools if tools is not None else ToolSet()
        self.verify = verify
        self.policy = policy
        self.grants = list(grants)
        self.max_steps = max_steps
        self.budget = budget
        self.deadlines = deadlines
        self.workers = dict(workers or {})
        self.store = store
        self.runtime = runtime
        self.runtime_options = dict(runtime_options or {})
        self._client = client
        self._owned = False
        self._lock = asyncio.Lock()

    def run_config(self) -> RunConfig:
        """The run configuration the agent starts runs with. Raises :class:`reins.Error`
        (``validation_failed``) when the parts do not fit together."""
        loop = self.loop
        if loop is None or not loop.controller.kind or not loop.controller.name:
            raise _composition("the agent has no loop: use coding.repair, coding.review, host_loop, builtin_loop or worker_loop")
        if self.tools.error is not None:
            raise _composition(self.tools.error)
        role = loop.model_role or "coder"
        models: dict[str, ModelBinding] = {}
        if self.model is not None and self.model.provider:
            models[role] = self.model
        for name, binding in self.models.items():
            if name in models:
                raise _composition(f"the model role {name!r} is bound by model and models")
            models[name] = binding
        workers = {**self.workers, **self.tools.workers, **loop.workers}
        budget = replace(self.budget) if self.budget is not None else None
        if self.max_steps > 0:
            budget = budget or Budget()
            budget.max_steps = self.max_steps
        config = RunConfig(
            controller=loop.controller,
            models=models or None,
            tools=list(self.tools.names),
            workers=workers or None,
            policy=replace(self.policy) if self.policy is not None else None,
            verify=Verify(require=list(self.verify.require)) if self.verify is not None else None,
            context=self.context,
            budget=budget,
            grants=list(self.grants),
            deadlines=self.deadlines,
        )
        if loop.prepare is not None:
            loop.prepare(config)
        return config

    def _served(self) -> dict[str, dict[str, Any]]:
        need: dict[str, dict[str, Any]] = {"controllers": {}, "tools": {}, "models": {}, "policies": {}}
        if self.loop is not None:
            need["controllers"].update(self.loop.serve)
        for tool in self.tools.served:
            need["tools"][tool.spec.name] = tool
        for binding in filter(None, (self.model, *self.models.values())):
            for target in (binding, *(binding.fallback or ())):
                served = getattr(target, "served", None)
                if served is None:
                    continue
                previous = need["models"].get(target.provider)
                if previous is not None and not _same_served(previous, served):
                    raise _composition(f"two different served models are named {target.provider!r}")
                need["models"][target.provider] = served
        if self.policy is not None and self.policy.served is not None and self.policy.host:
            need["policies"][self.policy.host] = self.policy.served
        return need

    async def connect(self) -> aio.Client:
        """The agent's connection, starting the runtime on first use."""
        async with self._lock:
            if self._client is not None:
                if not self._owned:
                    await self._check(self._client)
                    return self._client
                if not self._client.closed:
                    return self._client
                self._client = None
            need = self._served()
            options = dict(self.runtime_options)
            if self.store is not None:
                if options.get("store") not in (None, self.store):
                    raise _composition("the agent's store and runtime_options['store'] differ")
                options["store"] = self.store
            for kind in ("controllers", "models", "policies"):
                options[kind] = {**need[kind], **(options.get(kind) or {})}
            given = options.get("tools") or []
            given = list(given.values()) if isinstance(given, Mapping) else list(given)
            have = {tool.spec.name for tool in given}
            options["tools"] = given + [tool for name, tool in need["tools"].items() if name not in have]
            client = await aio.connect(self.runtime, **options)
            try:
                _check_capabilities(client, need["controllers"])
            except Error:
                await client.close()
                raise
            self._client, self._owned = client, True
            return client

    async def _check(self, client: aio.Client) -> None:
        if self.store is not None:
            raise _composition(
                "store is a setting of the runtime process and cannot be applied to an existing client; start that "
                "runtime with --store (store= of reins.aio.connect), or leave client out"
            )
        need = self._served()
        async with client._updates:
            provided = client._conn.handlers.names()
            missing = {
                kind: {name: item for name, item in items.items() if name not in getattr(provided, kind)}
                for kind, items in need.items()
            }
            for kind, items in need.items():
                for name, item in items.items():
                    if name not in missing[kind] and not _same_served(getattr(client._conn.handlers, kind)[name], item):
                        raise _composition(
                            f"the client serves another {_one_of(kind)} named {name!r}; name each differently, or make it "
                            "once and use it for all agents of the client"
                        )
            missing = {kind: items for kind, items in missing.items() if items}
            if missing:
                if not client.can_serve:
                    listed = sorted(f"{_one_of(kind)} {name}" for kind, items in missing.items() for name in items)
                    if isinstance(client._conn, _http.HttpConnection):
                        raise _composition(
                            f"the client does not serve what the configuration needs ({', '.join(listed)}); an HTTP client "
                            "serves it under a worker name: connect with worker= of reins.aio.connect_http, a name the "
                            "token's principal may serve"
                        )
                    raise _composition(
                        f"the client does not serve what the configuration needs ({', '.join(listed)}) and cannot provide "
                        "it (the host capability provide was not negotiated); serve it in the options of reins.aio.connect, "
                        "or leave client out so that the agent connects"
                    )
                # A shared client that negotiated provide serves the rest itself (revision 1.4).
                await client._serve(
                    missing.get("controllers"),
                    list((missing.get("tools") or {}).values()),
                    missing.get("models"),
                    missing.get("policies"),
                )
        _check_capabilities(client, need["controllers"])

    async def start(self, task: Task | Mapping[str, Any], *, run: str | None = None) -> "Run":
        """Start a run of the task. ``run`` is a host-chosen run ID (section 8.3): a host that did not get
        the reply to a start can send it again with the same ID; the runtime answers ``conflict``
        (``data.reason`` ``run_exists``) for a run that exists, and nothing runs twice."""
        config = self.run_config()
        client = await self.connect()
        snapshot = await client.start(task, config, run=run)
        return Run(snapshot.run, client)

    async def start_with(self, task: Task | Mapping[str, Any], run: str) -> "Run":
        """:meth:`start` with a host-chosen run ID (the Go binding's ``StartWith``)."""
        return await self.start(task, run=run)

    async def run(self, run_id: str) -> "Run":
        """A handle for a run started earlier, possibly by another process (then :meth:`Run.resume` it)."""
        return Run(run_id, await self.connect())

    async def close(self) -> None:
        """Close the connection the agent opened; a given client stays open."""
        async with self._lock:
            client, owned = self._client, self._owned
            if client is None or not owned:
                return
            self._client = None
            await client.close()

    async def __aenter__(self) -> "Agent":
        return self

    async def __aexit__(self, exc_type: Any, exc: Any, traceback: Any) -> None:
        try:
            await self.close()
        except Error:
            if exc_type is None:
                raise


def _one_of(kind: str) -> str:
    return "policy" if kind == "policies" else kind[:-1]


def _composition(message: str) -> Error:
    return Error(Code.VALIDATION_FAILED, message)


def _check_capabilities(client: aio.Client, controllers: Mapping[str, Any]) -> None:
    """Refuse a connection that negotiated more than a served controller declares it handles: the runtime
    would accept, say, a signal that the controller drops. The base capabilities always apply (section 3.2), so
    a declaration may leave them out."""
    for name in sorted(controllers):
        declared = getattr(controllers[name], "capabilities", None)
        if callable(declared):
            declared = declared()
        if declared is None:
            continue
        # With the host capability provide the runtime governs the controller's runs by what it declared
        # (revision 1.4); otherwise by the connection's set.
        handled = {*BASE_CAPABILITIES, *declared}
        extra = [capability for capability in client.controller_capabilities(name) if capability not in handled]
        if extra:
            raise _composition(
                f"the connection negotiated {extra}, which the controller {name!r} does not handle; leave "
                "capabilities out (the agent then offers only what its controllers handle) or keep them within what "
                "the controller declares"
            )


class Run:
    """One run of an agent: the host operations bound to its ID."""

    def __init__(self, run_id: str, client: aio.Client):
        self.id = run_id
        self.client = client

    async def events(self, after: int = 0, *, limit: int | None = None, wait: float | None = None) -> EventsPage:
        return await self.client.events(self.id, after, limit=limit, wait=wait)

    async def subscribe(self, after: int = 0) -> aio.Subscription:
        return await self.client.subscribe(self.id, after)

    async def signal(self, input: Any) -> SignalReceipt:
        return await self.client.signal(self.id, input)

    async def resolve(self, request: str, response: Response | Mapping[str, Any]) -> ResolveResult:
        return await self.client.resolve(self.id, request, response)

    async def cancel(self, *, reason: str | None = None) -> RunSnapshot:
        return await self.client.cancel(self.id, reason=reason)

    async def resume(self) -> RunSnapshot:
        return await self.client.resume(self.id)

    async def result(self, *, wait: float | None = None) -> RunResult:
        return await self.client.result(self.id, wait=wait)

    async def wait(self, timeout: float | None = None) -> RunResult:
        return await self.client.wait(self.id, timeout)

    async def artifact(self, ref: str, *, offset: int | None = None, limit: int | None = None) -> ArtifactChunk:
        return await self.client.artifact(self.id, ref, offset=offset, limit=limit)

    async def read_artifact(self, ref: str) -> tuple[bytes, ArtifactRef]:
        return await self.client.read_artifact(self.id, ref)

    async def verified_diff(self, ref: DiffRef) -> VerifiedDiff:
        """The verified diff of one of the run's results (protocol section 5.6); see
        :meth:`reins.aio.Client.verified_diff`."""
        return await self.client.verified_diff(self.id, ref)

    def __repr__(self) -> str:
        return f"Run({self.id!r})"
