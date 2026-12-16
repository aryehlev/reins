"""A tool worker for the mixed-language tests, served with reins.worker.serve: ``text.stats`` counts the lines
and words of a text and reports evidence ``stats``.

The runtime starts it from a run's ``config.workers``. A TypeScript controller worker drives it in
``bindings/typescript/test/mixed.test.ts``, and a Go host's controller in ``bindings/go/mixed_test.go``; the
worker imports ``reins`` from this checkout, so those tests set ``PYTHONPATH`` in the worker's ``env``.

With ``$REINS_URL`` set it is a remote worker instead (reins.worker.serve_http): it announces itself to that
endpoint as ``$REINS_WORKER`` with the token in the file ``$REINS_TOKEN_FILE``, prints ``ready`` once the
runtime took the announcement, and serves the same tool until SIGTERM. The conformance scenario
``workers-remote-tools`` starts it that way.
"""

from __future__ import annotations

import os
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
    if os.environ.get(worker.URL_ENV):
        worker.serve_http(tools=[stats], name="text-tool-worker", ready=lambda _: print("ready", flush=True))
    else:
        worker.serve(tools=[stats], name="text-tool-worker")
