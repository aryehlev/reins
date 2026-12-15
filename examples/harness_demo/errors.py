"""Structured errors (protocol section 4)."""

from __future__ import annotations

from typing import Any

# The closed registry of protocol version 1 (section 4.2).
ERROR_CODES = frozenset(
    {
        "invalid_message",
        "unsupported_version",
        "unsupported_op",
        "unsupported_action",
        "unsupported_capability",
        "mismatched_reply",
        "not_found",
        "conflict",
        "stale_revision",
        "request_not_pending",
        "already_resolved",
        "request_expired",
        "request_invalidated",
        "denied",
        "budget_exceeded",
        "deadline_exceeded",
        "cancelled",
        "isolation_unavailable",
        "validation_failed",
        "verification_failed",
        "tool_failed",
        "model_failed",
        "controller_failed",
        "unknown_outcome",
        "lease_expired",
        "unauthorized",
        "blocked",
        "internal",
    }
)

# Codes an adapter's error may keep (section 4.4). Anything else is wrapped.
TOOL_PASS_THROUGH = frozenset(
    {"tool_failed", "validation_failed", "stale_revision", "not_found", "cancelled", "isolation_unavailable", "internal"}
)
MODEL_PASS_THROUGH = frozenset({"model_failed", "validation_failed", "cancelled", "internal"})


def make_error(code: str, message: str, data: dict | None = None, *, retryable: bool | None = None) -> dict:
    """Build the error object `{code, message, retryable?, data?}`."""
    error: dict[str, Any] = {"code": code, "message": message}
    if retryable is not None:
        error["retryable"] = retryable
    if data:
        error["data"] = data
    return error


class HarnessError(Exception):
    """A typed error raised by a host-facing function.

    `code` is a protocol error code, `data` its machine-readable details. Hosts branch on
    `code` (and on `data`), never on the message.
    """

    def __init__(self, code: str, message: str, data: dict | None = None) -> None:
        super().__init__(f"{code}: {message}")
        self.code = code
        self.message = message
        self.data = dict(data) if data else {}

    @property
    def error(self) -> dict:
        """The error as the protocol's error object."""
        return make_error(self.code, self.message, self.data)


class ToolError(Exception):
    """Raised by a tool to return a structured error instead of a value."""

    def __init__(self, code: str, message: str, data: dict | None = None, *, retryable: bool | None = None) -> None:
        super().__init__(f"{code}: {message}")
        self.error = make_error(code, message, data, retryable=retryable)


class DeadlineExceeded(Exception):
    """Raised by the confined executor when a command outlived its deadline and was stopped."""

    def __init__(self, deadline_ms: int) -> None:
        super().__init__(f"the deadline of {deadline_ms} ms passed")
        self.deadline_ms = deadline_ms


class ModelError(Exception):
    """Raised by a model provider to return a structured error instead of output."""

    def __init__(self, code: str, message: str, data: dict | None = None, *, retryable: bool | None = None) -> None:
        super().__init__(f"{code}: {message}")
        self.error = make_error(code, message, data, retryable=retryable)
