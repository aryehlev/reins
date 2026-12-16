"""A tool worker for the mixed-language tests, served with reins.worker.serve: ``text.stats`` counts the lines
and words of a text and reports evidence ``stats``.

The runtime starts it from a run's ``config.workers``. A TypeScript controller worker drives it in
``bindings/typescript/test/mixed.test.ts``, and a Go host's controller in ``bindings/go/mixed_test.go``; the
worker imports ``reins`` from this checkout, so those tests set ``PYTHONPATH`` in the worker's ``env``.
"""

from __future__ import annotations

from typing import Any

import reins
from reins import worker

STATS_INPUT = {
    "type": "object",
    "properties": {"text": {"type": "string"}},
    "required": ["text"],
    "additionalProperties": False,
}


@reins.tool(
    "text.stats",
    description="Counts the lines and the words of a text.",
    input_schema=STATS_INPUT,
    effects=[],
    idempotent=True,
)
def stats(call: reins.ToolCall, progress: Any) -> reins.ToolResult:
    text = call.args["text"]
    lines = len(text.splitlines())
    words = len(text.split())
    progress({"lines": lines})
    summary = f"{lines} lines, {words} words"
    return reins.ToolResult(
        {"lines": lines, "words": words, "served_by": "python"},
        [reins.Evidence("stats", words > 0, summary=summary)],
    )


if __name__ == "__main__":
    worker.serve(tools=[stats], name="text-tool-worker")
