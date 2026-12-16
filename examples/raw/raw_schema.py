"""A small JSON Schema validator for the Reins protocol schemas, standard library only.

It implements the part of draft 2020-12 that protocol/schema/*.schema.json uses (`test_raw.py` checks that it
accepts every valid and rejects every invalid fixture of protocol/fixtures/MANIFEST.json), resolves `$ref`s
between the schema files from disk and never fetches anything. A keyword it does not implement is an error,
not silently ignored.

It also reads protocol lines strictly (section 2.1): UTF-8 without a byte order mark, one JSON object, no
duplicate member names, no NaN or Infinity, integers within +-(2^53 - 1).
"""

from __future__ import annotations

import json
import math
import re
import urllib.parse
from pathlib import Path

ANNOTATIONS = {"$schema", "$id", "$defs", "$comment", "title", "description", "examples", "default", "format",
               "deprecated", "readOnly", "writeOnly"}
APPLICATORS = {"$ref", "type", "const", "enum", "properties", "patternProperties", "additionalProperties",
               "required", "dependentRequired", "propertyNames", "minProperties", "maxProperties", "items",
               "minItems", "maxItems", "uniqueItems", "minLength", "maxLength", "pattern", "minimum", "maximum",
               "exclusiveMinimum", "exclusiveMaximum", "anyOf", "oneOf", "allOf", "not", "if", "then", "else"}
MAX_INT = 2**53 - 1


class Malformed(ValueError):
    """The bytes are not a protocol message at all (section 2.7, step 1)."""


def _no_duplicates(pairs):
    seen = {}
    for key, value in pairs:
        if key in seen:
            raise Malformed(f"duplicate member {key!r}")
        seen[key] = value
    return seen


def _no_constant(token):
    raise Malformed(f"{token} is not JSON")


def strict_loads(data: bytes):
    """Parses one message as section 2.1 requires. Raises Malformed."""
    if data.startswith(b"\xef\xbb\xbf"):
        raise Malformed("byte order mark")
    try:
        text = data.decode("utf-8")
    except UnicodeDecodeError as error:
        raise Malformed(f"not UTF-8: {error}") from None
    try:
        value = json.loads(text, object_pairs_hook=_no_duplicates, parse_constant=_no_constant)
    except json.JSONDecodeError as error:
        raise Malformed(f"not JSON: {error}") from None
    _check_numbers(value)
    return value


def strict_line(line: bytes) -> dict:
    """One line as written to a pipe: LF-terminated, no CR or LF inside, a JSON object."""
    if not line.endswith(b"\n"):
        raise Malformed("the line does not end with a line feed")
    body = line[:-1]
    if b"\n" in body or b"\r" in body:
        raise Malformed("a raw CR or LF inside the line")
    value = strict_loads(body)
    if not isinstance(value, dict):
        raise Malformed("not a JSON object")
    return value


def _check_numbers(value, path=""):
    if isinstance(value, bool):
        return
    if isinstance(value, int):
        if abs(value) > MAX_INT:
            raise Malformed(f"integer out of range at {path or '/'}")
    elif isinstance(value, float):
        if not math.isfinite(value):
            raise Malformed(f"number out of range at {path or '/'}")
    elif isinstance(value, dict):
        for key, member in value.items():
            _check_numbers(member, f"{path}/{key}")
    elif isinstance(value, list):
        for index, item in enumerate(value):
            _check_numbers(item, f"{path}/{index}")


def json_equal(a, b) -> bool:
    """Equality of JSON values: true is not 1, 1 equals 1.0."""
    if isinstance(a, bool) or isinstance(b, bool):
        return isinstance(a, bool) and isinstance(b, bool) and a == b
    if isinstance(a, (int, float)) and isinstance(b, (int, float)):
        return a == b
    if isinstance(a, dict) and isinstance(b, dict):
        return a.keys() == b.keys() and all(json_equal(a[k], b[k]) for k in a)
    if isinstance(a, list) and isinstance(b, list):
        return len(a) == len(b) and all(json_equal(x, y) for x, y in zip(a, b))
    return type(a) is type(b) and a == b


