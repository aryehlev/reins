"""Script controllers: a controller written as straight-line ``async`` code, run by deterministic journal
replay over ``decide`` (section 6), with the journal format of the Rust reference implementation
(``reins_core::script``) and the Go binding, so a state written by any of them can be continued by any
other.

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

**The journal.** The controller state holds ``journal``, one entry per completed action: the controller
event as it arrived (``type``, ``name``, ``value`` or ``error``, ``evidence``) plus ``args``, the
``sha256:...`` digest of the RFC 8785 form of the arguments the script asked with. While an action is
outstanding the state also holds ``pending``: ``{"type", "name"?, "args"}``. On every decide request the
controller appends the outcome of the pending action to the journal and runs the script from the beginning:
an awaited ``ctx`` call that has a journal entry returns the recorded outcome at once; the first one
without an entry becomes the decision's action, and the script is suspended there (its coroutine is closed,
so its ``finally`` blocks run; actions they ask for are not recorded, and what they raise is discarded). When
the script returns, its outcome becomes ``finish`` or ``fail``.

**The determinism rule.** Given the same task input and the same outcomes, a script must ask for the same
actions in the same order with the same arguments: no clock, random numbers, environment, files or network,
nothing that the engine does not record. A replay that asks for something the journal does not record
fails the decision with ``internal`` ("the script is not deterministic ...") and the run with
``controller_failed``. A script may await only ``ctx`` calls: awaiting anything else (a sleep, a task, a
future) fails the decision ("the script awaited something other than its context").

**Errors.** A failed action raises :class:`reins.Error` at its ``await``. A script that lets a
:class:`reins.Error` escape fails the run with ``blocked`` ("a script action failed: ...", the error in
``data.cause``); any other exception fails the decision with ``internal``.

**Capabilities.** A script uses emit, input, checkpoint and workspaces besides the base capabilities. It
ignores signals and the budget of a decide request; a connection that serves a script therefore offers
neither (nor verify or children): see :data:`SCRIPT_CAPABILITIES`. When verify is negotiated anyway, a finish that the
verification gate rejects arrives as a ``finish`` event and the script ends the run with ``fail`` and the
gate's error.
"""

from __future__ import annotations

import inspect
import re
from dataclasses import dataclass
from typing import Any, Awaitable, Callable, Generator, Mapping

from . import _json, _schema
from ._record import encode
from .errors import Code, Error, describe
from .served import MISSING, Action, ControllerEvent, DecideCall, Decision, EmitItem, fail_with
from .types import BoundEvidence, Capability

__all__ = [
    "DEFAULT_JOURNAL_LIMIT",
    "SCRIPT_CAPABILITIES",
    "Script",
    "ScriptContext",
    "Outcome",
    "ToolOutcome",
    "Fields",
    "ModelRole",
    "Trial",
    "TrialDiff",
]

#: The default bound of a script's journal: 1 MiB of serialized state.
DEFAULT_JOURNAL_LIMIT = 1 << 20

#: The protocol capabilities a script controller uses, the same as the Rust script controller's: not
#: signal (a signal is not part of the journal), verify, budget or children.
SCRIPT_CAPABILITIES: tuple[str, ...] = (
    Capability.MODEL,
    Capability.TOOL,
    Capability.FINISH,
    Capability.FAIL,
    Capability.EMIT,
    Capability.INPUT,
    Capability.CHECKPOINT,
    Capability.WORKSPACES,
)

_NAME = re.compile(r"[A-Za-z0-9_][A-Za-z0-9_.-]{0,127}\Z")
_WORKSPACE = re.compile(r"[!-~]{1,200}\Z")


def _internal(message: str) -> Error:
    return Error(Code.INTERNAL, message)


def _not_deterministic(message: str) -> Error:
    return _internal("the script is not deterministic: " + message)


def _check_name(text: str) -> None:
    if not isinstance(text, str) or not _NAME.match(text):
        raise _internal(f"{_json.rust_debug(str(text))} is not a valid name")


