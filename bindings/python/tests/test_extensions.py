"""Types and codecs of revision 1.4, phase 4: run information, provide, context builders and observers, artifacts
created during a call, structured output and media content. Each type reads and writes the protocol's valid
fixtures unchanged; the served handlers and ``provide`` are checked against a fake runtime (the wire as the
schemas define it); the lease steps of the artifact API against the HTTP fixtures."""

from __future__ import annotations

import asyncio
import base64
import json
from pathlib import Path
from typing import Any

import pytest

import reins
from reins import _json, _schema
from reins.chat import (
    ChatOutput,
    ChatRequest,
    DocumentBlock,
    ImageBlock,
    MediaSource,
    Message,
    StructuredRequest,
    TextBlock,
    ToolResultBlock,
)
from reins.extensions import (
    ArtifactPut,
    ContextRequest,
    ContextValue,
    ObserverBatch,
    ProvidedNames,
    Provision,
    RunInfo,
    WorkerArtifactParams,
    Withdrawal,
    artifact_put,
    lease_artifact_put,
    lease_artifact_read,
    provide_params,
)
from reins.types import ProvidedController, ProvidedModel

from conftest import run
from test_fake import attach_fake

FIXTURES = Path(__file__).resolve().parents[3] / "protocol" / "fixtures"
VALID = FIXTURES / "valid"


def fixture(kind: str, name: str) -> Any:
    return json.loads((VALID / kind / name).read_text())


def valid(file: str, definition: str, value: Any) -> None:
    issues = _schema.default().issues(_schema.definition(file, definition), value)
    assert not issues, [f"{issue.path}: {issue.reason}" for issue in issues]


# --- fixtures: each type reads and writes them unchanged ---------------------------------------------------


ROUND_TRIPS = [
    (RunInfo, "controller/RunInfo", "full.json"),
    (RunInfo, "controller/RunInfo", "minimal.json"),
    (ProvidedController, "common/ProvidedController", "name-only.json"),
    (ProvidedController, "common/ProvidedController", "with-capabilities.json"),
    (ProvidedModel, "common/ProvidedModel", "name-only.json"),
    (ProvidedModel, "common/ProvidedModel", "with-features.json"),
    (ArtifactPut, "common/ArtifactPut", "binary-base64.json"),
    (ArtifactPut, "common/ArtifactPut", "text.json"),
    (ContextValue, "adapter/ContextValue", "two-items.json"),
    (ContextValue, "adapter/ContextValue", "unchanged.json"),
    (MediaSource, "model/MediaSource", "artifact.json"),
    (MediaSource, "model/MediaSource", "base64.json"),
    (MediaSource, "model/MediaSource", "text.json"),
    (ImageBlock, "model/ImageBlock", "artifact-source.json"),
    (ImageBlock, "model/ImageBlock", "base64-webp.json"),
    (DocumentBlock, "model/DocumentBlock", "pdf-base64.json"),
    (DocumentBlock, "model/DocumentBlock", "text-source.json"),
    (StructuredRequest, "model/StructuredRequest", "object-schema.json"),
    (StructuredRequest, "model/StructuredRequest", "scalar-schema.json"),
    (ChatRequest, "model/ChatRequest", "document-text.json"),
    (ChatRequest, "model/ChatRequest", "image-base64.json"),
    (ChatRequest, "model/ChatRequest", "structured.json"),
    (ChatRequest, "model/ChatRequest", "tool-result-with-image.json"),
    (ChatOutput, "model/ChatOutput", "structured.json"),
    (ChatOutput, "model/ChatOutput", "text-end.json"),
]


@pytest.mark.parametrize("cls,kind,name", ROUND_TRIPS, ids=[f"{kind}/{name}" for _, kind, name in ROUND_TRIPS])
def test_each_type_reads_and_writes_its_fixtures(cls: Any, kind: str, name: str) -> None:
    value = fixture(kind, name)
    decoded = cls.from_json(value)
    assert decoded.to_json() == value
    assert _json.loads(_json.dumps_text(decoded.to_json())) == value


