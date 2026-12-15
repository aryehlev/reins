"""Validation of protocol messages against the JSON Schemas of the specification.

The files under ``reins/schema/`` are byte copies of ``protocol/schema/*.schema.json``; the package's tests
fail when they drift (refresh them with ``python3 tests/sync_schemas.py``). The validator implements the
part of JSON Schema draft 2020-12 those schemas use, the same part the Go binding's validator implements:
``$ref`` within and across the files, ``type``, ``const``, ``enum``, ``properties``, ``required``,
``additionalProperties``, ``patternProperties``, ``propertyNames``, ``dependentRequired``,
``minProperties``/``maxProperties``, ``items``, ``minItems``/``maxItems``, ``uniqueItems``,
``minLength``/``maxLength``, ``pattern``, ``minimum``/``maximum``, ``allOf``, ``anyOf``, ``oneOf``, ``not``
and ``if``/``then``/``else``.
"""

from __future__ import annotations

import json
import re
import threading
from dataclasses import dataclass
from importlib import resources
from typing import Any

from . import _json

__all__ = ["FILES", "Issue", "SchemaError", "Validator", "default", "definition", "raw"]

#: The names of the bundled schema files.
FILES = (
    "adapter.schema.json",
    "common.schema.json",
    "config.schema.json",
    "controller.schema.json",
    "events.schema.json",
    "host.schema.json",
    "model.schema.json",
)


def raw(name: str) -> bytes:
    """The content of a bundled schema file."""
    return resources.files(__package__).joinpath("schema", name).read_bytes()


def definition(file: str, name: str) -> str:
    """The definition ``<file>#/$defs/<name>``."""
    return f"{file}#/$defs/{name}"


@dataclass(frozen=True)
class Issue:
    """One reason a value does not validate: the JSON Pointer of the offending value and why."""

    path: str
    reason: str


class SchemaError(ValueError):
    """A failed validation: the issues, the most specific first."""

    def __init__(self, definition: str, issues: list[Issue]):
        self.definition = definition
        self.issues = issues
        super().__init__(self._describe())

    def _describe(self) -> str:
        if not self.issues:
            return f"does not validate against {self.definition}"
        issue = self.issues[0]
        return f"{issue.path or 'the message'}: {issue.reason}"

    @property
    def path(self) -> str:
        """The JSON Pointer of the first issue."""
        return self.issues[0].path if self.issues else ""


def _ecma_pattern(text: str) -> str:
    # The schemas anchor with "$", which in Python also matches before a final line feed.
    out = []
    escaped = False
    for character in text:
        if escaped:
            out.append(character)
            escaped = False
        elif character == "\\":
            out.append(character)
            escaped = True
        elif character == "$":
            out.append(r"\Z")
        else:
            out.append(character)
    return "".join(out)