def _check_workspace(workspace: str) -> None:
    if not isinstance(workspace, str) or not _WORKSPACE.match(workspace):
        raise _internal(f"{_json.rust_debug(str(workspace))} is not a workspace ID")


def _script_args(args: Any, what: str) -> dict[str, Any]:
    """args as a JSON object: null is {}, anything else that is not an object is an error."""
    try:
        value = _json.to_tree(encode(args))
    except (TypeError, ValueError) as exc:
        raise _internal(f"the arguments of {what} cannot be encoded: {exc}") from None
    if value is None:
        return {}
    if isinstance(value, dict):
        return value
    raise _internal(f"the arguments of {what} must be a JSON object, not {_json.serde_text(value)}")


def _digest(args: Mapping[str, Any]) -> str:
    return _json.args_hash(args)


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
        self.broken: Error | None = None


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


def _journaled_error(failure: Any) -> Error:
    failure = _without_nulls(failure, "retryable", "data")
    if not _schema.default().valid(_schema.definition("common.schema.json", "Error"), failure):
        return _internal("the journal holds an unreadable error")
    return Error.from_json(failure)


def _journaled_evidence(evidence: Any) -> list[BoundEvidence] | None:
    if not isinstance(evidence, list):
        return None
    items = []
    validator = _schema.default()
    for item in evidence:
        item = _without_nulls(item, "summary", "workspace", "revision")
        if not validator.valid(_schema.definition("common.schema.json", "BoundEvidence"), item):
            return None
        items.append(BoundEvidence.from_json(item))
    return items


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
        return self._ctx._model(self._role, {}).__await__()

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

        The fork is not discarded at the end of the block: the runtime has no way to discard a workspace
        (docs/missing-primitives.md, P7). It is left alone and never used again by the script."""
        return _TrialScope(self._ctx, patch)


class _TrialScope:
    def __init__(self, ctx: "ScriptContext", patch: Any):
        self._ctx = ctx
        self._patch = patch

    async def __aenter__(self) -> "Trial":
        fork = await self._ctx.tool("workspace.fork", {})
        workspace = fork.value.get("workspace") if isinstance(fork.value, dict) else None
        if not isinstance(workspace, str):
            raise Error(Code.TOOL_FAILED, "workspace.fork returned no workspace")
        trial = Trial(self._ctx, workspace)
        if self._patch is not None:
            patch = self._patch
            if isinstance(patch, Mapping):
                patch = patch.get("patch")
            if not isinstance(patch, str):
                raise Error(Code.VALIDATION_FAILED, "a trial patch is the text of a diff or an object with a patch member")
            await trial.tool("workspace.apply_patch", {"patch": patch})
        return trial

    async def __aexit__(self, *exc: Any) -> bool:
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
        """End the run with finish for the trial's candidate revision."""
        return self._ctx.success(output, workspace=self.workspace, **fields)


