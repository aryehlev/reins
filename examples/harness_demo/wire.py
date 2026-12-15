"""Framing and validation of the decide exchange.

This module is the part of the mini runtime that touches the wire: it serializes messages
as JSON Lines (protocol section 2), parses received lines strictly, and examines a decide
reply in the order the specification fixes (sections 2.7, 3.3 and 6.5). Only the base
capability set (`model`, `tool`, `finish`, `fail`) is ever negotiated here, so the shape it
accepts is the schema definition `DecideReplyBase`.

Nothing in this module depends on a JSON Schema library: the checks are written out, and
the test suite compares them with the schemas in `protocol/schema`.
"""

from __future__ import annotations

import hashlib
import json
import math
import re
from typing import Any

from .errors import ERROR_CODES, make_error

PROTOCOL_VERSION = 1
MAX_LINE_BYTES = 16 * 1024 * 1024
BASE_ACTIONS = ("model", "tool", "finish", "fail")
# Action types of version 1 that need a capability this runtime never negotiates.
GATED_ACTIONS = {"input": "input", "checkpoint": "checkpoint", "spawn": "children", "join": "children"}

_ID = re.compile(r"[!-~]{1,200}")
_NAME = re.compile(r"[A-Za-z0-9_][A-Za-z0-9_.-]{0,127}")
_APPLICATION_CODE = re.compile(r"x_[a-z0-9_]{1,62}")
_JSON_WHITESPACE = b" \t\r\n"


class Malformed(Exception):
    """A received line is not a message at all (section 2.1)."""


class Rejected(Exception):
    """A decision that the runtime does not accept (section 6.5)."""

    def __init__(self, code: str, message: str, data: dict | None = None) -> None:
        super().__init__(f"{code}: {message}")
        self.error = make_error(code, message, data)


# --------------------------------------------------------------------------- JSON values


def to_json_value(value: Any, _depth: int = 0) -> Any:
    """Return a deep copy of `value` made only of JSON types, or raise TypeError/ValueError.

    Tuples become arrays. Anything that JSON cannot represent exactly is refused instead
    of being coerced: object keys that are not strings, non-finite numbers, other types.
    """
    if _depth > 512:
        raise ValueError("value is nested too deeply")
    if value is None or isinstance(value, (bool, str)):
        return value
    if isinstance(value, int):
        return value
    if isinstance(value, float):
        if not math.isfinite(value):
            raise ValueError("NaN and Infinity are not JSON numbers")
        return value
    if isinstance(value, dict):
        copy = {}
        for key, item in value.items():
            if not isinstance(key, str):
                raise TypeError(f"object member names must be strings, not {type(key).__name__}")
            copy[key] = to_json_value(item, _depth + 1)
        return copy
    if isinstance(value, (list, tuple)):
        return [to_json_value(item, _depth + 1) for item in value]
    raise TypeError(f"{type(value).__name__} is not a JSON value")


def json_equal(left: Any, right: Any) -> bool:
    """Equality of JSON values: numbers compare numerically, `true` is not `1`."""
    if isinstance(left, bool) or isinstance(right, bool):
        return isinstance(left, bool) and isinstance(right, bool) and left == right
    if isinstance(left, (int, float)) and isinstance(right, (int, float)):
        return left == right
    if isinstance(left, dict) and isinstance(right, dict):
        return left.keys() == right.keys() and all(json_equal(left[key], right[key]) for key in left)
    if isinstance(left, list) and isinstance(right, list):
        return len(left) == len(right) and all(json_equal(a, b) for a, b in zip(left, right))
    return type(left) is type(right) and left == right


def encode(message: dict) -> str:
    """Serialize one message as the text of one line, without the line feed.

    The output contains no raw line feed or carriage return: JSON escapes them inside
    strings and nothing else is emitted between tokens.
    """
    return json.dumps(message, ensure_ascii=False, separators=(",", ":"), allow_nan=False)


def _unique_members(pairs: list[tuple[str, Any]]) -> dict:
    members: dict[str, Any] = {}
    for name, value in pairs:
        if name in members:
            raise ValueError(f"member {name!r} appears twice")
        members[name] = value
    return members


def _no_constants(name: str) -> Any:
    raise ValueError(f"{name} is not a JSON value")


def is_blank(raw: bytes) -> bool:
    """True for a line that is empty or holds only JSON whitespace; receivers ignore those."""
    return not raw.strip(_JSON_WHITESPACE)


