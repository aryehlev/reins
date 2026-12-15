"""The in-memory mini runtime.

`start` creates a run and returns a `Run`, the host's handle to it. Everything a host
does goes through functions of that handle: read the pending request, resolve it, read
the ordered events, read the result. Nothing reads a terminal, and nothing blocks while a
run waits: the runtime advances a run inside `start` and `resolve` until the run either
needs the host or has ended, and then returns.

The runtime owns the loop that the protocol describes (sections 6 and 10):

    request  id = <run>/<r>   state S(r)    event E(r)        E(0) = start
    reply    id = <run>/<r>   state S(r+1)  action A(r)       effect ID of A(r) = <run>/<r>
    ... the runtime executes A(r) under policy and budgets; its outcome is E(r+1) ...

Every request it sends and every reply it accepts is one JSON object on one line, valid
against `protocol/schema/controller.schema.json`, whether the controller is a Python
function in the same process or a worker written in another language.
"""

from __future__ import annotations

import os
import time
from datetime import datetime, timezone
from typing import Any, Callable, Iterable

from . import policy as policies
from .controllers import REFERENCE_CONTROLLERS
from .errors import (
    MODEL_PASS_THROUGH,
    TOOL_PASS_THROUGH,
    DeadlineExceeded,
    HarnessError,
    ModelError,
    ToolError,
    make_error,
)
from .tools import AVAILABLE_ISOLATION, Tool, ToolCall, spec_problem, validation_problem
from .transport import FunctionController, WorkerController
from .wire import (
    PROTOCOL_VERSION,
    Malformed,
    Rejected,
    args_hash,
    check_decide_reply,
    decode_line,
    encode,
    is_id,
    is_name,
    to_json_value,
)
from .workspace import Workspace

FINAL_STATES = ("completed", "failed", "cancelled")
INLINE_LIMIT_BYTES = 65536  # larger payloads never travel inline in an event (section 5.4)
DEFAULT_DEADLINES = {"decide_ms": 30000, "model_ms": 300000, "tool_ms": 120000}
_EFFECT_CLASSES = ("fs.read", "fs.write", "exec", "net", "model")
_WORKSPACE_EFFECTS = ("fs.read", "fs.write", "exec")
_APPLICATION_PREFIX = "x_"


def _timestamp(seconds: float) -> str:
    moment = datetime.fromtimestamp(seconds, timezone.utc)
    return moment.isoformat(timespec="milliseconds").replace("+00:00", "Z")


def _inline(payload: Any) -> bool:
    return len(encode(payload).encode("utf-8")) <= INLINE_LIMIT_BYTES


def _usable_usage(usage: Any) -> bool:
    """True for the usage of one model call: whole token counts and, optionally, a cost."""

    def amount(value: Any, whole: bool) -> bool:
        kinds = int if whole else (int, float)
        return isinstance(value, kinds) and not isinstance(value, bool) and value >= 0

    if not isinstance(usage, dict) or not {"input_tokens", "output_tokens"} <= set(usage):
        return False
    allowed = ("input_tokens", "output_tokens", "cache_read_tokens", "cache_write_tokens", "reasoning_tokens", "cost_usd")
    return all(name in allowed and amount(value, name != "cost_usd") for name, value in usage.items())


def _adapter_error(error: dict, allowed: frozenset, wrapper: str) -> dict:
    """Restrict what an adapter's error can turn into (section 4.4)."""
    code = error["code"]
    if code in allowed or code.startswith(_APPLICATION_PREFIX):
        return error
    return make_error(wrapper, f"the adapter failed with the code {code}", {"cause": error})


