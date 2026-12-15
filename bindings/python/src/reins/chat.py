"""The canonical chat shapes of model adapters (section 7.7)."""

from __future__ import annotations

from dataclasses import dataclass, field
from typing import Any, Union

from ._record import Record, encode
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
    "Message",
    "ChatTool",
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
    tool_use_id: str
    content: Any = ""
    is_error: bool | None = None
    type: str = "tool_result"


ContentBlock = Union[TextBlock, ToolUseBlock, ToolResultBlock, dict]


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
    return value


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


def assistant_text(text: str) -> Message:
    return Message(role=ASSISTANT, content=text)


@dataclass
class ChatTool(Record):
    """A tool offered to the model."""

    name: str
    description: str = ""
    input_schema: Any = field(default_factory=lambda: {"type": "object"})


@dataclass
class ChatRequest(Record):
    """The canonical request of a model adapter (``args`` of ``invoke model:<name>``)."""

    messages: list[Message] = field(default_factory=list)
    system: str | None = None
    tools: list[ChatTool] | None = None
    max_tokens: int | None = None
    temperature: float | None = None
    stop: list[str] | None = None
    options: dict[str, Any] | None = None
    extra: dict[str, Any] = field(default_factory=dict, repr=False)


@dataclass
class ProposedCall(Record):
    """A tool call the model proposes."""

    id: str
    name: str
    args: Any = field(default_factory=dict)


@dataclass
class ChatOutput(Record):
    """The canonical output of a model adapter."""

    text: str = ""
    tool_calls: list[ProposedCall] = field(default_factory=list)
    stop: str = STOP_END
    usage: ModelUsage = field(default_factory=ModelUsage)
    raw: dict[str, Any] | None = None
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
