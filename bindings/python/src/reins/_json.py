"""JSON primitives the binding needs beyond :mod:`json`.

* the strict parse of one protocol line (section 2.1 of the specification): valid UTF-8 without a byte
  order mark, exactly one JSON text, no member name twice in one object, no ``NaN`` or ``Infinity``;
* the strict encoding of an outbound message: compact, UTF-8, and refused when a string holds an unpaired
  surrogate, which UTF-8 cannot carry (section 2.6);
* JSON value equality, where ``1`` equals ``1.0`` and ``true`` is not ``1``;
* the RFC 8785 canonical form that ``args_hash`` is computed over (section 10.4), and its digest;
* the text the Rust reference implementation's serde_json writes (:func:`serde_text`), which script
  controllers use to measure their journal exactly as the Rust controller does, and Rust's ``{:?}`` quoting
  of a string (:func:`rust_debug`), which appears in the script controller's messages.

Decoded values are the trees :func:`json.loads` produces: ``dict``, ``list``, ``str``, ``int``, ``float``,
``bool`` and ``None``. ``-0`` is decoded as the float ``-0.0`` so that its sign survives, as it does in the
Rust implementation.
"""

from __future__ import annotations

import hashlib
import json
import math
import unicodedata
from decimal import Decimal
from typing import Any, Iterator

__all__ = [
    "MAX_LINE",
    "Malformed",
    "blank",
    "parse_line",
    "parse_strict",
    "loads",
    "dumps",
    "dumps_text",
    "unpaired_surrogate",
    "kind",
    "equal",
    "canonical",
    "digest",
    "args_hash",
    "es_number",
    "serde_text",
    "serde_number",
    "ryu",
    "rust_debug",
]

#: The longest line the protocol allows, line feed included (section 2.1).
MAX_LINE = 16 << 20

_I64_MIN = -(1 << 63)
_U64_MAX = (1 << 64) - 1


class Malformed(ValueError):
    """A line that is not a well-formed message (section 2.1)."""


def blank(line: bytes) -> bool:
    """Whether a line is empty or holds only JSON whitespace; such a line is ignored."""
    return not line.strip(b" \t\r\n")


def _reject_constant(name: str) -> Any:
    raise Malformed(f"{name} is not a JSON number")


def _parse_float(text: str) -> float:
    value = float(text)
    if math.isinf(value):
        raise Malformed(f"the number {text} is out of the range of a double")
    return value


def _parse_int(text: str) -> Any:
    if text == "-0":
        return -0.0
    return int(text)


def _pairs(pairs: list[tuple[str, Any]]) -> dict[str, Any]:
    result: dict[str, Any] = {}
    for key, value in pairs:
        if key in result:
            raise Malformed(f"the member {json.dumps(key, ensure_ascii=False)} appears twice in one object")
        result[key] = value
    return result


_decoder = json.JSONDecoder(
    object_pairs_hook=_pairs,
    parse_constant=_reject_constant,
    parse_float=_parse_float,
    parse_int=_parse_int,
    strict=True,
)


def parse_strict(data: bytes | str) -> Any:
    """Parse one JSON text strictly. Every failure raises :class:`Malformed`."""
    if isinstance(data, str):
        text = data
        if len(text.encode("utf-8", "surrogatepass")) > MAX_LINE:
            raise Malformed(f"the line is longer than {MAX_LINE} bytes")
        if text.startswith("﻿"):
            raise Malformed("the line starts with a byte order mark")
    else:
        if len(data) > MAX_LINE:
            raise Malformed(f"the line is longer than {MAX_LINE} bytes")
        if data.startswith(b"\xef\xbb\xbf"):
            raise Malformed("the line starts with a byte order mark")
        try:
            text = data.decode("utf-8")
        except UnicodeDecodeError:
            raise Malformed("the line is not valid UTF-8") from None
    if not text.strip(" \t\r\n"):
        raise Malformed("the line holds no JSON text")
    try:
        value, end = _decoder.raw_decode(text, _skip(text, 0))
    except Malformed:
        raise
    except (ValueError, RecursionError) as error:
        raise Malformed(str(error)) from None
    if _skip(text, end) != len(text):
        raise Malformed("more than one JSON text on the line")
    return value


def _skip(text: str, index: int) -> int:
    while index < len(text) and text[index] in " \t\r\n":
        index += 1
    return index


def parse_line(data: bytes | str) -> dict[str, Any]:
    """Parse one line as a protocol message: :func:`parse_strict`, and the value must be an object."""
    value = parse_strict(data)
    if not isinstance(value, dict):
        raise Malformed(f"the line is a JSON {kind(value)}, not an object")
    return value