class Run:
    """A run and the host's handle to it.

    A `Run` is not safe for use from several threads at once, and its functions are not
    re-entrant: a controller or a tool must not call back into the run that invoked it.
    """

    def __init__(
        self,
        *,
        run_id: str,
        task_input: Any,
        config: dict,
        controller: Any,
        providers: dict,
        tools: dict[str, Tool],
        workspace: Workspace | None,
        clock: Callable[[], float],
        decide_op: bool,
    ) -> None:
        self._id = run_id
        self._input = task_input
        self._config = config
        self._controller = controller
        self._providers = providers
        self._tools = tools
        self._workspace = workspace
        self._clock = clock
        self._decide_op = decide_op
        self._policy = config.get("policy", {"default": "deny"})
        self._deadlines = {**DEFAULT_DEADLINES, **config.get("deadlines", {})}

        self._status = "running"
        self._events: list[dict] = []
        self._state: dict = {}
        self._revision = 0
        self._event: dict | None = {"type": "start"}  # the event the next decide request carries
        self._intent: dict | None = None  # the accepted action that has not produced its event yet
        self._requests: dict[str, dict] = {}
        self._waiting: str | None = None
        self._denied: set[tuple] = set()
        self._ledger: list[dict] = []
        self._calls = 0
        self._steps = 0
        self._input_tokens = 0
        self._output_tokens = 0
        self._cost: float = 0
        self._active = 0.0
        self._since: float | None = None
        self._advancing = False
        self._output: Any = None
        self._has_output = False
        self._error: dict | None = None
        self._final_evidence: list[dict] | None = None
        self._exchanges: list[tuple[str, str]] = []
        self._wire: list[dict] = []

        started: dict[str, Any] = {"controller": config["controller"]["name"]}
        if workspace is not None:
            started.update(workspace=workspace.id, workspace_revision=workspace.revision())
        self._emit("run.started", started)

    # ================================================================== host functions

    @property
    def id(self) -> str:
        """The run ID."""
        return self._id

    @property
    def status(self) -> str:
        """`running`, `awaiting_approval`, `completed`, `failed` or `cancelled`."""
        self._poll()
        return self._status

    @property
    def config(self) -> dict:
        """The run configuration, in the shape of the protocol's `RunConfig`."""
        return to_json_value(self._config)

    @property
    def pending(self) -> dict | None:
        """The request that awaits `resolve`, or None.

        A run executes one action per step, so at most one request is pending. The object
        repeats the members of the `approval.requested` event, plus `kind` and the `seq`
        of that event, so a host can decide without reading events.
        """
        self._poll()
        if self._waiting is None:
            return None
        return self._pending_view(self._requests[self._waiting])

    @property
    def result(self) -> dict:
        """Status, output, diffs, evidence, usage, error and pending requests of the run."""
        self._poll()
        result: dict[str, Any] = {"run": self._id, "status": self._status}
        if self._status == "completed" and self._has_output:
            result["output"] = to_json_value(self._output)
        result["diffs"] = []
        result["evidence"] = self._current_evidence()
        result["usage"] = self._usage()
        if self._status == "failed":
            result["error"] = to_json_value(self._error)
        result["pending"] = [] if self._waiting is None else [self._pending_view(self._requests[self._waiting])]
        return result

    def events(self, after: int = 0, limit: int | None = None) -> list[dict]:
        """A snapshot of the durable events with `seq` greater than `after`, in order."""
        self._poll()
        if isinstance(after, bool) or not isinstance(after, int) or after < 0:
            raise HarnessError("invalid_message", "after is a sequence number: an integer of 0 or more", {"path": "/after"})
        if limit is not None and (isinstance(limit, bool) or not isinstance(limit, int) or limit < 1):
            raise HarnessError("invalid_message", "limit is an integer of 1 or more", {"path": "/limit"})
        chosen = self._events[after:] if limit is None else self._events[after : after + limit]
        return to_json_value(chosen)

    def read_events(self, after: int = 0, limit: int = 100) -> dict:
        """A bounded read in the shape of the protocol's `events` result.

        Returns `{events, next, status, done}`. Pass `next` as `after` to continue.
        """
        events = self.events(after, limit)
        cursor = events[-1]["seq"] if events else after
        done = self._status in FINAL_STATES and cursor >= len(self._events)
        return {"events": events, "next": cursor, "status": self._status, "done": done}

    def resolve(self, request_id: str, allow: bool, *, reason: str | None = None, identity: str | None = None) -> dict:
        """Answer the pending approval request `request_id`.

        Exactly one response satisfies a request. Raises `HarnessError` with the code
        `not_found` for an unknown request, `already_resolved` when the same decision is
        on record, and `request_not_pending` (with `data.state`) for any other request
        that is no longer pending. Returns `{run, request, status, seq}`.
        """
        self._poll()
        record = self._requests.get(request_id) if isinstance(request_id, str) else None
        if record is None:
            raise HarnessError(
                "not_found", "the run has no such request", {"run": self._id, "request": request_id if isinstance(request_id, str) else None}
            )
        if record["state"] == "resolved":
            if isinstance(allow, bool) and record["decision"] == ("allow" if allow else "deny"):
                raise HarnessError(
                    "already_resolved",
                    f"request {request_id} already has this response on record",
                    {"request": request_id, "decision": record["decision"]},
                )
            raise HarnessError(
                "request_not_pending",
                f"request {request_id} was resolved with a different response",
                {"request": request_id, "state": "resolved"},
            )
        if record["state"] != "pending":
            raise HarnessError(
                "request_not_pending",
                f"request {request_id} is {record['state']}",
                {"request": request_id, "state": record["state"]},
            )
        if not isinstance(allow, bool):
            raise HarnessError("validation_failed", "allow must be True or False", {"stage": "response", "path": "/decision"})
        if reason is not None and not isinstance(reason, str):
            raise HarnessError("validation_failed", "reason must be a string", {"stage": "response", "path": "/reason"})
        if identity is not None and (not isinstance(identity, str) or not identity):
            raise HarnessError(
                "validation_failed", "identity must be a non-empty string", {"stage": "response", "path": "/identity"}
            )

        intent = self._intent
        view = record["view"]
        if not self._binding_holds(view):
            # What the approval was bound to changed: the request can no longer be answered.
            record["state"] = "invalidated"
            self._waiting = None
            invalidated = {"id": request_id, "tool": view["tool"], "effect": view["effect"]}
            if "paths" in view:
                invalidated["paths"] = view["paths"]
            if self._workspace is not None:
                invalidated["workspace_revision"] = self._workspace.revision()
            invalidated["reason"] = "the files the approval was bound to changed"
            self._emit("approval.invalidated", invalidated)
            self._set_status("running")
            self._tool_failed(
                intent,
                make_error(
                    "request_invalidated",
                    f"what request {request_id} was bound to changed before it was resolved",
                    {"request": request_id},
                ),
            )
            self._advance()
            raise HarnessError(
                "request_not_pending",
                f"request {request_id} is invalidated",
                {"request": request_id, "state": "invalidated"},
            )

        decision = "allow" if allow else "deny"
        record.update(state="resolved", decision=decision)
        self._waiting = None
        resolved: dict[str, Any] = {"id": request_id, "decision": decision}
        if identity is not None:
            resolved["identity"] = identity
        if reason is not None:
            resolved["reason"] = reason
        resolved.update(tool=view["tool"], effect=view["effect"])
        self._emit("approval.resolved", resolved)
        self._set_status("running")
        if allow:
            intent["stage"] = "approved"
        else:
            self._denied.add(intent["key"])
            data = {"source": "host", "request": request_id}
            if reason is not None:
                data["reason"] = reason
            self._tool_failed(intent, make_error("denied", f"the host denied request {request_id}", data))
        self._advance()
        return {"run": self._id, "request": request_id, "status": self._status, "seq": len(self._events)}

    def cancel(self, reason: str | None = None) -> dict:
        """Stop the run and keep its partial result. Returns `{run, status, seq}`.

        Nothing further is dispatched and a pending request becomes invalidated. For a
        run that already ended this changes nothing.
        """
        self._poll()
        if reason is not None and not isinstance(reason, str):
            raise HarnessError("invalid_message", "reason must be a string", {"path": "/reason"})
        if self._status not in FINAL_STATES:
            if self._waiting is not None:
                record = self._requests[self._waiting]
                record["state"] = "invalidated"
                view = record["view"]
                self._emit(
                    "approval.invalidated",
                    {"id": view["id"], "tool": view["tool"], "effect": view["effect"], "reason": "the run was cancelled"},
                )
                self._waiting = None
            self._intent = None
            self._event = None
            self._final_evidence = self._current_evidence()
            self._status = "cancelled"
            cancelled: dict[str, Any] = {}
            if reason is not None:
                cancelled["reason"] = reason
            cancelled["usage"] = self._usage()
            self._emit("run.cancelled", cancelled)
        return {"run": self._id, "status": self._status, "seq": len(self._events)}

    # ------------------------------------------------------------------ the wire, for inspection

    def exchanges(self) -> list[dict]:
        """Every accepted decision as `{"request": ..., "reply": ...}`, parsed, in order."""
        return [{"request": decode_line(sent.encode("utf-8")), "reply": decode_line(got.encode("utf-8"))} for sent, got in self._exchanges]

    def transcript(self) -> str:
        """The accepted exchanges as JSON Lines: request line, reply line, request line, ..."""
        return "".join(f"{sent}\n{got}\n" for sent, got in self._exchanges)

    def wire_log(self) -> list[dict]:
        """Every line that crossed the controller connection, including rejected replies."""
        return to_json_value(self._wire)

    # ================================================================== engine

    def _emit(self, kind: str, members: dict) -> int:
        event = {"type": kind, "run": self._id, "seq": len(self._events) + 1}
        event.update(members)
        self._events.append(to_json_value(event))
        return event["seq"]

    def _set_status(self, status: str) -> None:
        previous, self._status = self._status, status
        self._emit("run.status", {"status": status, "previous": previous})

    def _usage(self) -> dict:
        active = self._active + (time.monotonic() - self._since if self._since is not None else 0.0)
        return {
            "steps": self._steps,
            "input_tokens": self._input_tokens,
            "output_tokens": self._output_tokens,
            "cost_usd": self._cost,
            "elapsed_ms": int(active * 1000),
        }

    def _current_evidence(self) -> list[dict]:
        """Ledger items bound to the current revision of the workspace.

        Once the run has ended this is the evidence of the revision it ended with: what
        happens to the workspace afterwards does not rewrite the result of the run.
        """
        if self._final_evidence is not None:
            return to_json_value(self._final_evidence)
        if self._workspace is None:
            return to_json_value([item for item in self._ledger if "revision" not in item])
        revision = self._workspace.revision()
        return to_json_value([item for item in self._ledger if item.get("revision") == revision])

    def _pending_view(self, record: dict) -> dict:
        return to_json_value({"kind": "approval", "seq": record["seq"], **record["view"]})

    def _poll(self) -> None:
        """Expire the pending request when its deadline has passed. No response, no execution."""
        if self._advancing or self._waiting is None:
            return
        record = self._requests[self._waiting]
        if record["expires"] is None or self._clock() < record["expires"]:
            return
        request_id, view = self._waiting, record["view"]
        record["state"] = "expired"
        self._waiting = None
        self._emit("approval.expired", {"id": request_id, "tool": view["tool"], "effect": view["effect"]})
        self._set_status("running")
        self._tool_failed(
            self._intent,
            make_error("request_expired", f"request {request_id} was not answered before its deadline", {"request": request_id}),
        )
        self._advance()

    def _advance(self) -> None:
        """Drive the run until it waits for the host or has ended."""
        if self._advancing:
            raise RuntimeError("the run is already advancing; its functions are not re-entrant")
        self._advancing = True
        self._since = time.monotonic()
        try:
            while self._status == "running":
                if self._intent is None:
                    self._decide()
                else:
                    self._perform(self._intent)
        finally:
            self._active += time.monotonic() - self._since
            self._since = None
            self._advancing = False
            self._controller.close()

    # ------------------------------------------------------------------ decisions

    def _decide(self) -> None:
        budget = self._config.get("budget", {})
        if "max_steps" in budget and self._steps >= budget["max_steps"]:
            self._budget_exceeded("max_steps", budget["max_steps"], self._steps)
            return
        revision = self._revision
        request_id = f"{self._id}/{revision}"
        request: dict[str, Any] = {"v": PROTOCOL_VERSION}
        if self._decide_op:
            request["op"] = "decide"
        request.update(id=request_id, run=self._id, input=self._input, state=self._state, event=self._event)
        line = encode(request)
        self._wire.append({"direction": "sent", "line": line})
        try:
            raw = self._controller.exchange(line, self._deadlines["decide_ms"])
            self._wire.append({"direction": "received", "line": raw.rstrip(b"\r\n").decode("utf-8", "replace")})
            try:
                message = decode_line(raw)
            except Malformed as exc:
                raise Rejected("invalid_message", f"the reply is malformed: {exc}") from None
            kind, payload = check_decide_reply(message, request_id)
            if kind == "error":
                cause = payload
            else:
                cause = None
        except Rejected as rejected:
            cause = rejected.error
        if cause is not None:
            # The revision does not advance and nothing is dispatched (section 6.5).
            self._fail(
                make_error("controller_failed", "the controller did not produce an acceptable decision", {"cause": cause})
            )
            return

        # One decision per revision: accepting is a compare-and-swap on the revision.
        if self._revision != revision or self._intent is not None:
            raise AssertionError("a decision was accepted twice for one revision")
        self._exchanges.append((line, raw.rstrip(b"\r\n").decode("utf-8")))
        self._revision = revision + 1
        self._steps += 1
        self._state = message["state"]
        self._event = None
        action = message["action"]
        self._intent = {"effect": request_id, "action": action, "stage": "decided"}
        summary = {"type": action["type"]}
        if "name" in action:
            summary["name"] = action["name"]
        self._emit("step.decided", {"revision": revision, "effect": request_id, "action": summary})

    def _perform(self, intent: dict) -> None:
        kind = intent["action"]["type"]
        if kind == "model":
            self._call_model(intent)
        elif kind == "tool":
            if intent["stage"] == "decided":
                self._authorize_tool(intent)
            elif intent["stage"] == "approved":
                self._invoke_tool(intent)
            else:
                raise AssertionError("a deferred tool action cannot be performed before it is resolved")
        elif kind == "finish":
            self._finish(intent)
        else:
            self._fail(intent["action"]["error"])

    def _fail(self, error: dict) -> None:
        self._final_evidence = self._current_evidence()
        self._status = "failed"
        self._error = to_json_value(error)
        self._intent = None
        self._event = None
        self._emit("run.failed", {"error": self._error, "usage": self._usage()})

    def _budget_exceeded(self, limit: str, maximum: float, used: float) -> None:
        self._emit("budget.exceeded", {"limit": limit, "max": maximum, "used": used})
        self._fail(
            make_error("budget_exceeded", f"the run reached its limit {limit}", {"limit": limit, "max": maximum, "used": used})
        )

    def _finish(self, intent: dict) -> None:
        action = intent["action"]
        required = self._config.get("verify", {}).get("require", [])
        revision = self._workspace.revision() if self._workspace is not None else None
        missing = []
        for name in required:
            items = [item for item in self._ledger if item["name"] == name and item.get("revision") == revision]
            if not items or items[-1]["passed"] is not True:
                missing.append(name)
        if missing:
            data: dict[str, Any] = {"missing": missing}
            if revision is not None:
                data["revision"] = revision
            self._fail(
                make_error(
                    "verification_failed",
                    "finish was rejected: required evidence is missing for the candidate revision",
                    data,
                )
            )
            return
        self._final_evidence = self._current_evidence()
        self._status = "completed"
        self._intent = None
        completed: dict[str, Any] = {}
        if "output" in action:
            self._output, self._has_output = action["output"], True
            completed["output"] = action["output"]
        completed.update(diffs=[], evidence=self._current_evidence(), usage=self._usage())
        self._emit("run.completed", completed)

    # ------------------------------------------------------------------ model actions

    def _new_call(self) -> str:
        self._calls += 1
        return f"call_{self._calls}"

    def _call_model(self, intent: dict) -> None:
        action, effect = intent["action"], intent["effect"]
        role, call = action["name"], self._new_call()
        binding = self._config.get("models", {}).get(role)
        self._intent = None
        if binding is None:
            error = make_error("not_found", f"the run has no model role named {role}", {"role": role})
            self._emit("model.failed", {"call": call, "effect": effect, "name": role, "error": error})
            self._event = {"type": "model", "name": role, "error": error}
            return
        provider_name = binding["provider"]
        named: dict[str, Any] = {"call": call, "effect": effect, "name": role, "provider": provider_name}
        if "model" in binding:
            named["model"] = binding["model"]
        self._emit("model.started", named)
        try:
            reply = self._providers[provider_name].complete(role, to_json_value(action["args"]))
            if not isinstance(reply, dict) or "value" not in reply or set(reply) - {"value", "usage"}:
                raise ModelError("model_failed", "the provider returned neither a value nor an error")
            reply = to_json_value(reply)
            if "usage" in reply and not _usable_usage(reply["usage"]):
                raise ModelError("model_failed", "the provider reported usage without whole token counts")
            error = None
        except ModelError as exc:
            error = _adapter_error(exc.error, MODEL_PASS_THROUGH, "model_failed")
        except Exception as exc:  # an adapter that broke is a failed model call, not a failed runtime
            error = make_error("model_failed", f"the provider {provider_name} broke: {type(exc).__name__}: {exc}")
        if error is not None:
            self._emit("model.failed", {**named, "error": error})
            self._event = {"type": "model", "name": role, "error": error}
            return
        value, usage = reply["value"], reply.get("usage")
        completed = dict(named)
        if usage is not None:
            completed["usage"] = usage
            self._input_tokens += usage["input_tokens"]
            self._output_tokens += usage["output_tokens"]
            self._cost += usage.get("cost_usd", 0)
        if _inline(value):
            completed["value"] = value
        self._emit("model.completed", completed)
        budget = self._config.get("budget", {})
        tokens = self._input_tokens + self._output_tokens
        if "max_tokens" in budget and tokens >= budget["max_tokens"]:
            self._budget_exceeded("max_tokens", budget["max_tokens"], tokens)
            return
        self._event = {"type": "model", "name": role, "value": value}

    # ------------------------------------------------------------------ tool actions

    def _tool_failed(self, intent: dict, error: dict, call: str | None = None) -> None:
        name = intent["action"]["name"]
        failed: dict[str, Any] = {} if call is None else {"call": call}
        failed.update(effect=intent["effect"], tool=name, error=error)
        self._emit("tool.failed", failed)
        self._event = {"type": "tool", "name": name, "error": error}
        self._intent = None

    def _authorize_tool(self, intent: dict) -> None:
        """Lookup, argument validation, isolation check and permission check, in that order."""
        action, effect = intent["action"], intent["effect"]
        name, args = action["name"], action["args"]
        tool = self._tools.get(name)
        if tool is None:
            self._tool_failed(intent, make_error("not_found", f"the run has no tool named {name}", {"tool": name}))
            return
        if not _inline(args):
            self._tool_failed(
                intent,
                make_error(
                    "validation_failed",
                    "the arguments are larger than this prototype carries; it has no artifact store",
                    {"stage": "input", "path": "", "reason": f"more than {INLINE_LIMIT_BYTES} bytes"},
                ),
            )
            return
        found = validation_problem(args, tool.spec["input_schema"])
        if found is not None:
            path, why = found
            self._tool_failed(
                intent,
                make_error(
                    "validation_failed", f"the arguments of {name} are not valid: {why}", {"stage": "input", "path": path, "reason": why}
                ),
            )
            return
        isolation = tool.spec.get("isolation", "none")
        if isolation not in AVAILABLE_ISOLATION:
            self._tool_failed(
                intent,
                make_error(
                    "isolation_unavailable",
                    f"{name} requires the isolation level {isolation}, which this runtime cannot provide",
                    {"tool": name, "isolation": isolation},
                ),
            )
            return

        workspace = self._workspace
        effects = list(tool.spec["effects"])
        intent.update(tool=tool, args_hash=args_hash(args))
        intent["key"] = (name, intent["args_hash"], workspace.id if workspace is not None else None)
        # 1. An earlier denial of the same action is final for this run.
        if intent["key"] in self._denied:
            self._tool_failed(
                intent,
                make_error("denied", f"{name} with these arguments was denied earlier in this run", {"source": "previous"}),
            )
            return
        # 2. Grants: the task scope and the workspace must both cover what the tool declares.
        run_grants = self._config.get("grants", [])
        uncovered = [
            e
            for e in effects
            if e not in run_grants or (e in _WORKSPACE_EFFECTS and (workspace is None or e not in workspace.grants))
        ]
        if uncovered:
            self._tool_failed(
                intent,
                make_error(
                    "denied",
                    f"the grants of the run do not cover {', '.join(uncovered)}",
                    {"source": "grants", "effects": uncovered},
                ),
            )
            return
        # 3. Policy. Paths are stated by the tool from the untrusted arguments, so they are
        #    confined to the workspace before anything is derived from them.
        paths = tool.paths(to_json_value(args)) if tool.paths is not None else None
        if paths is not None and workspace is not None:
            try:
                for path in paths:
                    workspace.resolve(path)
            except ValueError as exc:
                self._tool_failed(
                    intent,
                    make_error("validation_failed", f"the call names a path outside its workspace: {exc}", {"stage": "input"}),
                )
                return
        verdict = policies.evaluate(self._policy, name, effects, paths)
        decided: dict[str, Any] = {"effect": effect, "tool": name, "decision": verdict.decision, "reason": verdict.reason}
        if verdict.rule is not None:
            decided["rule"] = verdict.rule
        if verdict.decision == "allow":
            self._emit("policy.decided", decided)
            intent["stage"] = "approved"
            return
        if verdict.decision == "deny":
            self._emit("policy.decided", decided)
            self._denied.add(intent["key"])
            data: dict[str, Any] = {"source": "policy"}
            if verdict.rule is not None:
                data["rule"] = verdict.rule
            self._tool_failed(intent, make_error("denied", f"policy denied {name}", data))
            return

        # Deferred: a pending approval request, bound to the exact action. Nothing executes
        # until the host allows it.
        request_id = f"req_{len(self._requests) + 1}"
        decided["request"] = request_id
        self._emit("policy.decided", decided)
        view: dict[str, Any] = {"id": request_id, "tool": name, "effect": effect}
        if workspace is not None:
            view.update(workspace=workspace.id, workspace_revision=workspace.revision())
        view.update(args=args, args_hash=intent["args_hash"], effects=effects)
        if paths and workspace is not None:
            view["paths"] = paths
            view["base_hashes"] = {path: workspace.file_digest(path) for path in paths}
        expires = None
        if verdict.deadline_ms is not None:
            expires = self._clock() + verdict.deadline_ms / 1000
            view["expires_at"] = _timestamp(expires)
        view["reason"] = verdict.reason
        seq = self._emit("approval.requested", view)
        self._requests[request_id] = {"state": "pending", "decision": None, "seq": seq, "view": to_json_value(view), "expires": expires}
        self._waiting = request_id
        intent.update(stage="deferred", request=request_id)
        self._set_status("awaiting_approval")

    def _binding_holds(self, view: dict) -> bool:
        workspace = self._workspace
        if workspace is None:
            return True
        if "base_hashes" in view:
            return all(workspace.file_digest(path) == known for path, known in view["base_hashes"].items())
        return workspace.revision() == view.get("workspace_revision")

    def _invoke_tool(self, intent: dict) -> None:
        action, effect, tool = intent["action"], intent["effect"], intent["tool"]
        name, args = action["name"], action["args"]
        workspace, call = self._workspace, self._new_call()
        handles: dict[str, Any] = {}
        started: dict[str, Any] = {"call": call, "effect": effect, "tool": name, "args": args}
        if workspace is not None:
            handles["workspace"] = workspace.handle(tool.spec["effects"], self._config.get("grants", []))
            started.update(workspace=workspace.id, workspace_revision=handles["workspace"]["revision"])
        self._emit("tool.started", started)
        deadline_ms = self._deadlines["tool_ms"]
        context = ToolCall(id=call, effect=effect, run=self._id, deadline_ms=deadline_ms, handles=to_json_value(handles))
        try:
            value, evidence = self._checked_reply(tool, tool.function(to_json_value(args), context))
            error = None
        except ToolError as exc:
            error = _adapter_error(exc.error, TOOL_PASS_THROUGH, "tool_failed")
        except DeadlineExceeded as exc:
            error = make_error(
                "deadline_exceeded", f"{name} ran longer than its deadline and was stopped", {"deadline_ms": exc.deadline_ms}
            )
        except Exception as exc:  # an adapter that broke is a failed tool call, not a failed runtime
            error = make_error("tool_failed", f"the tool {name} broke: {type(exc).__name__}: {exc}")
        if error is not None:
            self._tool_failed(intent, error, call)
            return
        completed: dict[str, Any] = {"call": call, "effect": effect, "tool": name}
        if _inline(value):
            completed["value"] = value
        if workspace is not None:
            completed["workspace_revision"] = workspace.revision()
        self._emit("tool.completed", completed)
        bound = []
        for item in evidence:
            # The engine, never the tool, binds evidence to the call and to the revision
            # the call was given.
            entry = dict(item)
            entry.update(call=call, effect=effect, tool=name)
            if workspace is not None:
                entry.update(workspace=workspace.id, revision=handles["workspace"]["revision"])
            self._ledger.append(entry)
            self._emit("evidence.recorded", {"evidence": entry})
            bound.append(entry)
        event: dict[str, Any] = {"type": "tool", "name": name, "value": value}
        if bound:
            event["evidence"] = bound
        self._event = to_json_value(event)
        self._intent = None

    @staticmethod
    def _checked_reply(tool: Tool, reply: Any) -> tuple[Any, list[dict]]:
        """Validate what a tool returned: a value, and evidence as plain observations."""
        if not isinstance(reply, dict) or "value" not in reply or set(reply) - {"value", "evidence"}:
            raise ToolError("tool_failed", "the tool returned no value", {"cause": make_error("invalid_message", "a tool reply has a value and optionally evidence")})
        try:
            reply = to_json_value(reply)
        except (TypeError, ValueError) as exc:
            raise ToolError("tool_failed", "the tool returned something that is not JSON", {"cause": make_error("invalid_message", str(exc))}) from None
        value, evidence = reply["value"], reply.get("evidence", [])
        if "output_schema" in tool.spec:
            found = validation_problem(value, tool.spec["output_schema"])
            if found is not None:
                path, why = found
                raise ToolError(
                    "validation_failed",
                    f"the value of {tool.name} does not satisfy its output schema: {why}",
                    {"stage": "output", "path": path, "reason": why},
                )
        problem = None
        if not isinstance(evidence, list):
            problem = "evidence is not an array"
        else:
            for item in evidence:
                if not isinstance(item, dict) or set(item) - {"name", "passed", "summary", "data"}:
                    problem = "evidence carries only name, passed, summary and data; the engine binds it"
                elif not is_name(item.get("name")) or not isinstance(item.get("passed"), bool):
                    problem = "an evidence item needs a name and a boolean passed"
                elif "summary" in item and not isinstance(item["summary"], str):
                    problem = "the summary of an evidence item is not a string"
        if problem is not None:
            raise ToolError("tool_failed", "the tool returned invalid evidence", {"cause": make_error("invalid_message", problem)})
        return value, evidence


