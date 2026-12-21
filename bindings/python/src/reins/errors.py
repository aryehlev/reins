"""Errors: the error object of the protocol (section 4) as an exception, and the code registry."""

from __future__ import annotations

import re
from typing import Any, Mapping

__all__ = [
    "Code", "CODES", "Error", "ConnectionClosed", "MAX_RETRY_AFTER", "code_of", "is_run_owned", "registered",
    "application_code", "retry_after",
]


class Code:
    """The codes of the registry (section 4.2). Application codes match ``x_[a-z0-9_]{1,62}``."""

    INVALID_MESSAGE = "invalid_message"
    UNSUPPORTED_VERSION = "unsupported_version"
    UNSUPPORTED_OP = "unsupported_op"
    UNSUPPORTED_ACTION = "unsupported_action"
    UNSUPPORTED_CAPABILITY = "unsupported_capability"
    MISMATCHED_REPLY = "mismatched_reply"
    NOT_FOUND = "not_found"
    CONFLICT = "conflict"
    STALE_REVISION = "stale_revision"
    REQUEST_NOT_PENDING = "request_not_pending"
    ALREADY_RESOLVED = "already_resolved"
    REQUEST_EXPIRED = "request_expired"
    REQUEST_INVALIDATED = "request_invalidated"
    DENIED = "denied"
    BUDGET_EXCEEDED = "budget_exceeded"
    DEADLINE_EXCEEDED = "deadline_exceeded"
    CANCELLED = "cancelled"
    ISOLATION_UNAVAILABLE = "isolation_unavailable"
    VALIDATION_FAILED = "validation_failed"
    VERIFICATION_FAILED = "verification_failed"
    TOOL_FAILED = "tool_failed"
    MODEL_FAILED = "model_failed"
    CONTROLLER_FAILED = "controller_failed"
    UNKNOWN_OUTCOME = "unknown_outcome"
    LEASE_EXPIRED = "lease_expired"
    UNAUTHORIZED = "unauthorized"
    BLOCKED = "blocked"
    INTERNAL = "internal"


#: Every code of the registry, in the order of section 4.2.
CODES: tuple[str, ...] = (
    Code.INVALID_MESSAGE,
    Code.UNSUPPORTED_VERSION,
    Code.UNSUPPORTED_OP,
    Code.UNSUPPORTED_ACTION,
    Code.UNSUPPORTED_CAPABILITY,
    Code.MISMATCHED_REPLY,
    Code.NOT_FOUND,
    Code.CONFLICT,
    Code.STALE_REVISION,
    Code.REQUEST_NOT_PENDING,
    Code.ALREADY_RESOLVED,
    Code.REQUEST_EXPIRED,
    Code.REQUEST_INVALIDATED,
    Code.DENIED,
    Code.BUDGET_EXCEEDED,
    Code.DEADLINE_EXCEEDED,
    Code.CANCELLED,
    Code.ISOLATION_UNAVAILABLE,
    Code.VALIDATION_FAILED,
    Code.VERIFICATION_FAILED,
    Code.TOOL_FAILED,
    Code.MODEL_FAILED,
    Code.CONTROLLER_FAILED,
    Code.UNKNOWN_OUTCOME,
    Code.LEASE_EXPIRED,
    Code.UNAUTHORIZED,
    Code.BLOCKED,
    Code.INTERNAL,
)

_APPLICATION = re.compile(r"x_[a-z0-9_]{1,62}\Z")


def registered(code: str) -> bool:
    """Whether code is in the registry."""
    return code in CODES


def application_code(code: str) -> bool:
    """Whether code is an application-defined code (section 4.4)."""
    return bool(_APPLICATION.match(code))