def loads(data: bytes | str) -> Any:
    """Decode a JSON text with the conventions of this module, without the line rules."""
    if isinstance(data, bytes):
        data = data.decode("utf-8")
    try:
        value, end = _decoder.raw_decode(data, _skip(data, 0))
    except Malformed:
        raise
    except (ValueError, RecursionError) as error:
        raise Malformed(str(error)) from None
    if _skip(data, end) != len(data):
        raise Malformed("more than one JSON text")
    return value


def unpaired_surrogate(value: Any, at: str = "") -> str | None:
    """The JSON Pointer of the first string (or member name) that holds an unpaired surrogate, or None.

    A line that is valid UTF-8 cannot hold a surrogate code point, and :mod:`json` joins an escaped pair, so
    a surrogate in a decoded string came from an unpaired escape such as ``"\\ud800"`` (section 2.6).
    """
    if isinstance(value, str):
        return at if _has_surrogate(value) else None
    if isinstance(value, list):
        for index, item in enumerate(value):
            found = unpaired_surrogate(item, f"{at}/{index}")
            if found is not None:
                return found
        return None
    if isinstance(value, dict):
        for key, item in value.items():
            where = pointer_append(at, key)
            if _has_surrogate(key):
                return where
            found = unpaired_surrogate(item, where)
            if found is not None:
                return found
    return None


def _has_surrogate(text: str) -> bool:
    return any("\ud800" <= character <= "\udfff" for character in text)


def pointer_append(base: str, segment: str) -> str:
    """``base`` followed by one JSON Pointer segment (RFC 6901 escaping)."""
    return base + "/" + segment.replace("~", "~0").replace("/", "~1")


def _default(value: Any) -> Any:
    to_json = getattr(value, "to_json", None)
    if callable(to_json):
        return to_json()
    if isinstance(value, (set, frozenset, tuple)):
        return list(value)
    raise TypeError(f"a {type(value).__name__} cannot be encoded as JSON")


def dumps_text(value: Any) -> str:
    """Compact JSON text of a value. Objects with a ``to_json()`` method are encoded through it."""
    return json.dumps(value, ensure_ascii=False, separators=(",", ":"), allow_nan=False, default=_default)


def dumps(value: Any) -> bytes:
    """Compact UTF-8 JSON of a value; a string that UTF-8 cannot carry raises ValueError."""
    text = dumps_text(value)
    try:
        return text.encode("utf-8")
    except UnicodeEncodeError:
        raise ValueError("a string holds an unpaired surrogate, which a message cannot carry") from None


def to_tree(value: Any) -> Any:
    """The decoded tree of a value: what it would be after encoding and decoding it."""
    if value is None or isinstance(value, (bool, str)):
        return value
    if isinstance(value, int):
        return value
    if isinstance(value, float):
        if math.isnan(value) or math.isinf(value):
            raise ValueError(f"{value} is not a JSON number")
        return value
    if isinstance(value, dict) and all(isinstance(key, str) for key in value):
        return {key: to_tree(item) for key, item in value.items()}
    if isinstance(value, list):
        return [to_tree(item) for item in value]
    return loads(dumps_text(value))


def kind(value: Any) -> str:
    """The JSON type of a decoded value, for messages."""
    if value is None:
        return "null"
    if isinstance(value, bool):
        return "boolean"
    if isinstance(value, (int, float)):
        return "number"
    if isinstance(value, str):
        return "string"
    if isinstance(value, (list, tuple)):
        return "array"
    if isinstance(value, dict):
        return "object"
    return type(value).__name__


def equal(a: Any, b: Any) -> bool:
    """Whether two decoded values are the same JSON value: numbers by value, ``true`` is not ``1``."""
    if isinstance(a, bool) or isinstance(b, bool):
        return isinstance(a, bool) and isinstance(b, bool) and a == b
    if a is None or b is None:
        return a is None and b is None
    if isinstance(a, (int, float)) and isinstance(b, (int, float)):
        return a == b  # exact between int and float in Python
    if isinstance(a, str) and isinstance(b, str):
        return a == b
    if isinstance(a, list) and isinstance(b, list):
        return len(a) == len(b) and all(equal(x, y) for x, y in zip(a, b))
    if isinstance(a, dict) and isinstance(b, dict):
        return a.keys() == b.keys() and all(equal(a[key], b[key]) for key in a)
    return False


# --- RFC 8785 ---------------------------------------------------------------------------------------------


def canonical(value: Any) -> str:
    """The RFC 8785 (JSON Canonicalization Scheme) form of a value, as reins-core's ``canonical_json``
    writes it: integers that fit 64 bits exactly, every other number as ECMAScript writes the nearest
    double, member names sorted by their UTF-16 code units."""
    out: list[str] = []
    _write_canonical(out, to_tree(value))
    return "".join(out)