def test_the_media_blocks_are_typed_inside_a_chat_request() -> None:
    request = ChatRequest.from_json(fixture("model/ChatRequest", "tool-result-with-image.json"))
    blocks = [block for message in request.messages for block in (message.content if isinstance(message.content, list) else [])]
    results = [block for block in blocks if isinstance(block, ToolResultBlock)]
    assert results and any(isinstance(part, ImageBlock) for part in results[0].content)
    image = ChatRequest.from_json(fixture("model/ChatRequest", "image-base64.json"))
    first = [block for block in image.messages[0].content if isinstance(block, ImageBlock)][0]
    assert first.source.type == "base64" and first.source.bytes() == base64.b64decode(first.source.data)
    structured = ChatRequest.from_json(fixture("model/ChatRequest", "structured.json"))
    assert isinstance(structured.structured, StructuredRequest)


def test_the_structured_value_of_an_output_keeps_absent_null_and_false_apart() -> None:
    base = {"text": "", "tool_calls": [], "stop": "end", "usage": {"input_tokens": 1, "output_tokens": 1}}
    assert "structured" not in ChatOutput.from_json(base).to_json()
    assert ChatOutput.from_json({**base, "structured": None}).to_json()["structured"] is None
    assert ChatOutput.from_json({**base, "structured": False}).to_json()["structured"] is False
    valid("model.schema.json", "ChatOutput", ChatOutput.from_json({**base, "structured": False}).to_json())