def _is_type(value, name: str) -> bool:
    if name == "null":
        return value is None
    if name == "boolean":
        return isinstance(value, bool)
    if name == "object":
        return isinstance(value, dict)
    if name == "array":
        return isinstance(value, list)
    if name == "string":
        return isinstance(value, str)
    if name == "number":
        return isinstance(value, (int, float)) and not isinstance(value, bool)
    if name == "integer":
        if isinstance(value, bool):
            return False
        return isinstance(value, int) or (isinstance(value, float) and value.is_integer())
    raise ValueError(f"unknown type {name!r}")


def _pattern(source: str):
    # ECMA-262 and Python agree on every pattern of the protocol schemas except `$`, which in Python also
    # matches before a final line feed. `\Z` is the ECMA meaning.
    translated = re.sub(r"(?<!\\)\$$", r"\\Z", source)
    return re.compile(translated)


class Schemas:
    """The schema files of one directory, addressed by their `$id`."""

    def __init__(self, directory: Path):
        self.documents: dict[str, dict] = {}
        self.by_file: dict[str, str] = {}
        for path in sorted(Path(directory).glob("*.schema.json")):
            document = json.loads(path.read_text(encoding="utf-8"))
            self.documents[document["$id"]] = document
            self.by_file[path.name] = document["$id"]
        self._patterns: dict[str, re.Pattern] = {}

    def errors(self, instance, file_name: str, definition: str | None = None) -> list[str]:
        """Every reason why `instance` does not satisfy `file_name#/$defs/definition` (empty when it does)."""
        base = self.by_file[file_name]
        schema = self.documents[base]
        if definition is not None:
            schema = schema["$defs"][definition]
        out: list[str] = []
        self._check(schema, instance, base, "", out)
        return out

    def check(self, instance, file_name: str, definition: str | None = None) -> None:
        problems = self.errors(instance, file_name, definition)
        if problems:
            where = f"{file_name}#{definition or ''}"
            raise AssertionError(f"{json.dumps(instance)[:600]} does not satisfy {where}: " + "; ".join(problems[:6]))

    def errors_against(self, instance, schema) -> list[str]:
        """Validates against a self-contained schema (a tool's input or output schema)."""
        out: list[str] = []
        self._check(schema, instance, "urn:reins-raw:inline", "", out)
        return out

    def _resolve(self, base: str, ref: str):
        url = urllib.parse.urljoin(base, ref)
        document_url, _, fragment = url.partition("#")
        if document_url == "urn:reins-raw:inline" or document_url not in self.documents:
            raise ValueError(f"unresolvable $ref {ref!r} from {base}")
        node = self.documents[document_url]
        for token in [t for t in fragment.split("/") if t][0:]:
            token = urllib.parse.unquote(token).replace("~1", "/").replace("~0", "~")
            node = node[token]
        return node, document_url

    def _regex(self, source: str):
        if source not in self._patterns:
            self._patterns[source] = _pattern(source)
        return self._patterns[source]

    def _valid(self, schema, instance, base) -> bool:
        out: list[str] = []
        self._check(schema, instance, base, "", out)
        return not out

    def _check(self, schema, instance, base: str, path: str, out: list[str]) -> None:
        if schema is True:
            return
        if schema is False:
            out.append(f"{path or '/'}: nothing is allowed here")
            return
        unknown = set(schema) - ANNOTATIONS - APPLICATORS
        if unknown:
            raise ValueError(f"keywords this validator does not implement: {sorted(unknown)}")
        if "$id" in schema:
            base = urllib.parse.urljoin(base, schema["$id"])
        here = path or "/"

        if "$ref" in schema:
            target, target_base = self._resolve(base, schema["$ref"])
            self._check(target, instance, target_base, path, out)
        if "type" in schema:
            names = schema["type"] if isinstance(schema["type"], list) else [schema["type"]]
            if not any(_is_type(instance, name) for name in names):
                out.append(f"{here}: expected {'/'.join(names)}")
                return
        if "const" in schema and not json_equal(instance, schema["const"]):
            out.append(f"{here}: expected {json.dumps(schema['const'])}")
        if "enum" in schema and not any(json_equal(instance, option) for option in schema["enum"]):
            out.append(f"{here}: not one of {json.dumps(schema['enum'])[:120]}")

        if isinstance(instance, dict):
            properties = schema.get("properties", {})
            patterns = schema.get("patternProperties", {})
            for key, value in instance.items():
                matched = False
                if key in properties:
                    matched = True
                    self._check(properties[key], value, base, f"{path}/{key}", out)
                for source, subschema in patterns.items():
                    if self._regex(source).search(key):
                        matched = True
                        self._check(subschema, value, base, f"{path}/{key}", out)
                if not matched and "additionalProperties" in schema:
                    additional = schema["additionalProperties"]
                    if additional is False:
                        out.append(f"{here}: member {key!r} is not allowed")
                    else:
                        self._check(additional, value, base, f"{path}/{key}", out)
                if "propertyNames" in schema:
                    self._check(schema["propertyNames"], key, base, f"{path}/{key}", out)
            for name in schema.get("required", []):
                if name not in instance:
                    out.append(f"{here}: member {name!r} is required")
            for name, needed in schema.get("dependentRequired", {}).items():
                if name in instance:
                    for other in needed:
                        if other not in instance:
                            out.append(f"{here}: {name!r} requires {other!r}")
            if "minProperties" in schema and len(instance) < schema["minProperties"]:
                out.append(f"{here}: fewer than {schema['minProperties']} members")
            if "maxProperties" in schema and len(instance) > schema["maxProperties"]:
                out.append(f"{here}: more than {schema['maxProperties']} members")

        if isinstance(instance, list):
            if "items" in schema:
                for index, item in enumerate(instance):
                    self._check(schema["items"], item, base, f"{path}/{index}", out)
            if "minItems" in schema and len(instance) < schema["minItems"]:
                out.append(f"{here}: fewer than {schema['minItems']} items")
            if "maxItems" in schema and len(instance) > schema["maxItems"]:
                out.append(f"{here}: more than {schema['maxItems']} items")
            if schema.get("uniqueItems"):
                for i, first in enumerate(instance):
                    if any(json_equal(first, second) for second in instance[i + 1:]):
                        out.append(f"{here}: items are not unique")
                        break

        if isinstance(instance, str):
            if "minLength" in schema and len(instance) < schema["minLength"]:
                out.append(f"{here}: shorter than {schema['minLength']}")
            if "maxLength" in schema and len(instance) > schema["maxLength"]:
                out.append(f"{here}: longer than {schema['maxLength']}")
            if "pattern" in schema and not self._regex(schema["pattern"]).search(instance):
                out.append(f"{here}: does not match {schema['pattern']}")

        if _is_type(instance, "number"):
            if "minimum" in schema and instance < schema["minimum"]:
                out.append(f"{here}: less than {schema['minimum']}")
            if "maximum" in schema and instance > schema["maximum"]:
                out.append(f"{here}: greater than {schema['maximum']}")
            if "exclusiveMinimum" in schema and instance <= schema["exclusiveMinimum"]:
                out.append(f"{here}: not greater than {schema['exclusiveMinimum']}")
            if "exclusiveMaximum" in schema and instance >= schema["exclusiveMaximum"]:
                out.append(f"{here}: not less than {schema['exclusiveMaximum']}")

        if "allOf" in schema:
            for subschema in schema["allOf"]:
                self._check(subschema, instance, base, path, out)
        if "anyOf" in schema and not any(self._valid(s, instance, base) for s in schema["anyOf"]):
            out.append(f"{here}: matches none of anyOf")
        if "oneOf" in schema:
            matches = sum(1 for s in schema["oneOf"] if self._valid(s, instance, base))
            if matches != 1:
                out.append(f"{here}: matches {matches} of oneOf, not exactly one")
        if "not" in schema and self._valid(schema["not"], instance, base):
            out.append(f"{here}: matches a schema it must not match")
        if "if" in schema:
            if self._valid(schema["if"], instance, base):
                if "then" in schema:
                    self._check(schema["then"], instance, base, path, out)
            elif "else" in schema:
                self._check(schema["else"], instance, base, path, out)
