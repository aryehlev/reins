"""Templates and patterns of the compatibility suite's scenario format (conformance/README.md, "Templates"
and "Patterns"). Values are the trees :func:`json.loads` returns; numbers compare by value, and ``true`` is
not ``1``."""

from __future__ import annotations

import json
from typing import Any

TEMPLATES = frozenset({"$var", "$repeat", "$from"})
MATCHERS = frozenset({"$any", "$absent", "$type", "$contains", "$exact", "$len", "$prefix"})

#: The value of ``source`` when a template may not use ``$from``.
NO_SOURCE: Any = object()


class ScenarioError(Exception):
    """A failure of a scenario, with a message that says where."""


def short(value: Any) -> str:
    """Compact JSON of a value, cut at 300 characters."""
    try:
        text = json.dumps(value, ensure_ascii=False, separators=(",", ":"))
    except (TypeError, ValueError):
        text = repr(value)
    if len(text) > 300:
        return f"{text[:300]}... ({len(text.encode('utf-8'))} bytes)"
    return text


def keyword(value: Any) -> tuple[str, Any] | None:
    """The member of a one-member object whose name starts with ``$``."""
    if isinstance(value, dict) and len(value) == 1:
        ((name, argument),) = value.items()
        if name.startswith("$"):
            return name, argument
    return None


def is_number(value: Any) -> bool:
    return isinstance(value, (int, float)) and not isinstance(value, bool)


def is_integer(value: Any) -> bool:
    if isinstance(value, bool):
        return False
    return isinstance(value, int) or (isinstance(value, float) and value.is_integer())


def as_int(value: Any, what: str = "value") -> int:
    if not is_integer(value):
        raise ScenarioError(f"the {what} {short(value)} is not an integer")
    return int(value)


def expand(value: Any, saved: dict[str, Any], source: Any = NO_SOURCE) -> Any:
    """Replace ``{"$var": name}``, ``{"$repeat": [text, n]}`` and, with a source, ``{"$from": pointer}``."""
    found = keyword(value)
    if found is not None and found[0] in TEMPLATES:
        return _template(found[0], found[1], saved, source)
    if isinstance(value, list):
        return [expand(item, saved, source) for item in value]
    if isinstance(value, dict):
        return {key: expand(item, saved, source) for key, item in value.items()}
    return value


def _template(name: str, argument: Any, saved: dict[str, Any], source: Any) -> Any:
    if name == "$var":
        if not isinstance(argument, str) or argument not in saved:
            raise ScenarioError(f"no step saved the variable {short(argument)}")
        return saved[argument]
    if name == "$repeat":
        if (
            isinstance(argument, list)
            and len(argument) == 2
            and isinstance(argument[0], str)
            and is_integer(argument[1])
            and argument[1] >= 0
        ):
            return argument[0] * int(argument[1])
        raise ScenarioError(f"$repeat takes [text, count], not {short(argument)}")
    if source is NO_SOURCE:
        raise ScenarioError("$from is only allowed in host replies and in the fake runtime's messages")
    found, value = pointer(source, argument if isinstance(argument, str) else "\0")
    if not found:
        raise ScenarioError(f"$from {short(argument)}: the request has no such member")
    return value


def pointer(document: Any, path: str) -> tuple[bool, Any]:
    """Resolve a JSON Pointer (RFC 6901): (found, value)."""
    if path == "":
        return True, document
    if not path.startswith("/"):
        return False, None
    current = document
    for token in path[1:].split("/"):
        token = token.replace("~1", "/").replace("~0", "~")
        if isinstance(current, dict):
            if token not in current:
                return False, None
            current = current[token]
        elif isinstance(current, list):
            if not token.isdigit() or (len(token) > 1 and token.startswith("0")):
                return False, None
            index = int(token)
            if index >= len(current):
                return False, None
            current = current[index]
        else:
            return False, None
    return True, current