def test_the_chat_helpers_build_valid_media_content() -> None:
    png = b"\x89PNG\r\n\x1a\n"
    image = reins.image_from_bytes("image/png", png)
    assert image.to_json() == {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": base64.b64encode(png).decode()}}
    assert image.source.bytes() == png
    document = DocumentBlock(reins.text_source("plain words"), title="notes")
    by_reference = ImageBlock(reins.artifact_source("art_12", run="port.lexer"))
    message = reins.user_blocks(TextBlock("Look at these."), image, document, by_reference)
    request = ChatRequest(messages=[message], structured=StructuredRequest("score", {"type": "integer"}))
    valid("model.schema.json", "ChatRequest", request.to_json())
    assert ChatRequest.from_json(request.to_json()).to_json() == request.to_json()
    result = reins.tool_result_parts("tu_1", TextBlock("the screenshot"), image)
    valid("model.schema.json", "ToolResultBlock", result.to_json())
    assert ToolResultBlock.from_json(result.to_json()).to_json() == result.to_json()
    with pytest.raises(TypeError):
        reins.tool_result_parts("tu_1", document)  # type: ignore[arg-type]
    assert isinstance(Message.from_json(message.to_json()).content[1], ImageBlock)


# --- run information ---------------------------------------------------------------------------------------


def test_run_information_answers_questions_about_the_run() -> None:
    info = RunInfo.from_json(fixture("controller/RunInfo", "full.json"))
    assert info.tool_names() == ["workspace.read", "parity"]
    assert info.has_tool("parity") and not info.has_tool("workspace.discard")
    spec = info.tool("parity")
    assert spec is not None and spec.effects == ["fs.read", "exec"]
    assert info.features("coder") == ["structured", "image"] and info.features("reviewer") == []
    assert info.features("missing") is None
    assert info.supports("coder", reins.ChatFeature.IMAGE) and not info.supports("reviewer", reins.ChatFeature.STRUCTURED)
    assert info.verify_require() == ["parity"]
    assert info.grants == ["fs.read", "fs.write", "exec"] and info.options == {"max_attempts": 3}
    minimal = RunInfo.from_json(fixture("controller/RunInfo", "minimal.json"))
    assert minimal.verify_require() == [] and minimal.tool("parity") is None


# --- provide -----------------------------------------------------------------------------------------------


def test_provide_params_match_the_fixtures() -> None:
    for name in ("add-and-withdraw.json", "context-builder.json", "withdraw-only.json"):
        params = fixture("host/ProvideRequest", name)["params"]
        provision = Provision.from_json(params["provides"]) if "provides" in params else None
        withdrawal = Withdrawal.from_json(params["withdraw"]) if "withdraw" in params else None
        assert provide_params(provision, withdrawal) == params, name
    names = ProvidedNames.from_json(fixture("host/ProvideReply", "names.json")["result"]["provides"])
    assert names.controllers == ["repair", "script"] and names.policies == [] and names.context_builders == ["repo-map"]


def test_provide_params_keep_an_empty_capability_list_and_drop_empty_kinds() -> None:
    provision = Provision(controllers=[ProvidedController("plain", capabilities=[])], tools=[], observers=[])
    withdrawal = Withdrawal(tools=["a", "a", "b"], models=[])
    params = provide_params(provision, withdrawal)
    assert params == {"provides": {"controllers": [{"name": "plain", "capabilities": []}]}, "withdraw": {"tools": ["a", "b"]}}
    valid("host.schema.json", "ProvideParams", params)
    assert ProvidedController("plain").to_json() == {"name": "plain"}
    for provision, withdrawal in [(None, None), (Provision(), Withdrawal()), (Provision(tools=[]), Withdrawal(models=[]))]:
        with pytest.raises(reins.Error) as raised:
            provide_params(provision, withdrawal)
        assert raised.value.code == reins.Code.INVALID_MESSAGE and raised.value.data == {"path": "/params"}


class Declares:
    description = "declares"

    def __init__(self, capabilities: Any = None, features: Any = None):
        if capabilities is not None:
            self.capabilities = capabilities
        if features is not None:
            self.features = features

    async def decide(self, call: reins.DecideCall) -> reins.Decision:
        return reins.Decision(reins.finish(None))

    async def call(self, call: Any, delta: Any) -> Any:
        return {"text": "", "tool_calls": [], "stop": "end", "usage": {"input_tokens": 0, "output_tokens": 0}}


def builder(request: ContextRequest) -> Any:
    return {"args": request.args, "items": [], "tokens": 1}


class Observer:
    description = "audit"

    def __init__(self) -> None:
        self.batches: list[ObserverBatch] = []

    def observe(self, batch: ObserverBatch) -> None:
        self.batches.append(batch)


def test_the_provision_of_served_handlers() -> None:
    async def main() -> None:
        client, fake = await attach_fake(
            controllers={"b": Declares(capabilities=["signal", "signal", "input"]), "a": Declares(capabilities=()), "plain": Declares()},
            models={"vision": Declares(features=["image"]), "text-only": Declares(features=[]), "plain": Declares()},
            context_builders={"repo-map": builder},
            observers={"audit": Observer()},
        )
        provision = client.provision()
        assert provision.to_json() == {
            "controllers": [{"name": "a", "description": "declares", "capabilities": []},
                            {"name": "b", "description": "declares", "capabilities": ["signal", "input"]}],
            "models": [{"name": "vision", "description": "declares", "features": ["image"]}],
            "context_builders": [{"name": "repo-map"}],
            "observers": [{"name": "audit", "description": "audit"}],
        }
        valid("host.schema.json", "HostProvision", provision.to_json())
        await client.close()
        fake.check()

    run(main())


def test_provide_sends_the_request_and_reads_the_names() -> None:
    async def main() -> None:
        client, fake = await attach_fake()
        params = fixture("host/ProvideRequest", "add-and-withdraw.json")["params"]
        asking = asyncio.create_task(client.provide(Provision.from_json(params["provides"]), Withdrawal.from_json(params["withdraw"])))
        request = await fake.next()
        assert request["op"] == "provide" and request["params"] == params
        reply = fixture("host/ProvideReply", "names.json")
        fake.send({**reply, "id": request["id"]})
        names = await asking
        assert names.to_json() == reply["result"]["provides"]
        # An item that does not validate is refused before anything is sent.
        with pytest.raises(reins.Error) as raised:
            await client.provide(Provision(controllers=[ProvidedController("bad name")]))
        assert raised.value.code == reins.Code.INVALID_MESSAGE and raised.value.data["path"].startswith("/params/provides/controllers/0")
        with pytest.raises(reins.Error) as raised:
            await client.provide(Withdrawal(tools=["x"]))  # type: ignore[arg-type]
        assert raised.value.code == reins.Code.INVALID_MESSAGE
        with pytest.raises(reins.Error) as raised:
            await client.provide()
        assert raised.value.code == reins.Code.INVALID_MESSAGE
        await fake.silent(0.2)
        # A refusal of the runtime is the error it sent.
        asking = asyncio.create_task(client.provide(withdrawal=Withdrawal(tools=["x"])))
        request = await fake.next()
        assert request["params"] == {"withdraw": {"tools": ["x"]}}
        fake.send({"v": 1, "id": request["id"], "error": {"code": "unsupported_capability", "message": "provide was not negotiated",
                                                          "data": {"capability": "provide"}}})
        with pytest.raises(reins.Error) as raised:
            await asking
        assert raised.value.code == reins.Code.UNSUPPORTED_CAPABILITY
        assert not client.has_capability(reins.Capability.PROVIDE)
        fake.check()
        await client.close()

    run(main())


# --- context builders and observers ------------------------------------------------------------------------


def invoke(capability: str, args: Any, call: str = "run_1/ctx_1", **members: Any) -> dict[str, Any]:
    return {"v": 1, "id": call, "op": "invoke", "run": "run_1", "capability": capability, "effect": "run_1/3", "args": args,
            "deadline_ms": 10000, **members}


def test_a_served_context_builder_answers_with_a_checked_value() -> None:
    seen: list[ContextRequest] = []

    def repo_map(request: ContextRequest) -> Any:
        seen.append(request)
        if request.role == "negative":
            return ContextValue(args=request.args, items=[], tokens=-1)
        if request.role == "not-a-value":
            return 42
        chat = request.chat()
        return ContextValue(
            args={**request.args, "system": "Files follow."},
            items=[reins.events.ContextItem(source="file", ref="lexer.py", bytes=1840, tokens=512, selected=True)],
            tokens=len(chat.messages) + 600,
        )

    class Builder:
        def assemble(self, request: ContextRequest) -> Any:
            return {"args": request.args, "items": [], "tokens": 0}

    async def main() -> None:
        client, fake = await attach_fake(context_builders={"repo-map": repo_map, "plain": Builder()})
        args = fixture("adapter/ContextArgs", "with-bounds.json")
        fake.send(invoke("context:repo-map", args, options={"depth": 2}, handles={"workspace": {"id": "ws_1", "kind": "local", "revision": "r1", "grants": ["fs.read"]}}))
        reply = await fake.next()
        assert reply["id"] == "run_1/ctx_1" and "value" in reply, reply
        assert reply["value"]["args"]["system"] == "Files follow."
        assert reply["value"]["tokens"] == 601 and reply["value"]["items"][0]["ref"] == "lexer.py"
        request = seen[-1]
        assert (request.role, request.max_tokens, request.max_bytes, request.options) == ("coder", 32000, 262144, {"depth": 2})
        assert request.workspace is not None and request.workspace.id == "ws_1" and request.effect == "run_1/3"
        assert 0 < request.remaining() <= 10
        fake.send(invoke("context:plain", fixture("adapter/ContextArgs", "chat-request.json"), call="run_1/ctx_2"))
        reply = await fake.next()
        assert reply["value"] == {"args": fixture("adapter/ContextArgs", "chat-request.json")["args"], "items": [], "tokens": 0}
        # Args that do not validate: invalid_message with the path inside args; the builder is not called.
        calls = len(seen)
        fake.send(invoke("context:repo-map", {"role": "coder", "args": {}, "max_tokens": 0}, call="run_1/ctx_3"))
        reply = await fake.next()
        assert reply["error"]["code"] == "invalid_message" and reply["error"]["data"]["path"] == "/args/max_tokens", reply
        assert len(seen) == calls
        # A value that does not validate is the builder's failure: internal, with the path inside the value.
        fake.send(invoke("context:repo-map", {"role": "negative", "args": {}}, call="run_1/ctx_4"))
        reply = await fake.next()
        assert reply["error"]["code"] == "internal" and reply["error"]["data"]["path"] == "/value/tokens", reply
        fake.send(invoke("context:repo-map", {"role": "not-a-value", "args": {}}, call="run_1/ctx_5"))
        reply = await fake.next()
        assert reply["error"]["code"] == "internal" and "ContextValue" in reply["error"]["message"], reply
        fake.send(invoke("context:missing", {"role": "coder", "args": {}}, call="run_1/ctx_6"))
        reply = await fake.next()
        assert reply["error"]["code"] == "unsupported_capability", reply
        fake.check()
        await client.close()

    run(main())


def test_a_served_observer_receives_its_batches() -> None:
    observer = Observer()

    def failing(batch: ObserverBatch) -> None:
        raise RuntimeError("the audit log is full")

    async def main() -> None:
        client, fake = await attach_fake(observers={"audit": observer, "failing": failing})
        args = fixture("adapter/ObserverArgs", "with-dropped.json")
        fake.send(invoke("observer:audit", args, call="run_1/obs_1"))
        reply = await fake.next()
        assert reply == {"v": 1, "id": "run_1/obs_1", "value": {}}, reply
        batch = observer.batches[-1]
        assert batch.observer == "audit" and batch.run == "run_1" and batch.dropped == 12
        assert [event.type for event in batch.events] == ["step.decided", "tool.completed"]
        fake.send(invoke("observer:audit", fixture("adapter/ObserverArgs", "one-event.json"), call="run_1/obs_2"))
        await fake.next()
        assert observer.batches[-1].dropped == 0
        # A batch is never empty: invalid_message, and the observer is not called.
        fake.send(invoke("observer:audit", {"events": []}, call="run_1/obs_3"))
        reply = await fake.next()
        assert reply["error"]["code"] == "invalid_message" and reply["error"]["data"]["path"] == "/args/events", reply
        assert len(observer.batches) == 2
        fake.send(invoke("observer:failing", args, call="run_1/obs_4"))
        reply = await fake.next()
        assert reply["error"]["code"] == "internal" and "the audit log is full" in reply["error"]["message"], reply
        fake.check()
        await client.close()

    run(main())


def test_the_invoke_fixtures_read_as_requests() -> None:
    context = fixture("adapter/InvokeRequest", "context-builder.json")
    request = ContextRequest.from_invoke(context, "repo-map", 0.0)
    assert request.builder == "repo-map" and request.role == context["args"]["role"]
    assert request.chat().to_json() == context["args"]["args"]
    observer = fixture("adapter/InvokeRequest", "observer-batch.json")
    batch = ObserverBatch.from_invoke(observer, "audit", 0.0)
    assert batch.observer == "audit" and len(batch.events) == len(observer["args"]["events"])


# --- artifacts ---------------------------------------------------------------------------------------------


def test_artifact_put_builds_each_kind() -> None:
    cases = [
        (artifact_put("json", {"failed": ["empty-input"]}, "application/json"),
         {"kind": "json", "content": "{\"failed\":[\"empty-input\"]}", "media_type": "application/json"}),
        (artifact_put("json", b"[1, 2]"), {"kind": "json", "content": "[1, 2]"}),
        (artifact_put("text", "parity: 410 of 412 cases passed"), fixture("common/ArtifactPut", "text.json")),
        (artifact_put("log", "line one\n".encode()), {"kind": "log", "content": "line one\n"}),
        (artifact_put("binary", base64.b64decode("JVBERi0xLjcK"), "application/pdf"), fixture("common/ArtifactPut", "binary-base64.json")),
    ]
    for put, expected in cases:
        assert put.to_json() == expected
        valid("common.schema.json", "ArtifactPut", put.to_json())
    assert cases[4][0].data() == b"%PDF-1.7\n" and cases[2][0].data() == b"parity: 410 of 412 cases passed"
    refused = [
        ("json", "{not json", "/content"),
        ("json", b"\xff", "/content"),
        ("json", {"x": float("nan")}, "/content"),
        ("text", b"\xff\xfe", "/content"),
        ("log", 12, "/content"),
        ("binary", "text", "/content"),
        ("diff", "---", "/kind"),
    ]
    for kind, content, path in refused:
        with pytest.raises(reins.Error) as raised:
            artifact_put(kind, content)
        assert raised.value.code == reins.Code.INVALID_MESSAGE and raised.value.data == {"path": path}, (kind, content)
    with pytest.raises(reins.Error) as raised:
        artifact_put("diff", "---")
    assert raised.value.message == 'kind: "diff" is not one of json, text, log, binary'
    with pytest.raises(reins.Error) as raised:
        artifact_put("text", "x", "")
    assert raised.value.data == {"path": "/media_type"}


def test_the_lease_steps_of_the_artifact_api_match_the_http_fixtures() -> None:
    worker = "/v1/workers/ci-runner"
    lease = "lease_Qm3nB8xY1cZ5vD0aL6tR2e"
    for name, params in [
        ("referenced.json", WorkerArtifactParams("call_7", "art_12", offset=0, limit=65536)),
        ("child-run.json", WorkerArtifactParams("port/4", "log_5f0c2a9e41b7d3c8", run="port.lexer", offset=0, limit=0)),
        ("not-referenced.json", WorkerArtifactParams("call_7", "diff_21")),
    ]:
        expected = json.loads((FIXTURES / "http" / "artifact_read" / name).read_text())["request"]
        assert lease_artifact_read(worker, lease, params) == (expected["method"], expected["target"]), name
    expected = json.loads((FIXTURES / "http" / "artifact_put" / "json.json").read_text())["request"]
    put = artifact_put("json", {"failed": ["empty-input"]}, "application/json")
    assert lease_artifact_put(worker, lease, put) == (expected["method"], expected["target"], expected["body"])
    # Segments are escaped.
    assert lease_artifact_read(worker, "a/b", WorkerArtifactParams("c", "r?x", run="p q"))[1] == f"{worker}/leases/a%2Fb/artifacts/r%3Fx?run=p%20q"
    for name in ("baseline.json", "child-run.json"):
        params = fixture("adapter/WorkerArtifactRequest", name)["params"]
        assert WorkerArtifactParams.from_json(params).to_json() == params


# --- capabilities ------------------------------------------------------------------------------------------


def test_the_capability_names_of_revision_1_4() -> None:
    assert reins.Capability.RUN_INFO in reins.ALL_CAPABILITIES
    assert reins.Capability.PROVIDE not in reins.ALL_CAPABILITIES and reins.Capability.ARTIFACTS not in reins.ALL_CAPABILITIES
    assert set(reins.HOST_CAPABILITIES) == {"remote_workers", "worker_policies", "provide", "artifacts"}
    assert reins.ChatFeature.ALL == ("structured", "image", "document")
    hello = {"v": 1, "id": "h0", "op": "hello", "params": {"protocol": {"min": 1, "max": 1}, "host": {"name": "t", "version": "0"},
                                                          "capabilities": ["run_info", "provide", "artifacts"]}}
    valid("host.schema.json", "HostHelloRequest", hello)


# --- retry_after_ms (phase 2) ------------------------------------------------------------------------------


def owned(**data: Any) -> reins.Error:
    return reins.Error(reins.Code.CONFLICT, "another process owns the run", data={"reason": "run_owned", **data})


@pytest.mark.parametrize(
    "error,expected",
    [
        (owned(retry_after_ms=1500), 1.5),
        (owned(retry_after_ms=0), 0.0),
        (owned(retry_after_ms=2.0), 0.002),
        (owned(retry_after_ms=3_600_000), 3600.0),
        (owned(retry_after_ms=10**15), reins.MAX_RETRY_AFTER),
        (owned(), None),
        (owned(retry_after_ms=-1), None),
        (owned(retry_after_ms=1.5), None),
        (owned(retry_after_ms=float("inf")), None),
        (owned(retry_after_ms=float("nan")), None),
        (owned(retry_after_ms="1500"), None),
        (owned(retry_after_ms=True), None),
        (owned(retry_after_ms=None), None),
        (reins.Error(reins.Code.CONFLICT, "busy", data={"reason": "not_in_flight", "retry_after_ms": 10}), None),
        (reins.Error(reins.Code.NOT_FOUND, "gone", data={"reason": "run_owned", "retry_after_ms": 10}), None),
        (reins.Error(reins.Code.CONFLICT, "no data"), None),
        (RuntimeError("not a protocol error"), None),
        (None, None),
    ],
)
def test_retry_after_reads_a_run_owned_conflict(error: Any, expected: float | None) -> None:
    assert reins.retry_after(error) == expected
    assert reins.is_run_owned(error) == (isinstance(error, reins.Error) and error.code == "conflict" and (error.data or {}).get("reason") == "run_owned")


def test_retry_after_reads_the_wire_form() -> None:
    reply = {"v": 1, "id": "h3", "error": {"code": "conflict", "message": "run_1 is owned by another process",
                                           "data": {"reason": "run_owned", "run": "run_1", "retry_after_ms": 4200}}}
    valid("common.schema.json", "ErrorReply", reply)
    error = reins.Error.from_json(_json.loads(_json.dumps_text(reply["error"])))
    assert reins.is_run_owned(error) and reins.retry_after(error) == 4.2