class Validator:
    """The parsed schemas."""

    def __init__(self, documents: dict[str, Any]):
        self._documents = documents
        self._patterns: dict[str, re.Pattern[str]] = {}
        self._lock = threading.Lock()

    @classmethod
    def load(cls) -> "Validator":
        """Parse the bundled schemas."""
        return cls({name: json.loads(raw(name)) for name in FILES})

    def check(self, definition: str, value: Any) -> None:
        """Raise :class:`SchemaError` unless the decoded value validates against the definition
        ``<file>#/$defs/<Name>``."""
        issues = self.issues(definition, value)
        if issues:
            raise SchemaError(definition, issues)

    def issues(self, definition: str, value: Any) -> list[Issue]:
        """The issues of a decoded value against a definition, the deepest first."""
        file, _, pointer = definition.partition("#")
        try:
            node = self._resolve(file, pointer)
        except LookupError as error:
            return [Issue("", str(error))]
        found = self._evaluate(file, node, value, "")
        found.sort(key=lambda issue: -issue.path.count("/"))
        return found

    def valid(self, definition: str, value: Any) -> bool:
        return not self.issues(definition, value)

    def _resolve(self, file: str, pointer: str) -> Any:
        if file not in self._documents:
            raise LookupError(f"no schema file {file!r}")
        node = self._documents[file]
        if pointer in ("", "/"):
            return node
        for segment in pointer.lstrip("/").split("/"):
            segment = segment.replace("~1", "/").replace("~0", "~")
            if not isinstance(node, dict) or segment not in node:
                raise LookupError(f"the pointer {file}#{pointer} does not resolve")
            node = node[segment]
        return node

    def _pattern(self, text: str) -> re.Pattern[str]:
        with self._lock:
            compiled = self._patterns.get(text)
            if compiled is None:
                compiled = re.compile(_ecma_pattern(text), re.ASCII)
                self._patterns[text] = compiled
            return compiled

    def _evaluate(self, file: str, node: Any, value: Any, at: str) -> list[Issue]:
        if node is True:
            return []
        if node is False:
            return [Issue(at, "no value is allowed here")]
        if isinstance(node, dict):
            return self._evaluate_object(file, node, value, at)
        return [Issue(at, "the schema is not an object")]

    def _evaluate_object(self, file: str, schema: dict[str, Any], value: Any, at: str) -> list[Issue]:
        issues: list[Issue] = []
        ref = schema.get("$ref")
        if isinstance(ref, str):
            target, _, pointer = ref.partition("#")
            target_file = target.rsplit("/", 1)[-1] if target else file
            try:
                node = self._resolve(target_file, pointer)
            except LookupError as error:
                return [Issue(at, str(error))]
            issues.extend(self._evaluate(target_file, node, value, at))
        if "type" in schema and not _type_matches(schema["type"], value):
            issues.append(Issue(at, f"must be {_describe_type(schema['type'])}, not {_json.kind(value)}"))
            return issues
        if "const" in schema and not _json.equal(schema["const"], value):
            issues.append(Issue(at, f"must be {_json.canonical(schema['const'])}"))
        options = schema.get("enum")
        if isinstance(options, list) and not any(_json.equal(option, value) for option in options):
            issues.append(Issue(at, f"must be one of {_json.canonical(options)}"))
        if isinstance(value, str):
            issues.extend(self._string_keywords(schema, value, at))
        elif isinstance(value, (int, float)) and not isinstance(value, bool):
            issues.extend(_number_keywords(schema, value, at))
        elif isinstance(value, list):
            issues.extend(self._array_keywords(file, schema, value, at))
        elif isinstance(value, dict):
            issues.extend(self._object_keywords(file, schema, value, at))
        for branch in schema.get("allOf", ()) if isinstance(schema.get("allOf"), list) else ():
            issues.extend(self._evaluate(file, branch, value, at))
        any_of = schema.get("anyOf")
        if isinstance(any_of, list):
            closest: list[Issue] | None = None
            for branch in any_of:
                branch_issues = self._evaluate(file, branch, value, at)
                if not branch_issues:
                    break
                closest = _closer(closest, branch_issues)
            else:
                issues.extend(closest or [])
                issues.append(Issue(at, "matches none of the allowed forms"))
        one_of = schema.get("oneOf")
        if isinstance(one_of, list):
            closest = None
            matches = 0
            for branch in one_of:
                branch_issues = self._evaluate(file, branch, value, at)
                if not branch_issues:
                    matches += 1
                else:
                    closest = _closer(closest, branch_issues)
            if matches == 0:
                issues.extend(closest or [])
                issues.append(Issue(at, "matches none of the allowed forms"))
            elif matches > 1:
                issues.append(Issue(at, "matches more than one of the exclusive forms"))
        if "not" in schema and not self._evaluate(file, schema["not"], value, at):
            issues.append(Issue(at, "matches a form that is not allowed"))
        if "if" in schema:
            if not self._evaluate(file, schema["if"], value, at):
                if "then" in schema:
                    issues.extend(self._evaluate(file, schema["then"], value, at))
            elif "else" in schema:
                issues.extend(self._evaluate(file, schema["else"], value, at))
        return issues

    def _string_keywords(self, schema: dict[str, Any], value: str, at: str) -> list[Issue]:
        issues: list[Issue] = []
        minimum = _integer(schema.get("minLength"))
        if minimum is not None and len(value) < minimum:
            issues.append(Issue(at, f"must have at least {minimum} characters"))
        maximum = _integer(schema.get("maxLength"))
        if maximum is not None and len(value) > maximum:
            issues.append(Issue(at, f"must have at most {maximum} characters"))
        pattern = schema.get("pattern")
        if isinstance(pattern, str):
            try:
                compiled = self._pattern(pattern)
            except re.error as error:
                issues.append(Issue(at, f"the schema pattern {pattern!r} does not compile: {error}"))
            else:
                if not compiled.search(value):
                    issues.append(Issue(at, f"must match {pattern}"))
        return issues

    def _array_keywords(self, file: str, schema: dict[str, Any], value: list[Any], at: str) -> list[Issue]:
        issues: list[Issue] = []
        minimum = _integer(schema.get("minItems"))
        if minimum is not None and len(value) < minimum:
            issues.append(Issue(at, f"must have at least {minimum} items"))
        maximum = _integer(schema.get("maxItems"))
        if maximum is not None and len(value) > maximum:
            issues.append(Issue(at, f"must have at most {maximum} items"))
        if schema.get("uniqueItems") is True:
            for i in range(len(value)):
                for j in range(i + 1, len(value)):
                    if _json.equal(value[i], value[j]):
                        issues.append(Issue(f"{at}/{j}", f"repeats item {i}"))
        if "items" in schema:
            for index, item in enumerate(value):
                issues.extend(self._evaluate(file, schema["items"], item, f"{at}/{index}"))
        return issues

    def _object_keywords(self, file: str, schema: dict[str, Any], value: dict[str, Any], at: str) -> list[Issue]:
        issues: list[Issue] = []
        required = schema.get("required")
        if isinstance(required, list):
            for name in required:
                if isinstance(name, str) and name not in value:
                    issues.append(Issue(_json.pointer_append(at, name), "is required"))
        minimum = _integer(schema.get("minProperties"))
        if minimum is not None and len(value) < minimum:
            issues.append(Issue(at, f"must have at least {minimum} members"))
        maximum = _integer(schema.get("maxProperties"))
        if maximum is not None and len(value) > maximum:
            issues.append(Issue(at, f"must have at most {maximum} members"))
        dependent = schema.get("dependentRequired")
        if isinstance(dependent, dict):
            for name, needs in dependent.items():
                if name not in value or not isinstance(needs, list):
                    continue
                for other in needs:
                    if isinstance(other, str) and other not in value:
                        issues.append(Issue(_json.pointer_append(at, other), f"is required with {name}"))
        properties = schema.get("properties") if isinstance(schema.get("properties"), dict) else {}
        pattern_properties = (
            schema.get("patternProperties") if isinstance(schema.get("patternProperties"), dict) else {}
        )
        has_additional = "additionalProperties" in schema
        additional = schema.get("additionalProperties")
        names = schema.get("propertyNames")
        for key in sorted(value):
            member = value[key]
            where = _json.pointer_append(at, key)
            if names is not None:
                name_issues = self._evaluate(file, names, key, where)
                if name_issues:
                    issues.append(Issue(where, f"is not an allowed member name: {name_issues[0].reason}"))
            matched = False
            if key in properties:
                matched = True
                issues.extend(self._evaluate(file, properties[key], member, where))
            for text, node in pattern_properties.items():
                try:
                    compiled = self._pattern(text)
                except re.error as error:
                    issues.append(Issue(where, f"the schema pattern {text!r} does not compile: {error}"))
                    continue
                if compiled.search(key):
                    matched = True
                    issues.extend(self._evaluate(file, node, member, where))
            if not matched and has_additional:
                if additional is False:
                    issues.append(Issue(where, "is not a member of this object"))
                elif not isinstance(additional, bool):
                    issues.extend(self._evaluate(file, additional, member, where))
        return issues