def digest(data: bytes) -> str:
    """``sha256:`` followed by the lowercase hexadecimal SHA-256 of data."""
    return "sha256:" + hashlib.sha256(data).hexdigest()


def args_hash(value: Any) -> str:
    """The ``args_hash`` of a value: the digest of its canonical form."""
    return digest(canonical(value).encode("utf-8"))


def _utf16_key(text: str) -> bytes:
    return text.encode("utf-16-be", "surrogatepass")


def _write_canonical(out: list[str], value: Any) -> None:
    if value is None:
        out.append("null")
    elif value is True:
        out.append("true")
    elif value is False:
        out.append("false")
    elif isinstance(value, int):
        out.append(str(value) if _I64_MIN <= value <= _U64_MAX else es_number(float(value)))
    elif isinstance(value, float):
        out.append(es_number(value))
    elif isinstance(value, str):
        _write_canonical_string(out, value)
    elif isinstance(value, list):
        out.append("[")
        for index, item in enumerate(value):
            if index:
                out.append(",")
            _write_canonical(out, item)
        out.append("]")
    elif isinstance(value, dict):
        out.append("{")
        for index, key in enumerate(sorted(value, key=_utf16_key)):
            if index:
                out.append(",")
            _write_canonical_string(out, key)
            out.append(":")
            _write_canonical(out, value[key])
        out.append("}")
    else:  # pragma: no cover - to_tree leaves nothing else
        raise TypeError(type(value).__name__)


_SHORT_ESCAPES = {'"': '\\"', "\\": "\\\\", "\b": "\\b", "\t": "\\t", "\n": "\\n", "\f": "\\f", "\r": "\\r"}


def _write_canonical_string(out: list[str], text: str) -> None:
    out.append('"')
    for character in text:
        escaped = _SHORT_ESCAPES.get(character)
        if escaped is not None:
            out.append(escaped)
        elif character < " ":
            out.append(f"\\u{ord(character):04x}")
        else:
            out.append(character)
    out.append('"')


def _shortest(value: float) -> tuple[str, int]:
    """The shortest digits that round-trip a positive finite double, and the exponent n such that the value
    is 0.d1d2d3... × 10^n."""
    sign, digits, exponent = Decimal(repr(value)).as_tuple()
    text = "".join(str(digit) for digit in digits).lstrip("0")
    stripped = text.rstrip("0")
    assert isinstance(exponent, int)
    exponent += len(text) - len(stripped)
    return stripped, exponent + len(stripped)


def es_number(value: float) -> str:
    """ECMAScript's Number::toString of a double (ECMA-262, 6.1.6.1.20); non-finite values become null."""
    if value == 0:
        return "0"
    if math.isinf(value) or math.isnan(value):
        return "null"
    sign = ""
    if value < 0:
        sign = "-"
        value = -value
    digits, n = _shortest(value)
    k = len(digits)
    if k <= n <= 21:
        body = digits + "0" * (n - k)
    elif 0 < n <= 21:
        body = digits[:n] + "." + digits[n:]
    elif -6 < n <= 0:
        body = "0." + "0" * (-n) + digits
    else:
        e = n - 1
        exponent = ("+" if e >= 0 else "-") + str(abs(e))
        body = (digits if k == 1 else digits[0] + "." + digits[1:]) + "e" + exponent
    return sign + body


# --- serde_json ---------------------------------------------------------------------------------------------


def serde_text(value: Any) -> str:
    """The text serde_json writes for a decoded value after parsing it: compact; object members sorted by
    their UTF-8 bytes; only ``"``, ``\\`` and control characters escaped; integers that fit an i64 or a u64
    kept, every other number as a double in the shortest form that round-trips, the way serde_json formats
    it (``1.0``, ``1e+21``, ``1.5e-7``)."""
    out: list[str] = []
    _write_serde(out, to_tree(value))
    return "".join(out)


def serde_number(value: int | float) -> str:
    """How serde_json writes a decoded number."""
    if isinstance(value, int) and not isinstance(value, bool):
        if _I64_MIN <= value <= _U64_MAX:
            return str(value)
        return ryu(float(value))
    return ryu(value)