def equal(left: Any, right: Any) -> bool:
    """JSON equality: numbers by value, ``true`` is not ``1``."""
    if is_number(left) or is_number(right):
        return is_number(left) and is_number(right) and left == right
    if isinstance(left, bool) or isinstance(right, bool):
        return isinstance(left, bool) and isinstance(right, bool) and left == right
    if isinstance(left, list):
        return isinstance(right, list) and len(left) == len(right) and all(equal(a, b) for a, b in zip(left, right))
    if isinstance(left, dict):
        return (
            isinstance(right, dict)
            and len(left) == len(right)
            and all(key in right and equal(item, right[key]) for key, item in left.items())
        )
    return type(left) is type(right) and left == right


def type_name(value: Any) -> str:
    if value is None:
        return "null"
    if isinstance(value, bool):
        return "boolean"
    if is_number(value):
        return "number"
    if isinstance(value, str):
        return "string"
    if isinstance(value, list):
        return "array"
    if isinstance(value, dict):
        return "object"
    return type(value).__name__


def _escape(key: str) -> str:
    return key.replace("~", "~0").replace("/", "~1")


def check(pattern: Any, actual: Any, present: bool = True, path: str = "", strict: bool = False) -> str | None:
    """Match actual (``present`` false: the member is absent) against pattern. Returns None, or where the
    first mismatch is."""
    at = path or "/"
    found = keyword(pattern)
    if found is not None:
        name, argument = found
        if name in MATCHERS:
            return _matcher(name, argument, actual, present, at, strict)
        if name in TEMPLATES:
            return f"{at}: the template {name} was not expanded"
        return f"{at}: unknown matcher {name}"
    if not present:
        return f"{at}: missing, expected {short(pattern)}"
    if isinstance(pattern, dict):
        if not isinstance(actual, dict):
            return f"{at}: expected {short(pattern)}, got {short(actual)}"
        for key in sorted(pattern):
            problem = check(pattern[key], actual.get(key), key in actual, f"{path}/{_escape(key)}", strict)
            if problem is not None:
                return problem
        if strict:
            extra = sorted(key for key in actual if key not in pattern)
            if extra:
                return f"{at}: unexpected members {', '.join(extra)} in {short(actual)}"
        return None
    if isinstance(pattern, list):
        if not isinstance(actual, list):
            return f"{at}: expected {short(pattern)}, got {short(actual)}"
        if len(actual) != len(pattern):
            return f"{at}: expected {len(pattern)} items, got {len(actual)}: {short(actual)}"
        for index, item in enumerate(pattern):
            problem = check(item, actual[index], True, f"{path}/{index}", strict)
            if problem is not None:
                return problem
        return None
    if equal(pattern, actual):
        return None
    return f"{at}: expected {short(pattern)}, got {short(actual)}"


def _matcher(name: str, argument: Any, actual: Any, present: bool, at: str, strict: bool) -> str | None:
    if name == "$absent":
        return f"{at}: expected no member, got {short(actual)}" if present else None
    if not present:
        return f"{at}: missing, expected {name} {short(argument)}"
    if name == "$any":
        return None
    if name == "$type":
        if argument == "integer":
            return None if is_integer(actual) else f"{at}: expected a integer, got {short(actual)}"
        return None if type_name(actual) == argument else f"{at}: expected a {argument}, got {short(actual)}"
    if name == "$contains":
        if not isinstance(actual, list):
            return f"{at}: expected an array, got {short(actual)}"
        for item in actual:
            if check(argument, item, True, at, strict) is None:
                return None
        return f"{at}: no item matches {short(argument)}: {short(actual)}"
    if name == "$exact":
        return check(argument, actual, True, at, True)
    if name == "$len":
        if isinstance(actual, (str, list, dict)):
            length = len(actual)
        else:
            return f"{at}: $len of a {type_name(actual)}"
        if not is_integer(argument) or int(argument) != length:
            return f"{at}: expected length {short(argument)}, got {length}"
        return None
    # $prefix
    if not isinstance(actual, str) or not isinstance(argument, str) or not actual.startswith(argument):
        return f"{at}: expected a string starting with {short(argument)}, got {short(actual)}"
    return None
