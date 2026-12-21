"""A worker of the Python worker SDK for the end-to-end tests of protocol revision 1.4 (test_extensions_runtime.py).
Over a pipe the runtime starts it from a run's ``config.workers``; with ``$REINS_URL`` set it serves as a remote
worker (``$REINS_TOKEN_FILE``, ``$REINS_WORKER``), prints ``ready`` once announced and stops on SIGTERM. It serves:

* the controller ``look``, which declares ``run_info``: it calls the tool ``snap``, reads the image the tool put
  with the artifacts of its decide request, sends the image to the model role ``eyes`` and finishes with what it
  saw and the role's chat features from its run information;
* the tool ``snap``: puts a one-pixel PNG as a binary artifact of its call, reads it back whole and returns its
  reference;
* the model ``eyes``, which declares the chat feature ``image``: it answers with the first message's text and the
  media type and size of the image it received;
* the context builder ``brief``: puts one message before the model action's messages;
* the observer ``watch``: appends each batch (run, event types, dropped) as a JSON line to the file named by
  ``$REINS_TEST_OBSERVED``.
"""

from __future__ import annotations

import base64
import json
import os
from typing import Any

import reins
from reins import worker

#: A PNG of one pixel.
PIXEL = base64.b64decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR42mP438AAAAQBAYD718vxAAAAAElFTkSuQmCC")


class Look:
    """snap, then eyes on the image snap put, then finish."""

    capabilities = ["run_info"]
    description = "Looks at the picture the tool snap takes."

    async def decide(self, call: reins.DecideCall) -> reins.Decision:
        event = call.event
        if event.type == "start":
            return reins.Decision(reins.call_tool("snap", {}))
        if event.type == "tool":
            image = event.value["image"]
            assert call.artifacts is not None
            # A decide request reads the artifacts it names; it creates none.
            chunk = await call.artifacts.read(image, limit=8)
            try:
                await call.artifacts.put_value("text", "from a decide request")
                put = "accepted"
            except reins.Error as exc:
                put = exc.code
            args = {
                "messages": [
                    {
                        "role": "user",
                        "content": [
                            {"type": "text", "text": "What is in the image?"},
                            {"type": "image", "source": {"type": "artifact", "ref": image}},
                        ],
                    }
                ],
                "max_tokens": 16,
            }
            state = {"image": image, "read": chunk.next, "put": put}
            return reins.Decision(reins.call_model("eyes", args), state=state)
        info = call.run_info
        output = dict(call.state)
        output["seen"] = event.value["text"]
        output["features"] = info.features("eyes") if info is not None else None
        return reins.Decision(reins.finish(output))


@reins.tool("snap", description="Takes a picture.", input_schema={"type": "object"}, idempotent=True)
async def snap(call: reins.ToolCall, progress: Any) -> Any:
    assert call.artifacts is not None
    ref = await call.artifacts.put_value("binary", PIXEL, "image/png")
    content, descriptor = await call.artifacts.read_all(ref.ref)
    return {"image": ref.ref, "same": content == PIXEL, "bytes": descriptor.bytes, "media_type": descriptor.media_type}


class Eyes:
    """A model that sees images."""

    features = ["image"]

    async def call(self, call: reins.ModelCall, delta: Any) -> Any:
        messages = call.args["messages"]
        first = messages[0]["content"]
        image = next(block for block in messages[-1]["content"] if block.get("type") == "image")
        source = image["source"]
        size = len(base64.b64decode(source["data"])) if source.get("type") == "base64" else -1
        return {"text": f"{first}|{source.get('media_type')}|{size}", "stop": "end"}


def brief(request: reins.ContextRequest) -> reins.ContextValue:
    """The model action's args with one message before the first."""
    args = dict(request.args)
    args["messages"] = [{"role": "user", "content": "Brief."}] + list(args.get("messages") or [])
    return reins.ContextValue.from_json(
        {"args": args, "items": [{"source": "worker", "ref": "brief", "bytes": 6, "selected": True}]}
    )


def watch(batch: reins.ObserverBatch) -> None:
    """Appends the batch to $REINS_TEST_OBSERVED."""
    line = json.dumps({"run": batch.run, "types": [event.type for event in batch.events], "dropped": batch.dropped,
                       "events": [event.raw for event in batch.events]})
    with open(os.environ["REINS_TEST_OBSERVED"], "a", encoding="utf-8") as out:
        out.write(line + "\n")


HANDLERS: dict[str, Any] = {
    "controllers": {"look": Look()},
    "tools": [snap],
    "models": {"eyes": Eyes()},
    "context_builders": {"brief": brief},
    "observers": {"watch": watch},
    "capabilities": ["model", "tool", "finish", "fail", "run_info"],
    "name": "py-served",
}

if __name__ == "__main__":
    if os.environ.get(worker.URL_ENV):
        worker.serve_http(ready=lambda _: print("ready", flush=True), **HANDLERS)
    else:
        worker.serve(**HANDLERS)