# =========================================================================== start


def _refuse(code: str, message: str, **data: Any) -> HarnessError:
    return HarnessError(code, message, data)


def _config_error(reason: str) -> HarnessError:
    return HarnessError("validation_failed", reason, {"stage": "config", "reason": reason})


def _positive_integer(value: Any) -> bool:
    return isinstance(value, int) and not isinstance(value, bool) and value >= 1


def _worker_environment(worker: dict) -> dict[str, str]:
    environment: dict[str, str] = {}
    for name, value in worker.get("env", {}).items():
        if isinstance(value, str):
            environment[name] = value
        elif isinstance(value, dict) and set(value) == {"from"} and isinstance(value["from"], str):
            if value["from"] not in os.environ:
                raise _config_error(f"the worker needs the environment variable {value['from']}, which is not set")
            environment[name] = os.environ[value["from"]]
        else:
            raise _refuse("invalid_message", "a worker env value is a string or {\"from\": NAME}", path=f"/workers/env/{name}")
    return environment


def _checked_config(config: Any, controllers: dict, providers: dict, tools: dict[str, Tool]) -> tuple[dict, Any, dict[str, Tool]]:
    """Validate the run configuration and resolve what it refers to.

    Shape faults are `invalid_message`. References to things that do not exist, and
    features this prototype does not have, are `validation_failed` with `data.stage`
    `config`. Nothing is created unless the whole configuration is acceptable.
    """
    try:
        config = to_json_value(config)
    except (TypeError, ValueError) as exc:
        raise _refuse("invalid_message", f"the configuration is not JSON: {exc}", path="") from None
    if not isinstance(config, dict):
        raise _refuse("invalid_message", "the configuration is not an object", path="")
    known = ("version", "controller", "models", "tools", "workers", "policy", "verify", "context", "budget", "grants", "deadlines")
    for name in config:
        if name not in known and not name.startswith("x_"):
            raise _refuse("invalid_message", f"{name!r} is not a member of a run configuration", path=f"/{name}")
    if config.get("version") != 1 or isinstance(config.get("version"), bool):
        raise _refuse("invalid_message", "this runtime reads configuration version 1", path="/version")

    # models
    models = config.get("models", {})
    if not isinstance(models, dict):
        raise _refuse("invalid_message", "models is not an object", path="/models")
    for role, binding in models.items():
        if not is_name(role) or not isinstance(binding, dict) or not is_name(binding.get("provider")):
            raise _refuse("invalid_message", "a model binding needs a role name and a provider name", path=f"/models/{role}")
        if set(binding) - {"provider", "model", "options", "fallback"}:
            raise _refuse("invalid_message", "a model binding has provider, model, options and fallback", path=f"/models/{role}")
        if "fallback" in binding:
            raise _config_error("model fallback is not available in this prototype")
        if binding["provider"] not in providers:
            raise _config_error(f"no model provider named {binding['provider']} is available")

    # tools
    names = config.get("tools", [])
    if not isinstance(names, list) or any(not is_name(name) for name in names) or len(set(names)) != len(names):
        raise _refuse("invalid_message", "tools is not a list of distinct names", path="/tools")
    for name in names:
        if name not in tools:
            raise _config_error(f"no tool named {name} is available")
    run_tools = {name: tools[name] for name in names}

    # policy, verify, grants, budget, deadlines
    if "policy" in config:
        found = policies.problem(config["policy"])
        if found is not None:
            if isinstance(config["policy"], dict) and "kind" in config["policy"]:
                raise _config_error(found)
            raise _refuse("invalid_message", found, path="/policy")
    if "verify" in config:
        verify = config["verify"]
        require = verify.get("require") if isinstance(verify, dict) else None
        if set(verify if isinstance(verify, dict) else ()) != {"require"} or not isinstance(require, list) or any(
            not is_name(name) for name in require
        ):
            raise _refuse("invalid_message", "verify is {\"require\": [names]}", path="/verify")
    grants = config.get("grants", [])
    if not isinstance(grants, list) or any(grant not in _EFFECT_CLASSES for grant in grants):
        raise _refuse("invalid_message", "grants is not a list of side-effect classes", path="/grants")
    budget = config.get("budget", {})
    if not isinstance(budget, dict):
        raise _refuse("invalid_message", "budget is not an object", path="/budget")
    for name, limit in budget.items():
        if name not in ("max_steps", "max_tokens", "max_elapsed_ms", "max_cost_usd", "max_concurrency"):
            raise _refuse("invalid_message", f"{name!r} is not a limit", path=f"/budget/{name}")
        if name in ("max_elapsed_ms", "max_cost_usd"):
            raise _config_error(f"the limit {name} is not enforced by this prototype; it enforces max_steps and max_tokens")
        if not _positive_integer(limit):
            raise _refuse("invalid_message", f"{name} is not a positive integer", path=f"/budget/{name}")
    deadlines = config.get("deadlines", {})
    if not isinstance(deadlines, dict) or set(deadlines) - set(DEFAULT_DEADLINES) or any(
        not _positive_integer(value) for value in deadlines.values()
    ):
        raise _refuse("invalid_message", "deadlines are positive integers named decide_ms, model_ms and tool_ms", path="/deadlines")
    if "context" in config:
        raise _config_error("context builders are not available in this prototype")

    # controller
    controller = config.get("controller")
    if not isinstance(controller, dict) or set(controller) - {"kind", "name", "worker", "options"}:
        raise _refuse("invalid_message", "controller is {kind, name, worker?, options?}", path="/controller")
    kind, name = controller.get("kind"), controller.get("name")
    if kind not in ("builtin", "host", "worker") or not is_name(name):
        raise _refuse("invalid_message", "controller needs a kind (builtin, host or worker) and a name", path="/controller")
    if ("worker" in controller) != (kind == "worker"):
        raise _refuse("invalid_message", "controller.worker is required for kind worker and forbidden otherwise", path="/controller/worker")
    workers = config.get("workers", {})
    if not isinstance(workers, dict):
        raise _refuse("invalid_message", "workers is not an object", path="/workers")
    for worker_name, worker in workers.items():
        command = worker.get("command") if isinstance(worker, dict) else None
        if (
            not is_name(worker_name)
            or not isinstance(command, list)
            or not command
            or any(not isinstance(part, str) or not part for part in command)
            or set(worker) - {"command", "handshake", "env", "provides"}
        ):
            raise _refuse("invalid_message", "a worker is {command: [program, arguments...], handshake?, env?, provides?}", path=f"/workers/{worker_name}")
    if kind == "builtin":
        if name not in REFERENCE_CONTROLLERS:
            raise _config_error(f"no built-in controller is named {name}")
        connection: Any = FunctionController(REFERENCE_CONTROLLERS[name])
    elif kind == "host":
        if name not in controllers or not callable(controllers[name]):
            raise _config_error(f"the host provides no controller named {name}")
        connection = FunctionController(controllers[name])
    else:
        worker = workers.get(controller["worker"])
        if worker is None:
            raise _config_error(f"no worker named {controller['worker']} is configured")
        if worker.get("handshake", True) is not False:
            raise _config_error("this prototype runs workers without a handshake only: set handshake to false and list what the worker provides")
        provided = worker.get("provides", {}).get("controllers", []) if isinstance(worker.get("provides"), dict) else []
        if not any(isinstance(item, dict) and item.get("name") == name for item in provided):
            raise _config_error(f"the worker {controller['worker']} does not provide a controller named {name}")
        connection = WorkerController(worker["command"], _worker_environment(worker))
    return config, connection, run_tools


