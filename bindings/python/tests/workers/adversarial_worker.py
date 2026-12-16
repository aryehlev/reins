"""A worker for the adversarial worker tests: tools that echo, return what cannot be sent, stream deltas
too large for a line, raise an exception without a string form, and ignore their cancellation."""

from __future__ import annotations

import asyncio
import sys
from typing import Any

import reins
from reins import _json, worker


@reins.tool("echo", description="Returns its arguments.")
def echo(call: reins.ToolCall, progress: Any) -> Any:
    return call.args


@reins.tool("huge", description="Returns a value too large for one line.")
def huge(call: reins.ToolCall, progress: Any) -> Any:
    return "x" * _json.MAX_LINE


@reins.tool("surrogate", description="Returns half of a surrogate pair.")
def surrogate(call: reins.ToolCall, progress: Any) -> Any:
    return {"text": "\ud83d"}


@reins.tool("spam", description="Streams a delta too large for a line, then a small one.")
def spam(call: reins.ToolCall, progress: Any) -> Any:
    progress("y" * _json.MAX_LINE)
    progress({"text": "\udc00"})
    progress({"ok": True})
    return {"done": True}


class Unprintable(Exception):
    """An exception whose __str__ and __repr__ raise."""

    def __str__(self) -> str:
        raise RuntimeError("no string")

    def __repr__(self) -> str:
        raise RuntimeError("no repr")


@reins.tool("unprintable", description="Raises an exception without a string form.")
def unprintable(call: reins.ToolCall, progress: Any) -> Any:
    raise Unprintable()


@reins.tool("stubborn", description="Ignores its cancellation.")
async def stubborn(call: reins.ToolCall, progress: Any) -> Any:
    while True:
        try:
            await asyncio.sleep(3600)
        except asyncio.CancelledError:
            print(f"stubborn {call.id} ignored a cancellation", file=sys.stderr, flush=True)


if __name__ == "__main__":
    worker.serve(tools=[echo, huge, surrogate, spam, unprintable, stubborn], name="adversarial-worker", grace=1.0)
    print("the worker returned", file=sys.stderr)