def _closer(current: list[Issue] | None, candidate: list[Issue]) -> list[Issue]:
    """The issues that reach deeper into the value: they usually belong to the branch that was meant."""

    def depth(issues: list[Issue]) -> int:
        return max((issue.path.count("/") for issue in issues), default=-1)

    if current is None or depth(candidate) > depth(current):
        return candidate
    return current


def _is_type(name: str, value: Any) -> bool:
    if name == "null":
        return value is None
    if name == "boolean":
        return isinstance(value, bool)
    if name == "string":
        return isinstance(value, str)
    if name == "number":
        return isinstance(value, (int, float)) and not isinstance(value, bool)
    if name == "integer":
        if isinstance(value, bool):
            return False
        return isinstance(value, int) or (isinstance(value, float) and value.is_integer())
    if name == "array":
        return isinstance(value, list)
    if name == "object":
        return isinstance(value, dict)
    return False


def _type_matches(expected: Any, value: Any) -> bool:
    if isinstance(expected, str):
        return _is_type(expected, value)
    if isinstance(expected, list):
        return any(isinstance(option, str) and _is_type(option, value) for option in expected)
    return False


def _describe_type(expected: Any) -> str:
    if isinstance(expected, str):
        return "a JSON " + expected
    if isinstance(expected, list):
        return "a JSON " + " or ".join(str(option) for option in expected)
    return "of the declared type"


def _integer(node: Any) -> int | None:
    if isinstance(node, int) and not isinstance(node, bool):
        return node
    return None


def _number_keywords(schema: dict[str, Any], value: int | float, at: str) -> list[Issue]:
    issues: list[Issue] = []
    minimum = schema.get("minimum")
    if isinstance(minimum, (int, float)) and not isinstance(minimum, bool) and value < minimum:
        issues.append(Issue(at, f"must be at least {_bound(minimum)}"))
    maximum = schema.get("maximum")
    if isinstance(maximum, (int, float)) and not isinstance(maximum, bool) and value > maximum:
        issues.append(Issue(at, f"must be at most {_bound(maximum)}"))
    return issues


def _bound(number: int | float) -> str:
    if isinstance(number, float) and number.is_integer():
        return str(int(number))
    return str(number)


_default: Validator | None = None
_default_lock = threading.Lock()


def default() -> Validator:
    """The validator of the bundled schemas, parsed once."""
    global _default
    with _default_lock:
        if _default is None:
            _default = Validator.load()
        return _default
