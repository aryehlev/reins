"""The canonical chat shapes of model adapters (section 7.7). Image and document blocks and structured output are
revision 1.4 (chat features ``image``, ``document`` and ``structured``, :class:`reins.ChatFeature`)."""

from __future__ import annotations

import base64
from dataclasses import dataclass, field
from typing import Any, Union

from ._record import MISSING, Record, encode
from .types import ModelUsage

__all__ = [
    "USER",
    "ASSISTANT",
    "STOP_END",
    "STOP_TOOL_CALLS",
    "STOP_MAX_TOKENS",
    "STOP_STOP_SEQUENCE",
    "STOP_REFUSAL",
    "ContentBlock",
    "TextBlock",
    "ToolUseBlock",
    "ToolResultBlock",
    "MediaSource",
    "ImageBlock",
    "DocumentBlock",
    "IMAGE_MEDIA_TYPES",
    "DOCUMENT_MEDIA_TYPES",
    "base64_source",
    "artifact_source",
    "text_source",
    "image_from_bytes",
    "user_blocks",
    "tool_result_parts",
    "Message",
    "ChatTool",
    "StructuredRequest",
    "ChatRequest",
    "ProposedCall",
    "ChatOutput",
    "ToolCallDelta",
    "ChatDelta",
    "user_text",
    "assistant_text",
]

USER = "user"
ASSISTANT = "assistant"

STOP_END = "end"
STOP_TOOL_CALLS = "tool_calls"
STOP_MAX_TOKENS = "max_tokens"
STOP_STOP_SEQUENCE = "stop_sequence"
STOP_REFUSAL = "refusal"


@dataclass
class TextBlock(Record):
    text: str
    type: str = "text"


@dataclass
class ToolUseBlock(Record):
    id: str
    name: str
    input: dict[str, Any] = field(default_factory=dict)
    type: str = "tool_use"


@dataclass
class ToolResultBlock(Record):
    """The result of a proposed tool call: ``content`` is a string or a list of text and image blocks
    (:func:`tool_result_parts`)."""

    tool_use_id: str
    content: Any = ""
    is_error: bool | None = None
    type: str = "tool_result"

    @classmethod
    def from_json(cls, value: Any) -> "ToolResultBlock":  # type: ignore[override]
        block = super().from_json(value)
        if isinstance(block.content, list):
            block.content = [_block(part) for part in block.content]
        return block


#: The media types of a ``base64`` source of an image block.
IMAGE_MEDIA_TYPES = ("image/png", "image/jpeg", "image/gif", "image/webp")
#: The media types of a ``base64`` source of a document block.
DOCUMENT_MEDIA_TYPES = ("application/pdf", "text/plain")


@dataclass
class MediaSource(Record):
    """Where the bytes of an image or a document block come from (section 7.7, revision 1.4): the bytes
    themselves (``type`` ``base64``, with a media type the block restricts), an artifact of the run or of a
    descendant (``artifact``: ``ref`` and optionally ``run``; the runtime replaces it with the bytes before the
    call, so a provider never sees it), or plain text (``text``, document blocks only). Build it with
    :func:`base64_source`, :func:`artifact_source` or :func:`text_source`."""

    type: str
    media_type: str | None = None
    data: str | None = None
    ref: str | None = None
    run: str | None = None
    extra: dict[str, Any] = field(default_factory=dict, repr=False)

    def bytes(self) -> bytes:
        """The bytes of a ``base64`` or a ``text`` source. An ``artifact`` source has none here: the runtime
        resolves it before a model sees it."""
        if self.type == "base64":
            return base64.b64decode(self.data or "", validate=True)
        if self.type == "text":
            return (self.data or "").encode("utf-8")
        raise ValueError(f"a {self.type} source carries no bytes")


def base64_source(media_type: str, data: bytes) -> MediaSource:
    """A source holding the bytes, with their media type."""
    return MediaSource(type="base64", media_type=media_type, data=base64.b64encode(bytes(data)).decode("ascii"))


def artifact_source(ref: str, run: str | None = None) -> MediaSource:
    """A source naming an artifact of the run of the call, or of ``run``, which must be the run of the call or
    one of its descendants."""
    return MediaSource(type="artifact", ref=ref, run=run)


def text_source(text: str) -> MediaSource:
    """A plain-text source, for a document block."""
    return MediaSource(type="text", media_type="text/plain", data=text)


@dataclass
class ImageBlock(Record):
    """An image (chat feature ``image``), in a user message or in the content of a ``tool_result`` block. The
    source is a ``base64`` source of one of :data:`IMAGE_MEDIA_TYPES`, or an ``artifact`` source."""

    source: MediaSource
    type: str = "image"


@dataclass
class DocumentBlock(Record):
    """A document (chat feature ``document``), in a user message: a ``base64`` source of one of
    :data:`DOCUMENT_MEDIA_TYPES`, a ``text`` source or an ``artifact`` source, and an optional title."""

    source: MediaSource
    title: str | None = None
    type: str = "document"