def decode_line(raw: bytes) -> dict:
    """Parse one received line. Raise `Malformed` unless it is exactly one JSON object."""
    if len(raw) > MAX_LINE_BYTES:
        raise Malformed("the line is longer than 16 MiB")
    if raw.endswith(b"\n"):
        raw = raw[:-1]
    if raw.endswith(b"\r"):
        raw = raw[:-1]
    if raw.startswith(b"\xef\xbb\xbf"):
        raise Malformed("the line starts with a byte order mark")
    if b"\n" in raw or b"\r" in raw:
        raise Malformed("the line contains a raw line feed or carriage return")
    try:
        text = raw.decode("utf-8")
    except UnicodeDecodeError as exc:
        raise Malformed(f"the line is not valid UTF-8 ({exc.reason} at byte {exc.start})") from None
    try:
        value = json.loads(text, object_pairs_hook=_unique_members, parse_constant=_no_constants)
    except RecursionError:
        raise Malformed("the line is nested too deeply") from None
    except ValueError as exc:
        raise Malformed(f"the line is not a JSON text ({exc})") from None
    if not isinstance(value, dict):
        raise Malformed("the line is not a JSON object")
    try:
        # An unpaired surrogate escape decodes to a string, and a number such as 1e999 to
        # an infinity, that cannot be written again.
        json.dumps(value, ensure_ascii=False, allow_nan=False).encode("utf-8")
    except UnicodeEncodeError:
        raise Malformed("a string contains an unpaired surrogate") from None
    except ValueError:
        raise Malformed("a number is outside the range of a double") from None
    return value


# --------------------------------------------------------------------------- RFC 8785


def _es_number(number: float) -> str:
    """Serialize a finite float the way ECMAScript's Number::toString does."""
    if number == 0:
        return "0"
    sign = "-" if number < 0 else ""
    mantissa, _, exponent = repr(abs(number)).partition("e")
    whole, _, fraction = mantissa.partition(".")
    digits = (whole + fraction).lstrip("0")
    point = len(whole) + (int(exponent) if exponent else 0) - (len(whole + fraction) - len(digits))
    digits = digits.rstrip("0") or "0"
    count = len(digits)
    if count <= point <= 21:
        text = digits + "0" * (point - count)
    elif 0 < point <= 21:
        text = digits[:point] + "." + digits[point:]
    elif -6 < point <= 0:
        text = "0." + "0" * (-point) + digits
    else:
        exp = point - 1
        head = digits[0] + ("." + digits[1:] if count > 1 else "")
        text = f"{head}e{'+' if exp >= 0 else '-'}{abs(exp)}"
    return sign + text


def canonical_json(value: Any) -> str:
    """The RFC 8785 (JCS) canonical form of a JSON value."""
    if value is None:
        return "null"
    if value is True:
        return "true"
    if value is False:
        return "false"
    if isinstance(value, str):
        return json.dumps(value, ensure_ascii=False)
    if isinstance(value, int):
        return str(value) if abs(value) < 2**53 else _es_number(float(value))
    if isinstance(value, float):
        if not math.isfinite(value):
            raise ValueError("NaN and Infinity have no canonical form")
        return _es_number(value)
    if isinstance(value, dict):
        names = sorted(value, key=lambda name: name.encode("utf-16-be", "surrogatepass"))
        return "{" + ",".join(canonical_json(name) + ":" + canonical_json(value[name]) for name in names) + "}"
    if isinstance(value, (list, tuple)):
        return "[" + ",".join(canonical_json(item) for item in value) + "]"
    raise TypeError(f"{type(value).__name__} is not a JSON value")


def digest(data: bytes) -> str:
    """A digest in the protocol's form: `sha256:` and 64 lowercase hexadecimal digits."""
    return "sha256:" + hashlib.sha256(data).hexdigest()


def args_hash(args: dict) -> str:
    """Digest of the RFC 8785 canonical form of tool arguments; approvals are bound to it."""
    return digest(canonical_json(args).encode("utf-8"))


# --------------------------------------------------------------------------- shapes


def is_id(value: Any) -> bool:
    return isinstance(value, str) and _ID.fullmatch(value) is not None


def is_name(value: Any) -> bool:
    return isinstance(value, str) and _NAME.fullmatch(value) is not None


def pointer(*parts: str) -> str:
    """A JSON Pointer (RFC 6901) to a member, for `data.path` of `invalid_message`."""
    return "".join("/" + part.replace("~", "~0").replace("/", "~1") for part in parts)


def _invalid(message: str, *path: str) -> Rejected:
    return Rejected("invalid_message", message, {"path": pointer(*path)})


def _only_members(value: dict, allowed: tuple[str, ...], *path: str) -> None:
    for name in value:
        if name not in allowed:
            raise _invalid(f"{name!r} is not a member here", *path, name)