class Error(Exception):
    """The error object of the protocol (section 4.1) as an exception.

    Errors the runtime returns, errors of served handlers and run failures are all :class:`Error`. ``data``
    is ``None`` when the object has no ``data`` member; ``retryable`` is ``None`` when it has no
    ``retryable`` member (which means false).
    """

    code: str
    message: str
    retryable: bool | None
    data: dict[str, Any] | None

    def __init__(
        self,
        code: str,
        message: str,
        *,
        retryable: bool | None = None,
        data: Mapping[str, Any] | None = None,
    ):
        super().__init__(code, message)
        self.code = code
        self.message = message
        self.retryable = retryable
        self.data = dict(data) if data is not None else None

    def __str__(self) -> str:
        return f"{self.code}: {self.message}"

    def __repr__(self) -> str:
        parts = [repr(self.code), repr(self.message)]
        if self.retryable is not None:
            parts.append(f"retryable={self.retryable!r}")
        if self.data is not None:
            parts.append(f"data={self.data!r}")
        return f"Error({', '.join(parts)})"

    def __eq__(self, other: object) -> bool:
        if not isinstance(other, Error):
            return NotImplemented
        return (
            self.code == other.code
            and self.message == other.message
            and bool(self.retryable) == bool(other.retryable)
            and self.data == other.data
        )

    __hash__ = Exception.__hash__

    def to_json(self) -> dict[str, Any]:
        """The error object."""
        out: dict[str, Any] = {"code": self.code, "message": self.message}
        if self.retryable is not None:
            out["retryable"] = self.retryable
        if self.data is not None:
            out["data"] = self.data
        return out

    @classmethod
    def from_json(cls, value: Any) -> "Error":
        """The error of an error object. A value that is not an error object gives an ``internal`` error
        that says so."""
        if not isinstance(value, dict) or not isinstance(value.get("code"), str) or not isinstance(
            value.get("message"), str
        ):
            return cls(Code.INTERNAL, f"an error object was expected, not {value!r}")
        retryable = value.get("retryable")
        data = value.get("data")
        return cls(
            value["code"],
            value["message"],
            retryable=retryable if isinstance(retryable, bool) else None,
            data=data if isinstance(data, dict) else None,
        )

    @property
    def registered(self) -> bool:
        """Whether the code is in the registry."""
        return registered(self.code)

    @property
    def cause(self) -> "Error | None":
        """The error under ``data.cause``, as a script controller and the runtime record a failed action."""
        if not self.data or not isinstance(self.data.get("cause"), dict):
            return None
        cause = self.data["cause"]
        if not isinstance(cause.get("code"), str):
            return None
        return Error.from_json(cause)

    def with_data(self, **members: Any) -> "Error":
        """A copy with members added to ``data``."""
        data = dict(self.data or {})
        data.update(members)
        return Error(self.code, self.message, retryable=self.retryable, data=data)

    def data_str(self, key: str) -> str:
        """``data[key]`` when it is a string, else ``""``."""
        value = (self.data or {}).get(key)
        return value if isinstance(value, str) else ""


class ConnectionClosed(Error):
    """The connection to the runtime (or the worker's connection to its runtime) is closed. Its code is
    ``internal``; the message says why, once."""

    def __init__(self, message: str = "the connection to the runtime is closed"):
        super().__init__(Code.INTERNAL, message)


class TransportError(Error):
    """An operation over HTTP got no protocol answer (protocol section 11.3): the connection failed or
    closed, the request timed out, or the answer was not one the protocol defines (a status it does not
    use, a body that is not JSON, a status that does not belong to the error code it carries). Its code is
    ``internal``. The outcome of the operation is unknown, as for a lost reply on a pipe: repeat it under
    the rules of section 10.3. The client stays usable."""

    def __init__(self, message: str):
        super().__init__(Code.INTERNAL, message)


def describe(exc: BaseException) -> str:
    """``str(exc)``, or a description of the exception when it has no string form (a ``__str__`` that
    raises), so that reporting a failure never fails itself."""
    try:
        return str(exc)
    except Exception:  # noqa: BLE001 - any failure of a foreign __str__
        return f"a {type(exc).__name__} that cannot be converted to a string"


def describe_repr(exc: BaseException) -> str:
    """``repr(exc)``, or a description when the exception's ``__repr__`` raises."""
    try:
        return repr(exc)
    except Exception:  # noqa: BLE001 - any failure of a foreign __repr__
        return f"<a {type(exc).__name__} without a repr>"


def code_of(error: BaseException | None) -> str:
    """The code of an :class:`Error`, or ``""``."""
    return error.code if isinstance(error, Error) else ""


#: The longest wait :func:`retry_after` returns, in seconds.
MAX_RETRY_AFTER = 3600.0


def is_run_owned(error: BaseException | None) -> bool:
    """Whether the error is a ``conflict`` with ``data.reason`` ``run_owned``: another live process owns the run
    (section 10.3); :func:`retry_after` says how long its lease may still last."""
    return isinstance(error, Error) and error.code == Code.CONFLICT and isinstance(error.data, Mapping) and error.data.get("reason") == "run_owned"


def retry_after(error: BaseException | None) -> float | None:
    """How long, in seconds, until the lease of the process that owns the run expires, after which a ``resume``
    can take the run over: ``data.retry_after_ms`` of a ``run_owned`` conflict (sections 4.3 and 10.3, revision
    1.4), as the runtime that answered sees it. None for any other error, and when the member is absent (the
    runtime does not know, or predates revision 1.4) or is not a non-negative integer. The value is at most
    :data:`MAX_RETRY_AFTER`. A runtime may take a run over sooner (it may prove the owner has ended), so this is the
    longest sensible wait, not the shortest::

        try:
            await client.resume(run)
        except reins.Error as error:
            wait = reins.retry_after(error)
            if wait is None:
                raise
            await asyncio.sleep(wait)  # another process owns the run for at most this long
    """
    if not is_run_owned(error):
        return None
    assert isinstance(error, Error) and isinstance(error.data, Mapping)
    value = error.data.get("retry_after_ms")
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        return None
    if isinstance(value, float) and (value != value or value in (float("inf"), float("-inf")) or not value.is_integer()):
        return None
    if value < 0:
        return None
    return min(float(value) / 1000.0, MAX_RETRY_AFTER)