class ScriptContext:
    """What a script receives: the task input and the actions."""

    def __init__(self, input: Any, run: str, replay: _Replay):
        self._input = input
        self._run = run
        self._replay = replay
        self.workspace = _Workspace(self)

    @property
    def task(self) -> Any:
        """The task input, identical in every replay."""
        return _wrap(self._input)

    @property
    def run(self) -> str:
        """The run's ID."""
        return self._run

    # -- the replay --

    def _perform(self, request: _Request) -> Any:
        replay = self._replay
        if replay.broken is not None or replay.requested is not None:
            return _SUSPEND
        if replay.cursor < len(replay.journal):
            entry = replay.journal[replay.cursor]
            position = replay.cursor
            replay.cursor += 1
            entry_type, _ = _member(entry, "type")
            entry_name, has_name = _member(entry, "name")
            if not isinstance(entry_name, str):
                has_name = False
            entry_args, has_args = _member(entry, "args")
            same_name = (request.name is None and not has_name) or (
                request.name is not None and has_name and request.name == entry_name
            )
            if entry_type == request.kind and same_name and entry_args == request.args:
                failure, failed = _member(entry, "error")
                if failed:
                    raise _journaled_error(failure)
                return entry
            recorded_type = entry_type if isinstance(entry_type, str) else "?"
            recorded_args = entry_args if isinstance(entry_args, str) and has_args else "?"
            replay.broken = _not_deterministic(
                f"step {position + 1} asked for {request.kind} {request.name if request.name is not None else '-'} "
                f"with arguments {request.args}, but the journal records {recorded_type} "
                f"{entry_name if has_name else '-'} with arguments {recorded_args}"
            )
            return _SUSPEND
        replay.requested = request
        return _SUSPEND

    def _step(self, request: Callable[[], _Request], finish: Callable[[Any], Any]) -> _Step:
        def perform() -> Any:
            outcome = self._perform(request())
            if outcome is _SUSPEND:
                return outcome
            return finish(outcome)

        return _Step(perform)

    # -- actions --

    def _model(self, role: str, args: Any) -> _Step:
        def request() -> _Request:
            arguments = _script_args(args, "a model call")
            _check_name(role)
            return _Request("model", role, _digest(arguments), Action(type="model", name=role, args=arguments))

        return self._step(request, lambda entry: _member(entry, "value")[0])

    def model(self, role: str, args: Any = MISSING, /, **kwargs: Any) -> Any:
        """Ask the model role for output; await the result for the complete output (the value of the
        model's reply). ``ctx.model(role)`` without arguments can also make a structured request
        (:class:`ModelRole`)."""
        if args is MISSING and not kwargs:
            return ModelRole(self, role)
        return self._model(role, _merge(args, kwargs, "a model call"))

    def _structured(self, role: str, method: str, fields: Mapping[str, Any]) -> Awaitable[Any]:
        try:
            text = _json.canonical(encode(dict(fields)))
        except (TypeError, ValueError) as exc:
            raise _internal(f"the fields of {method} cannot be encoded: {exc}") from None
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

        def answer(entry: Any) -> Any:
            value, _ = _member(entry, "value")
            calls, _ = _member(value, "tool_calls")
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
            _check_name(role)
            return _Request("model", role, _digest(request), Action(type="model", name=role, args=request))

        return self._step(build, answer)

    def tool(self, name: str, args: Any = None, /, **kwargs: Any) -> Awaitable[ToolOutcome]:
        """Execute the tool on the run's default workspace; the result is a :class:`ToolOutcome`."""
        return self._tool_on(None, name, _merge(args, kwargs, "a tool call"))

    def tool_in(self, workspace: Any, name: str, args: Any = None, /, **kwargs: Any) -> Awaitable[ToolOutcome]:
        """Execute the tool on a workspace of the run (capability workspaces); workspace is its ID or a
        :class:`Trial`."""
        if isinstance(workspace, Trial):
            workspace = workspace.workspace
        return self._tool_on(workspace, name, _merge(args, kwargs, "a tool call"), check_workspace=True)

    def _tool_on(self, workspace: str | None, name: str, args: Any, check_workspace: bool = False) -> _Step:
        def request() -> _Request:
            if check_workspace:
                _check_workspace(workspace)  # type: ignore[arg-type]
            arguments = _script_args(args, "a tool call")
            _check_name(name)
            keyed = arguments
            if workspace:
                keyed = dict(arguments)
                keyed["\u0000workspace"] = workspace
            return _Request(
                "tool", name, _digest(keyed), Action(type="tool", name=name, args=arguments, workspace=workspace or None)
            )

        def outcome(entry: Any) -> ToolOutcome:
            evidence, has_evidence = _member(entry, "evidence")
            return ToolOutcome(
                value=_member(entry, "value")[0], evidence=_journaled_evidence(evidence) if has_evidence else None
            )

        return self._step(request, outcome)

    def input(self, prompt: str) -> Awaitable[Any]:
        """Ask the host for information and suspend the run until it answers (capability input); the
        result is the host's value."""

        def request() -> _Request:
            return _Request("input", None, _digest({"prompt": prompt}), Action(type="input", prompt=prompt))

        return self._step(request, lambda entry: _wrap(_member(entry, "value")[0]))

    def checkpoint(self, label: str | None = None) -> Awaitable[None]:
        """Record an explicit recovery point (capability checkpoint)."""

        def request() -> _Request:
            return _Request("checkpoint", None, _digest({"label": label}), Action(type="checkpoint", label=label))

        return self._step(request, lambda entry: None)

    def emit(self, name: str, data: Any = MISSING) -> Awaitable[None]:
        """Publish a custom event with the next decision (capability emit). Events emitted while recorded
        steps are replayed were published when those steps were decided and are not repeated. The call
        takes effect at once; awaiting it is optional."""
        replay = self._replay
        if replay.cursor == len(replay.journal) and replay.requested is None and replay.broken is None:
            if data is MISSING:
                replay.emits.append((name, MISSING))
            else:
                try:
                    replay.emits.append((name, _json.to_tree(encode(data))))
                except (TypeError, ValueError) as exc:
                    replay.broken = _internal(f"the data of the custom event {name} cannot be encoded: {exc}")
        return _Done()

    # -- outcomes --

    def success(self, output: Any = MISSING, /, *, workspace: Any = None, **fields: Any) -> Outcome:
        """End the run with finish. The output is ``output``, or the keyword fields as an object. The run
        finishes with the candidate revision of ``workspace`` (an ID or a :class:`Trial`) when given, else
        of the trial whose ``diff`` or which is among the fields, else of the default workspace."""
        if output is not MISSING and fields:
            raise _internal("success takes an output or fields, not both")
        value = output if output is not MISSING else (dict(fields) if fields else None)
        if workspace is None:
            found = {item.workspace for item in fields.values() if isinstance(item, (Trial, TrialDiff))}
            if isinstance(output, (Trial, TrialDiff)):
                found.add(output.workspace)
            if len(found) > 1:
                raise _internal("the output names more than one trial workspace; pass workspace=")
            workspace = found.pop() if found else None
        if isinstance(workspace, (Trial, TrialDiff)):
            workspace = workspace.workspace
        if workspace is not None:
            _check_workspace(workspace)
        try:
            encoded = _json.to_tree(encode(value))
        except (TypeError, ValueError) as exc:
            raise _internal(f"the output cannot be encoded: {exc}") from None
        return Outcome("finish", output=encoded, workspace=workspace)

    def success_in(self, workspace: Any, output: Any = MISSING, /, **fields: Any) -> Outcome:
        """End the run with finish for the candidate revision of a workspace (capability workspaces)."""
        return self.success(output, workspace=workspace, **fields)

    def blocked(self, message: str | None = None, data: Any = None, /, **fields: Any) -> Outcome:
        """Give up: fail with ``blocked``. ``data`` that is an object becomes the error's data, ``None``
        means none, any other value becomes ``data.detail``; keyword fields join the data. Without a
        message, the message is the ``reason`` field."""
        try:
            value = _json.to_tree(encode(data))
            extra = _json.to_tree(encode(dict(fields)))
        except (TypeError, ValueError) as exc:
            raise _internal(f"the data cannot be encoded: {exc}") from None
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
        return Outcome("fail", error=Error(Code.BLOCKED, message, data=members))

    def fail(self, error: Error) -> Outcome:
        """End the run with fail and the error."""
        if not isinstance(error, Error):
            raise _internal("fail needs an Error")
        return Outcome("fail", error=error)


