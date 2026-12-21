"""The extensions test worker of the Python worker SDK (conformance/README.md, "The extensions test worker";
protocol revision 1.4). The runtime starts it from a run's ``config.workers``; the scenarios workers-run-info,
workers-controller-capabilities, workers-context-builder and workers-artifacts play it.

Its hello result offers ``model``, ``tool``, ``finish``, ``fail`` and ``run_info`` and the worker capabilities
``provide`` and ``artifacts``. Every value it returns and every output it finishes with has ``served_by``
``"python"``. It serves:

* the controllers ``ext.run-info`` (declares no capabilities), ``ext.signals`` (declares ``input`` and
  ``signal``) and ``ext.plain`` (declares ``input``);
* the tools ``ext.capture`` and ``ext.parity``, which put and read artifacts during their calls;
* the context builder ``ext.context``.
"""

from __future__ import annotations

import json
from typing import Any

import reins
from reins import worker

SDK = "python"

#: The text artifact ext.capture keeps to itself, per run: ext.parity reads it and must be refused.
KEPT: dict[str, str] = {}


class RunInfoController:
    """Finishes at its first decide request with the request's run_info."""

    description = "Finishes with the run information of its first decide request."

    def decide(self, call: reins.DecideCall) -> reins.Decision:
        info = call.run_info.to_json() if call.run_info is not None else None
        return reins.Decision(reins.finish({"run_info": info, "served_by": SDK}))


class Asker:
    """Asks for input, then finishes with the response's value (and with the signals' inputs when ``signals``)."""

    def __init__(self, capabilities: list[str], signals: bool):
        self.capabilities = capabilities
        self.signals = signals

    def decide(self, call: reins.DecideCall) -> reins.Decision:
        if call.event.type == "start":
            return reins.Decision(reins.ask_input("Steer?"))
        output: dict[str, Any] = {}
        if self.signals:
            output["signals"] = [signal.input for signal in call.signals]
        output["value"] = call.event.result()
        output["served_by"] = SDK
        return reins.Decision(reins.finish(output))


@reins.tool(
    "ext.capture",
    description="Puts its content as a json artifact and returns its reference.",
    input_schema={"type": "object", "properties": {"content": {"type": "string"}}, "required": ["content"]},
    idempotent=True,
)
async def capture(call: reins.ToolCall, progress: Any) -> Any:
    assert call.artifacts is not None
    baseline = await call.artifacts.put_value("json", call.args["content"], "application/json")
    kept = await call.artifacts.put_value("text", "not for parity")
    KEPT[call.run] = kept.ref
    try:
        await call.artifacts.put(reins.ArtifactPut(kind="diff", content="--- a\n+++ b\n"))
        refused = "accepted"
    except reins.Error as exc:
        refused = exc.code
    return {"ref": baseline.ref, "diff_refused": refused, "served_by": SDK}


@reins.tool(
    "ext.parity",
    description="Reads the baseline artifact it is given and the one ext.capture kept.",
    input_schema={"type": "object", "properties": {"baseline": {"type": "string"}}, "required": ["baseline"]},
    idempotent=True,
)
async def parity(call: reins.ToolCall, progress: Any) -> Any:
    assert call.artifacts is not None
    content, _ = await call.artifacts.read_all(call.args["baseline"])
    try:
        await call.artifacts.read(KEPT.get(call.run, "missing"))
        secret = "read"
    except reins.Error as exc:
        secret = exc.code
    return {"baseline": json.loads(content), "secret": secret, "served_by": SDK}


def context(request: reins.ContextRequest) -> reins.ContextValue:
    """The model action's args with one message of context before the first message."""
    args = dict(request.args)
    text = f"Context from {SDK}."
    args["messages"] = [{"role": "user", "content": text}] + list(args.get("messages") or [])
    return reins.ContextValue.from_json({
        "args": args,
        "items": [{"source": "worker", "ref": SDK, "bytes": len(text.encode("utf-8")), "selected": True}],
    })


CONTROLLERS = {
    "ext.run-info": RunInfoController(),
    "ext.signals": Asker(["input", "signal"], signals=True),
    "ext.plain": Asker(["input"], signals=False),
}
TOOLS = [capture, parity]
CONTEXT_BUILDERS = {"ext.context": context}
CAPABILITIES = ["model", "tool", "finish", "fail", "run_info"]


if __name__ == "__main__":
    worker.serve(
        controllers=CONTROLLERS,
        tools=TOOLS,
        context_builders=CONTEXT_BUILDERS,
        capabilities=CAPABILITIES,
        name="py-extensions",
    )