def ryu(value: float) -> str:
    """A finite double as serde_json writes it (the ryu algorithm): plain notation with ``.0`` for integers
    when the decimal exponent allows, otherwise scientific notation with ``e+`` or ``e-``."""
    if math.isnan(value) or math.isinf(value):
        return "null"
    sign = "-" if math.copysign(1.0, value) < 0 else ""
    value = abs(value)
    if value == 0:
        return sign + "0.0"
    digits, kk = _shortest(value)
    length = len(digits)
    k = kk - length
    if k >= 0 and kk <= 16:
        body = digits + "0" * k + ".0"
    elif 0 < kk <= 16:
        body = digits[:kk] + "." + digits[kk:]
    elif -5 < kk <= 0:
        body = "0." + "0" * (-kk) + digits
    else:
        e = kk - 1
        exponent = ("+" if e >= 0 else "") + str(e)
        body = (digits if length == 1 else digits[0] + "." + digits[1:]) + "e" + exponent
    return sign + body


_SERDE_ESCAPES = {'"': '\\"', "\\": "\\\\", "\b": "\\b", "\f": "\\f", "\n": "\\n", "\r": "\\r", "\t": "\\t"}


def _write_serde(out: list[str], value: Any) -> None:
    if value is None:
        out.append("null")
    elif value is True:
        out.append("true")
    elif value is False:
        out.append("false")
    elif isinstance(value, (int, float)):
        out.append(serde_number(value))
    elif isinstance(value, str):
        _write_serde_string(out, value)
    elif isinstance(value, list):
        out.append("[")
        for index, item in enumerate(value):
            if index:
                out.append(",")
            _write_serde(out, item)
        out.append("]")
    elif isinstance(value, dict):
        out.append("{")
        for index, key in enumerate(sorted(value, key=lambda text: text.encode("utf-8", "surrogatepass"))):
            if index:
                out.append(",")
            _write_serde_string(out, key)
            out.append(":")
            _write_serde(out, value[key])
        out.append("}")
    else:  # pragma: no cover - to_tree leaves nothing else
        raise TypeError(type(value).__name__)


def _write_serde_string(out: list[str], text: str) -> None:
    out.append('"')
    for character in text:
        escaped = _SERDE_ESCAPES.get(character)
        if escaped is not None:
            out.append(escaped)
        elif character < " ":
            out.append(f"\\u{ord(character):04x}")
        else:
            out.append(character)
    out.append('"')


def utf8_length(text: str) -> int:
    """The number of UTF-8 bytes of text."""
    return len(text.encode("utf-8", "surrogatepass"))


# --- Rust's {:?} --------------------------------------------------------------------------------------------

# Other_Grapheme_Extend, as the Go binding's tables (Unicode 15) list it.
_OTHER_GRAPHEME_EXTEND = (
    (0x09BE, 0x09BE), (0x09D7, 0x09D7), (0x0B3E, 0x0B3E), (0x0B57, 0x0B57), (0x0BBE, 0x0BBE),
    (0x0BD7, 0x0BD7), (0x0CC2, 0x0CC2), (0x0CD5, 0x0CD6), (0x0D3E, 0x0D3E), (0x0D57, 0x0D57),
    (0x0DCF, 0x0DCF), (0x0DDF, 0x0DDF), (0x1B35, 0x1B35), (0x200C, 0x200C), (0x302E, 0x302F),
    (0xFF9E, 0xFF9F), (0x1133E, 0x1133E), (0x11357, 0x11357), (0x114B0, 0x114B0), (0x114BD, 0x114BD),
    (0x115AF, 0x115AF), (0x11930, 0x11930), (0x1D165, 0x1D165), (0x1D16E, 0x1D172), (0xE0020, 0xE007F),
)


def _escaped_by_debug(character: str) -> bool:
    category = unicodedata.category(character)
    if category in ("Mn", "Me"):
        return True
    code = ord(character)
    if any(low <= code <= high for low, high in _OTHER_GRAPHEME_EXTEND):
        return True
    if character == " ":
        return False
    return category[0] in ("C", "Z")


_DEBUG_ESCAPES = {"\0": "\\0", "\t": "\\t", "\r": "\\r", "\n": "\\n", "\\": "\\\\", '"': '\\"'}


def rust_debug(text: str) -> str:
    """Quote text the way Rust's ``{:?}`` formats a str: ``\\0 \\t \\r \\n \\\\ \\"`` escaped, characters that
    are not printable or that extend a grapheme as ``\\u{hex}``, the rest as it is. Characters that one
    language's Unicode tables assign and the other's do not are escaped differently."""
    out = ['"']
    for character in text:
        escaped = _DEBUG_ESCAPES.get(character)
        if escaped is not None:
            out.append(escaped)
        elif _escaped_by_debug(character):
            out.append(f"\\u{{{ord(character):x}}}")
        else:
            out.append(character)
    out.append('"')
    return "".join(out)


def walk(value: Any) -> Iterator[Any]:
    """Every value in a tree, depth first."""
    yield value
    if isinstance(value, list):
        for item in value:
            yield from walk(item)
    elif isinstance(value, dict):
        for item in value.values():
            yield from walk(item)
