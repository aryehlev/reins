"""A scripted model provider: fixed responses, returned in order.

No inference happens. Each entry of the script is what one model call returns:

    {"value": <any JSON>}                                      the complete model output
    {"value": <any JSON>, "usage": {"input_tokens": 12, "output_tokens": 48}}
    {"error": {"code": "model_failed", "message": "..."}}      a structured failure

`usage` is whatever the script states; it is a fixed figure like the output itself, not
a measurement. When the script is exhausted every further call fails with `model_failed`.
"""

from __future__ import annotations

from typing import Any

from .errors import ModelError
from .wire import error_problem, to_json_value

_USAGE_MEMBERS = ("input_tokens", "output_tokens", "cache_read_tokens", "cache_write_tokens", "reasoning_tokens", "cost_usd")


class ScriptedProvider:
    """Model provider that replays a list of fixed responses."""

    name = "scripted"

    def __init__(self, responses: list[dict]) -> None:
        self._script = [self._checked(index, entry) for index, entry in enumerate(responses)]
        self._next = 0
        self.calls: list[dict] = []

    @staticmethod
    def _checked(index: int, entry: Any) -> dict:
        where = f"scripted response {index}"
        if not isinstance(entry, dict) or ("value" in entry) == ("error" in entry):
            raise ValueError(f"{where} must have exactly one of 'value' and 'error'")
        for name in entry:
            if name not in ("value", "error", "usage"):
                raise ValueError(f"{where}: {name!r} is not a member of a scripted response")
        entry = to_json_value(entry)
        if "error" in entry:
            problem = error_problem(entry["error"])
            if problem is not None:
                raise ValueError(f"{where}: {problem[0]}")
            if "usage" in entry:
                raise ValueError(f"{where}: a failure reports no usage")
        usage = entry.get("usage")
        if usage is not None:
            if not isinstance(usage, dict) or "input_tokens" not in usage or "output_tokens" not in usage:
                raise ValueError(f"{where}: usage needs input_tokens and output_tokens")
            for name, amount in usage.items():
                if name not in _USAGE_MEMBERS:
                    raise ValueError(f"{where}: {name!r} is not a member of usage")
                whole = name != "cost_usd"
                if isinstance(amount, bool) or not isinstance(amount, int if whole else (int, float)) or amount < 0:
                    raise ValueError(f"{where}: usage.{name} is not a non-negative {'integer' if whole else 'number'}")
        return entry

    @property
    def remaining(self) -> int:
        """Number of scripted responses that have not been returned yet."""
        return len(self._script) - self._next

    def complete(self, role: str, args: dict) -> dict:
        """Return the next scripted response as `{"value": ..., "usage"?: ...}` or raise `ModelError`."""
        self.calls.append({"role": role, "args": to_json_value(args)})
        if self._next >= len(self._script):
            raise ModelError(
                "model_failed",
                "the scripted provider has no response left",
                {"provider": self.name, "scripted": len(self._script)},
            )
        entry = self._script[self._next]
        self._next += 1
        if "error" in entry:
            error = entry["error"]
            raise ModelError(error["code"], error["message"], error.get("data"), retryable=error.get("retryable"))
        return to_json_value({name: entry[name] for name in ("value", "usage") if name in entry})