def start(
    task_input: Any,
    config: dict,
    *,
    run_id: str = "run_1",
    controllers: dict[str, Callable] | None = None,
    providers: dict[str, Any] | None = None,
    tools: Iterable[Tool] = (),
    workspace: Workspace | None = None,
    clock: Callable[[], float] = time.time,
    decide_op: bool = True,
) -> Run:
    """Create a run and advance it until it needs the host or has ended.

    `task_input` is handed to the controller verbatim. `config` is a run configuration in
    the shape of the protocol's `RunConfig`; `controllers`, `providers` and `tools` are
    what the host itself provides for it to refer to. `clock` returns the wall-clock time
    in seconds and is used only for the deadlines of approval requests.

    `decide_op=False` sends decide requests in the short form without `"op":"decide"`,
    which the protocol permits and every controller must accept.
    """
    if not is_id(run_id):
        raise _refuse("invalid_message", "a run ID is 1 to 200 printable ASCII characters without spaces", path="/run")
    try:
        task_input = to_json_value(task_input)
    except (TypeError, ValueError) as exc:
        raise _refuse("invalid_message", f"the task input is not JSON: {exc}", path="/task/input") from None
    registry: dict[str, Tool] = {}
    for tool in tools:
        found = spec_problem(tool.spec)
        if found is not None:
            raise _config_error(f"a tool cannot be registered: {found}")
        if tool.name in registry:
            raise _config_error(f"the tool name {tool.name} is provided twice")
        registry[tool.name] = tool
    checked, connection, run_tools = _checked_config(config, dict(controllers or {}), dict(providers or {}), registry)
    run = Run(
        run_id=run_id,
        task_input=task_input,
        config=checked,
        controller=connection,
        providers=dict(providers or {}),
        tools=run_tools,
        workspace=workspace,
        clock=clock,
        decide_op=decide_op,
    )
    run._advance()
    return run


__all__ = ["Run", "start", "FINAL_STATES"]