def error_problem(error: Any) -> tuple[str, tuple[str, ...]] | None:
    """Return `(what, path)` when `error` is not a valid error object, else None."""
    if not isinstance(error, dict):
        return "the error is not an object", ()
    for name in error:
        if name not in ("code", "message", "retryable", "data"):
            return f"{name!r} is not a member of an error", (name,)
    code = error.get("code")
    if not isinstance(code, str) or not (code in ERROR_CODES or _APPLICATION_CODE.fullmatch(code)):
        return "the error code is neither registered nor an application code starting with x_", ("code",)
    if not isinstance(error.get("message"), str):
        return "the error has no message string", ("message",)
    if "retryable" in error and not isinstance(error["retryable"], bool):
        return "retryable is not a boolean", ("retryable",)
    if "data" in error and not isinstance(error["data"], dict):
        return "the error data is not an object", ("data",)
    return None


def _check_error(error: Any, *path: str) -> None:
    problem = error_problem(error)
    if problem is not None:
        what, where = problem
        raise _invalid(what, *path, *where)


def check_decide_reply(message: dict, request_id: str) -> tuple[str, Any]:
    """Examine the reply to the decide request `request_id`.

    Returns `("decision", message)` for an acceptable decision and `("error", error)` for
    a well-formed error reply of the controller. Raises `Rejected` with the code that
    section 6.5 assigns otherwise. The order of the checks is that of section 2.7: a
    readable `id`, the version, the correlation, the capabilities, then the shape.
    """
    reply_id = message.get("id")
    if not isinstance(reply_id, str):
        raise _invalid("the reply has no string id, so it cannot be matched to a request", "id")
    version = message.get("v")
    if isinstance(version, bool) or not isinstance(version, (int, float)) or version != PROTOCOL_VERSION:
        data: dict[str, Any] = {"supported": {"min": PROTOCOL_VERSION, "max": PROTOCOL_VERSION}}
        if "v" in message:
            data = {"received": version, **data}
        raise Rejected("unsupported_version", "the reply does not carry protocol version 1", data)
    if reply_id != request_id:
        raise Rejected(
            "mismatched_reply",
            "the reply answers no request that is in flight",
            {"received": reply_id, "expected": request_id},
        )

    if "error" in message:
        if "state" in message or "action" in message:
            raise _invalid("the reply carries a decision and an error; exactly one payload form is allowed", "error")
        _only_members(message, ("v", "id", "error") + tuple(n for n in message if n.startswith("x_")))
        _check_error(message["error"], "error")
        return "error", message["error"]

    action = message.get("action")
    if isinstance(action, dict) and "type" in action:
        kind = action["type"]
        if not isinstance(kind, str) or kind not in BASE_ACTIONS:
            data = {"type": kind}
            if isinstance(kind, str) and kind in GATED_ACTIONS:
                data["capability"] = GATED_ACTIONS[kind]
                reason = f"action {kind!r} needs the capability {GATED_ACTIONS[kind]!r}, which was not negotiated"
            else:
                reason = "the action type is not one this runtime knows"
            raise Rejected("unsupported_action", reason, data)
    if "emit" in message:
        raise Rejected(
            "unsupported_capability", "emit needs the capability 'emit', which was not negotiated", {"capability": "emit"}
        )
    if isinstance(action, dict) and "workspace" in action:
        raise Rejected(
            "unsupported_capability",
            "workspace on an action needs the capability 'workspaces', which was not negotiated",
            {"capability": "workspaces"},
        )

    _only_members(message, ("v", "id", "state", "action") + tuple(n for n in message if n.startswith("x_")))
    if "state" not in message:
        raise _invalid("the decision does not return the next state", "state")
    if not isinstance(message["state"], dict):
        raise _invalid("state is not an object", "state")
    if "action" not in message:
        raise _invalid("the decision does not propose an action", "action")
    if not isinstance(action, dict):
        raise _invalid("action is not an object", "action")
    if "type" not in action:
        raise _invalid("the action has no type", "action", "type")
    kind = action["type"]
    if kind in ("model", "tool"):
        _only_members(action, ("type", "name", "args"), "action")
        if not is_name(action.get("name")):
            raise _invalid(f"a {kind} action needs a valid name", "action", "name")
        if not isinstance(action.get("args"), dict):
            raise _invalid(f"a {kind} action needs args, and args is an object", "action", "args")
    elif kind == "finish":
        _only_members(action, ("type", "output"), "action")
    else:
        _only_members(action, ("type", "error"), "action")
        if "error" not in action:
            raise _invalid("a fail action needs an error", "action", "error")
        _check_error(action["error"], "action", "error")
    return "decision", message
