"""A worker for the tests: a script controller, three tools and a model, served over standard input and
output with reins.worker.serve."""

from __future__ import annotations

import asyncio
import sys
import time
from typing import Any

import reins
from reins import worker


@reins.tool("shout", description="Upper-cases text.", idempotent=True)
def shout(call: reins.ToolCall, progress: Any) -> reins.ToolResult:
    progress({"step": 1})
    # A stray print must not reach the protocol: serve points file descriptor 1 at standard error.
    print("a stray print from the shout tool")
    return reins.ToolResult({"text": str(call.args.get("text", "")).upper()}, [reins.Evidence("shout", True)])


@reins.tool("sleepy", description="Sleeps until it is cancelled.")
async def sleepy(call: reins.ToolCall, progress: Any) -> Any:
    await asyncio.sleep(3600)


@reins.tool("polite", description="Waits in its thread until it is cancelled.")
def polite(call: reins.ToolCall, progress: Any) -> Any:
    call.cancelled.wait(30)
    time.sleep(0.2)
    return None


@reins.tool("stuck", description="Blocks its thread and ignores cancellation.")
def stuck(call: reins.ToolCall, progress: Any) -> Any:
    time.sleep(30)
    return None


async def echo_model(call: reins.ModelCall, delta: Any) -> reins.ChatOutput:
    delta({"text": "e"})
    return reins.ChatOutput(text="echo: " + call.chat().messages[0].text, stop=reins.chat.STOP_END)


async def probe(ctx: reins.ScriptContext, task: str) -> reins.Outcome:
    shouted = await ctx.tool("shout", text=task)
    reply = await ctx.model("coder", reins.ChatRequest(messages=[reins.chat.user_text(task)]))
    ctx.emit("x_seen", {"tool": shouted.value})
    return ctx.success(shout=shouted.text, model=reply["text"])


if __name__ == "__main__":
    worker.serve(
        controllers={"probe": reins.Script(probe)},
        tools=[shout, sleepy, polite, stuck],
        models={"echo": echo_model},
        name="sample-worker",
        grace=2.0,
    )
    print("the worker returned", file=sys.stderr)