def _merge(args: Any, kwargs: Mapping[str, Any], what: str) -> Any:
    if not kwargs:
        return None if args is MISSING else args
    if args is not MISSING and args is not None:
        if not isinstance(args, Mapping):
            raise _internal(f"the arguments of {what} are a JSON object or keywords, not both")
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
        self.script = script
        self.journal_limit = journal_limit
        self.description = description or (inspect.getdoc(script) or "").split("\n")[0] or None
        parameters = list(inspect.signature(script).parameters.values())[1:]
        self._parameters = [
            (parameter.name, parameter.default)
            for parameter in parameters
            if parameter.kind in (parameter.POSITIONAL_OR_KEYWORD, parameter.KEYWORD_ONLY)
        ]

    def with_journal_limit(self, limit: int) -> "Script":
        """The controller with the serialized state bounded to limit bytes."""
        return Script(self.script, journal_limit=limit, description=self.description)

    async def decide(self, call: DecideCall) -> Decision:
        return self.decide_now(call)

    def decide_now(self, call: DecideCall) -> Decision:
        """The decision for one call. Raises :class:`reins.Error` when the script cannot decide."""
        state = call.state
        if not isinstance(state, Mapping):
            raise _internal("the controller state is not an object")
        if "journal" not in state:
            journal: list[Any] = []
        elif isinstance(state["journal"], list):
            journal = list(state["journal"])
        else:
            raise _internal("the script state has no journal")
        event = call.event
        has_pending = "pending" in state
        pending = state.get("pending")
        if event.type == "start" and not has_pending:
            pass
        elif event.type == "start":
            raise _internal("a start event for a script that already ran")
        elif has_pending:
            entry = event.to_json()
            if not isinstance(entry, dict):
                raise _internal("the event cannot be journaled")
            entry = dict(entry)
            entry_type, has_type = _member(entry, "type")
            pending_type, has_pending_type = _member(pending, "type")
            entry_name, has_name = _member(entry, "name")
            pending_name, has_pending_name = _member(pending, "name")
            if (
                has_type != has_pending_type
                or not _json.equal(entry_type, pending_type)
                or has_name != has_pending_name
                or not _json.equal(entry_name, pending_name)
            ):
                waited = pending_type if isinstance(pending_type, str) else "?"
                raise _not_deterministic(f"the outcome of {event.type} arrived while the script waited for {waited}")
            entry["args"] = _member(pending, "args")[0]
            journal.append(entry)
        elif event.type == "finish" and event.error is not None:
            # A finish the verification gate rejected (capability verify): the run fails with the gate's
            # error, as it does when verify is not negotiated.
            return Decision(fail_with(event.error), state={"journal": journal})
        else:
            raise _internal(f"a {event.type} event without a pending script action")

        replay = _Replay(journal)
        ctx = ScriptContext(call.input, call.run, replay)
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
                    f"the script ended after {replay.cursor} steps, but the journal records {len(replay.journal)}"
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
            raise _internal("the script awaited something other than its context; scripts may only await ctx calls")
        new_state: dict[str, Any] = {"journal": replay.journal}
        if next_state is not None:
            new_state["pending"] = next_state
        try:
            size = _json.utf8_length(_json.serde_text(new_state))
        except (TypeError, ValueError) as exc:
            raise _internal(f"the script state cannot be encoded: {exc}") from None
        if size > self.journal_limit:
            raise _internal(f"the script journal needs {size} bytes, more than its limit of {self.journal_limit} bytes")
        emits = []
        for name, data in replay.emits:
            _check_name(name)
            emits.append(EmitItem(name, data))
        return Decision(action, state=new_state, emit=emits)

    def _arguments(self, task: Any) -> dict[str, Any]:
        out: dict[str, Any] = {}
        for name, default in self._parameters:
            if isinstance(task, dict) and name in task:
                out[name] = _wrap(task[name])
            elif default is inspect.Parameter.empty:
                raise _internal(f"the script's parameter {name} has no member of that name in the task input")
        return out


def decide_call(state: Mapping[str, Any], event: Mapping[str, Any], *, input: Any = None, run: str = "run_1", id: str = "run_1/1") -> DecideCall:
    """A decide call from its parts, for tests and tools that drive a script directly."""
    return DecideCall(id=id, run=run, input=input, state=dict(state), event=ControllerEvent.from_json(dict(event)))