def image_from_bytes(media_type: str, data: bytes) -> ImageBlock:
    """An image block holding the bytes, with their media type."""
    return ImageBlock(base64_source(media_type, data))


ContentBlock = Union[TextBlock, ToolUseBlock, ToolResultBlock, ImageBlock, DocumentBlock, dict]


def _block(value: Any) -> Any:
    if not isinstance(value, dict):
        return value
    kind = value.get("type")
    if kind == "text":
        return TextBlock.from_json(value)
    if kind == "tool_use":
        return ToolUseBlock.from_json(value)
    if kind == "tool_result":
        return ToolResultBlock.from_json(value)
    if kind == "image" and isinstance(value.get("source"), dict):
        return ImageBlock.from_json(value)
    if kind == "document" and isinstance(value.get("source"), dict):
        return DocumentBlock.from_json(value)
    return value


def tool_result_parts(tool_use_id: str, *parts: TextBlock | ImageBlock, is_error: bool = False) -> ToolResultBlock:
    """The result of a proposed tool call as a list of text and image blocks."""
    for part in parts:
        if not isinstance(part, (TextBlock, ImageBlock)):
            raise TypeError(f"the content of a tool_result block holds text and image blocks, not {type(part).__name__}")
    return ToolResultBlock(tool_use_id, list(parts), True if is_error else None)


@dataclass
class Message:
    """A message of a conversation: ``content`` is a string or a list of content blocks. ``raw`` carries
    provider-specific members a provider gave back, to be sent to that provider again."""

    role: str
    content: str | list[ContentBlock] = ""
    raw: dict[str, Any] | None = None

    def to_json(self) -> dict[str, Any]:
        out: dict[str, Any] = {"role": self.role, "content": encode(self.content)}
        if self.raw:
            out["raw"] = self.raw
        return out

    @classmethod
    def from_json(cls, value: dict[str, Any]) -> "Message":
        content = value.get("content", "")
        if isinstance(content, list):
            content = [_block(block) for block in content]
        return cls(role=value.get("role", ""), content=content, raw=value.get("raw"))

    @property
    def text(self) -> str:
        """The text of the message: the string content, or its text blocks joined."""
        if isinstance(self.content, str):
            return self.content
        return "".join(block.text for block in self.content if isinstance(block, TextBlock))


def user_text(text: str) -> Message:
    return Message(role=USER, content=text)


def user_blocks(*blocks: ContentBlock) -> Message:
    """A user message with blocks: text, image and document blocks (and tool results)."""
    return Message(role=USER, content=list(blocks))


def assistant_text(text: str) -> Message:
    return Message(role=ASSISTANT, content=text)


@dataclass
class ChatTool(Record):
    """A tool offered to the model."""

    name: str
    description: str = ""
    input_schema: Any = field(default_factory=lambda: {"type": "object"})


@dataclass
class StructuredRequest(Record):
    """The answer a chat request with ``structured`` asks for (section 7.7, revision 1.4): its name, for the
    provider, an optional description, for the model, and the JSON Schema it must satisfy (an object or a
    boolean, which must not reference resources outside itself)."""

    name: str
    schema: Any = field(default_factory=dict)
    description: str | None = None
    extra: dict[str, Any] = field(default_factory=dict, repr=False)


@dataclass
class ChatRequest(Record):
    """The canonical request of a model adapter (``args`` of ``invoke model:<name>``). ``structured`` (revision
    1.4, chat feature ``structured``) asks for one JSON value that satisfies a schema, returned as
    :attr:`ChatOutput.structured`; it cannot be combined with ``tools``."""

    messages: list[Message] = field(default_factory=list)
    system: str | None = None
    tools: list[ChatTool] | None = None
    max_tokens: int | None = None
    temperature: float | None = None
    stop: list[str] | None = None
    options: dict[str, Any] | None = None
    structured: StructuredRequest | None = None
    extra: dict[str, Any] = field(default_factory=dict, repr=False)


@dataclass
class ProposedCall(Record):
    """A tool call the model proposes."""

    id: str
    name: str
    args: Any = field(default_factory=dict)


@dataclass
class ChatOutput(Record):
    """The canonical output of a model adapter. ``structured`` (revision 1.4) is the answer of a request with
    ``structured``: one JSON value; :data:`reins.MISSING` when absent (``None`` is an explicit ``null``)."""

    text: str = ""
    tool_calls: list[ProposedCall] = field(default_factory=list)
    stop: str = STOP_END
    usage: ModelUsage = field(default_factory=ModelUsage)
    raw: dict[str, Any] | None = None
    structured: Any = MISSING
    extra: dict[str, Any] = field(default_factory=dict, repr=False)


@dataclass
class ToolCallDelta(Record):
    index: int
    id: str | None = None
    name: str | None = None
    args_delta: str | None = None


@dataclass
class ChatDelta(Record):
    """A stream item of a model adapter."""

    text: str | None = None
    tool_call: ToolCallDelta | None = None
    usage: ModelUsage | None = None
