#!/usr/bin/env python3
"""Validate the Reins protocol schemas and fixtures.

Run from anywhere:

    python3 protocol/tools/validate.py

The script needs Python 3.9+ and the `jsonschema` package, version 4.18 or later (which
brings `referencing`). It never touches the network: cross-file `$ref`s are resolved from
a registry built from the files in protocol/schema.

What it checks, in order:

 1. Every schema file is strict JSON, declares draft 2020-12, has the `$id` its file name
    implies, is valid against the 2020-12 metaschema, and every `$ref` in it resolves.
 2. Schema hygiene: every object that lists `properties` states `additionalProperties`
    explicitly, and every definition is either referenced or has fixtures.
 3. MANIFEST.json and the files under fixtures/ list exactly the same paths, and every
    path follows the layout fixtures/<valid|invalid>/<schema>/<definition>/<name>.json.
 4. Every valid fixture validates against its definition. Every invalid fixture is
    rejected, for exactly one reason, and has a one-line `<name>.reason.txt` next to it.
 5. Every message definition (a member of a schema's root union) has at least two valid
    and two invalid fixtures.
 6. Fixtures pinned with `sha256` in the manifest have exactly those bytes.
 7. Every file under fixtures/malformed is rejected by a strict JSON parser.
 8. Every exchange under fixtures/exchanges is a well-formed decide conversation.
 9. Every fixture quoted in protocol/README.md is an exact copy of the fixture file, and
    every member table marked there lists exactly the members of its schema definition,
    in order, with the right "required" flags.
10. Wherever a valid fixture or an example in protocol/README.md has an object `args` next to
    an `args_hash`, the digest is the sha256 of the RFC 8785 canonical form of `args`
    (except the seven fixtures of revision 1.0 listed in ILLUSTRATIVE_DIGESTS).

Exit status is 0 when everything holds and 1 otherwise. `--write-manifest` regenerates
MANIFEST.json from the files on disk (keeping existing `sha256` pins) before checking.
`--pin PATH` adds a pin for one fixture.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import re
import sys
from pathlib import Path

try:
    from jsonschema import Draft202012Validator
    from jsonschema.exceptions import SchemaError
    from referencing import Registry, Resource
    from referencing.exceptions import NoSuchResource, Unresolvable, Unretrievable
except ImportError as exc:  # pragma: no cover - environment problem, reported plainly
    sys.stderr.write(f"validate.py needs the 'jsonschema' package (>= 4.18): {exc}\n")
    sys.exit(2)

PROTOCOL = Path(__file__).resolve().parent.parent
SCHEMA_DIR = PROTOCOL / "schema"
FIXTURE_DIR = PROTOCOL / "fixtures"
MANIFEST = FIXTURE_DIR / "MANIFEST.json"
SPEC = PROTOCOL / "README.md"

DIALECT = "https://json-schema.org/draft/2020-12/schema"
ID_BASE = "https://github.com/aryehlev/reins/protocol/v1/schema/"
PROTOCOL_VERSION = 1
REFERENCE_CONTROLLERS = ("one-pass", "repair")
MIN_FIXTURES = 2
FIXTURE_NAME = re.compile(r"^[a-z0-9][a-z0-9-]*$")
SPEC_FIXTURE = re.compile(r"<!-- fixture: (?P<path>[^ ]+) -->\n```(?:json|jsonl)\n(?P<body>.*?)\n```", re.S)
SPEC_EXAMPLE = re.compile(r"```json\n(?P<body>.*?)\n```", re.S)
SPEC_MEMBERS = re.compile(r"<!-- members: schema/(?P<file>[a-z]+\.schema\.json)#/\$defs/(?P<definition>\w+) -->\n(?P<table>(?:\|[^\n]*\n)+)")


# Valid fixtures of revision 1.0 whose args_hash is illustrative, not the digest of their args. A valid
# fixture never changes (VERSIONING.md, section 4); each has a sibling <name>-hashed.json with the real digest.
ILLUSTRATIVE_DIGESTS = frozenset({
    "fixtures/valid/events/ApprovalRequested/fully-bound.json",
    "fixtures/valid/adapter/PolicyQuery/patch.json",
    "fixtures/valid/adapter/PolicyQuery/command.json",
    "fixtures/valid/adapter/InvokeRequest/policy-query.json",
    "fixtures/valid/host/EventsReply/page.json",
    "fixtures/valid/host/ResultReply/awaiting-approval.json",
    "fixtures/valid/host/EventNotification/durable-event.json",
})


class Problems:
    """Collects every discrepancy so that one run reports all of them."""

    def __init__(self) -> None:
        self.items: list[str] = []

    def add(self, where: str, what: str) -> None:
        self.items.append(f"{where}: {what}")

    def __bool__(self) -> bool:
        return bool(self.items)


class StrictJsonError(ValueError):
    pass


def _reject_constant(token: str):
    raise StrictJsonError(f"{token} is not JSON")


def _reject_duplicates(pairs):
    seen = {}
    for key, value in pairs:
        if key in seen:
            raise StrictJsonError(f"duplicate member {key!r}")
        seen[key] = value
    return seen


def strict_loads(data: bytes):
    """Parse one JSON text the way a receiver must: UTF-8, no BOM, no NaN, no duplicate members."""
    try:
        text = data.decode("utf-8")
    except UnicodeDecodeError as exc:
        raise StrictJsonError(f"not UTF-8: {exc}") from exc
    if text.startswith("\ufeff"):
        raise StrictJsonError("starts with a byte order mark")
    try:
        return json.loads(text, parse_constant=_reject_constant, object_pairs_hook=_reject_duplicates)
    except json.JSONDecodeError as exc:
        raise StrictJsonError(f"not JSON: {exc}") from exc


def rel(path: Path) -> str:
    return path.relative_to(PROTOCOL).as_posix()


# --------------------------------------------------------------------------- schemas


def walk(node, pointer=""):
    """Yield (json pointer, subschema) for every object in a schema document."""
    if isinstance(node, dict):
        yield pointer, node
        for key, value in node.items():
            yield from walk(value, f"{pointer}/{key}")
    elif isinstance(node, list):
        for index, value in enumerate(node):
            yield from walk(value, f"{pointer}/{index}")


def load_schemas(problems: Problems) -> dict[str, dict]:
    schemas: dict[str, dict] = {}
    for path in sorted(SCHEMA_DIR.glob("*.schema.json")):
        where = rel(path)
        try:
            schema = strict_loads(path.read_bytes())
        except StrictJsonError as exc:
            problems.add(where, str(exc))
            continue
        if not isinstance(schema, dict):
            problems.add(where, "schema is not an object")
            continue
        if schema.get("$schema") != DIALECT:
            problems.add(where, f"$schema must be {DIALECT}")
        if schema.get("$id") != ID_BASE + path.name:
            problems.add(where, f"$id must be {ID_BASE + path.name}")
        try:
            Draft202012Validator.check_schema(schema)
        except SchemaError as exc:
            problems.add(where, f"not a valid 2020-12 schema: {exc.message} at /{'/'.join(map(str, exc.absolute_path))}")
        if not isinstance(schema.get("$defs"), dict) or not schema["$defs"]:
            problems.add(where, "has no $defs")
            continue
        for pointer, sub in walk(schema):
            in_properties = pointer.endswith("/properties") or pointer.endswith("/patternProperties") or pointer.endswith("/$defs")
            if not in_properties and isinstance(sub.get("properties"), dict) and "additionalProperties" not in sub:
                # `if` conditions legitimately constrain single members without closing the object.
                if not re.search(r"/(if|then|else|not)(/|$)", pointer):
                    problems.add(where, f"{pointer or '/'} lists properties but does not state additionalProperties")
        schemas[path.name] = schema
    if not schemas:
        problems.add(rel(SCHEMA_DIR), "no schema files found")
    return schemas


def build_registry(schemas: dict[str, dict]) -> Registry:
    resources = [(schema["$id"], Resource.from_contents(schema)) for schema in schemas.values() if "$id" in schema]
    return Registry().with_resources(resources)


def check_refs(schemas: dict[str, dict], registry: Registry, problems: Problems) -> set[tuple[str, str]]:
    """Resolve every $ref. Return the set of (file name, definition) that some $ref points at."""
    referenced: set[tuple[str, str]] = set()
    for name, schema in schemas.items():
        resolver = registry.resolver(base_uri=schema["$id"])
        for pointer, sub in walk(schema):
            target = sub.get("$ref")
            if not isinstance(target, str) or pointer.endswith("/properties"):
                continue
            try:
                resolver.lookup(target)
            except (Unresolvable, NoSuchResource, Unretrievable) as exc:
                problems.add(f"schema/{name}", f"{pointer}/$ref does not resolve: {target} ({exc.__class__.__name__})")
                continue
            file_part, _, fragment = target.partition("#")
            match = re.fullmatch(r"/\$defs/([^/]+)", fragment)
            if match:
                referenced.add((file_part or name, match.group(1)))
            else:
                problems.add(f"schema/{name}", f"{pointer}/$ref must point at a definition: {target}")
    return referenced


def union_members(schema: dict):
    """The $ref targets of a schema that is nothing but a union or an alias, else None."""
    keys = set(schema) - {"description", "title", "$comment", "$schema", "$id", "$defs"}
    if keys == {"$ref"}:
        return [schema["$ref"]]
    if len(keys) == 1 and keys <= {"anyOf", "oneOf"}:
        members = schema[next(iter(keys))]
        if all(isinstance(member, dict) and set(member) - {"description"} == {"$ref"} for member in members):
            return [member["$ref"] for member in members]
    return None


def message_definitions(schemas: dict[str, dict]) -> set[tuple[str, str]]:
    """Leaves of each schema's root union: the top-level messages and documents of the protocol."""
    found: set[tuple[str, str]] = set()

    def expand(file_name: str, target: str, depth: int = 0) -> None:
        file_part, _, fragment = target.partition("#")
        file_name = file_part or file_name
        definition = fragment.rsplit("/", 1)[-1]
        schema = schemas.get(file_name, {}).get("$defs", {}).get(definition)
        if schema is None or depth > 8:
            return
        members = union_members(schema)
        if members is None:
            found.add((file_name, definition))
        else:
            for member in members:
                expand(file_name, member, depth + 1)

    for file_name, schema in schemas.items():
        for target in union_members(schema) or []:
            expand(file_name, target)
    return found


# --------------------------------------------------------------------------- manifest


def disk_fixtures() -> dict[str, dict]:
    """Derive manifest entries from the directory layout."""
    entries: dict[str, dict] = {}
    for expected in ("valid", "invalid"):
        for path in sorted((FIXTURE_DIR / expected).rglob("*.json")):
            parts = path.relative_to(FIXTURE_DIR / expected).parts
            entry = {"expected": expected}
            if len(parts) == 3:
                entry = {"schema": f"schema/{parts[0]}.schema.json", "definition": parts[1], "expected": expected}
            if expected == "invalid":
                reason = path.with_name(path.stem + ".reason.txt")
                entry["reason"] = reason.read_text(encoding="utf-8").strip() if reason.exists() else ""
            entries[rel(path)] = entry
    return entries


def disk_malformed() -> dict[str, dict]:
    entries = {}
    for path in sorted((FIXTURE_DIR / "malformed").glob("*.raw")):
        reason = path.with_name(path.stem + ".reason.txt")
        entries[rel(path)] = {"reason": reason.read_text(encoding="utf-8").strip() if reason.exists() else ""}
    return entries


def reference_controller(stem: str) -> str:
    """Name of the reference controller (README.md, section 6.7) that an exchange file records."""
    for name in REFERENCE_CONTROLLERS:
        if stem == name or stem.startswith(name + "-"):
            return name
    return ""


def disk_exchanges(previous: dict) -> dict[str, dict]:
    entries = {}
    for path in sorted((FIXTURE_DIR / "exchanges").glob("*.jsonl")):
        key = rel(path)
        entry = dict(previous.get(key, {}))
        entry.setdefault("schema", "schema/controller.schema.json")
        entry.setdefault("request", "DecideRequest")
        entry.setdefault("reply", "DecideReply")
        entry["controller"] = reference_controller(path.stem)
        entry["pairs"] = sum(1 for line in path.read_bytes().split(b"\n") if line) // 2
        entries[key] = entry
    return entries


def write_manifest(schemas: dict[str, dict], pins: list[str]) -> None:
    previous = json.loads(MANIFEST.read_text(encoding="utf-8")) if MANIFEST.exists() else {}
    fixtures = disk_fixtures()
    for key, entry in previous.get("fixtures", {}).items():
        if "sha256" in entry and key in fixtures:
            fixtures[key]["sha256"] = entry["sha256"]
    for key in pins:
        key = rel((Path.cwd() / key).resolve()) if not (PROTOCOL / key).exists() else key
        fixtures[key]["sha256"] = hashlib.sha256((PROTOCOL / key).read_bytes()).hexdigest()
    messages = message_definitions(schemas)
    counts: dict[tuple[str, str], dict[str, int]] = {}
    for entry in fixtures.values():
        if "schema" in entry:
            key = (entry["schema"].split("/", 1)[1], entry["definition"])
            counts.setdefault(key, {"valid": 0, "invalid": 0})[entry["expected"]] += 1
    definitions = []
    for file_name in sorted(schemas):
        for definition in schemas[file_name]["$defs"]:
            key = (file_name, definition)
            if key in messages or key in counts:
                tally = counts.get(key, {"valid": 0, "invalid": 0})
                definitions.append({
                    "schema": f"schema/{file_name}",
                    "definition": definition,
                    "kind": "message" if key in messages else "type",
                    "valid": tally["valid"],
                    "invalid": tally["invalid"],
                })
    manifest = {
        "manifest": 1,
        "protocol": PROTOCOL_VERSION,
        "schema_base": ID_BASE,
        "schemas": {name.split(".", 1)[0]: f"schema/{name}" for name in sorted(schemas)},
        "definitions": definitions,
        "fixtures": fixtures,
        "malformed": disk_malformed(),
        "exchanges": disk_exchanges(previous.get("exchanges", {})),
    }
    MANIFEST.write_text(json.dumps(manifest, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")


# --------------------------------------------------------------------------- fixtures


def validator_for(registry: Registry, schema_path: str, definition: str) -> Draft202012Validator:
    name = schema_path.split("/", 1)[1]
    return Draft202012Validator({"$ref": f"{ID_BASE}{name}#/$defs/{definition}"}, registry=registry)


def describe(error) -> str:
    at = "/" + "/".join(str(part) for part in error.absolute_path)
    message = error.message if len(error.message) < 200 else error.message[:197] + "..."
    return f"{message} (at {at})"


def check_fixtures(manifest: dict, schemas: dict[str, dict], registry: Registry, problems: Problems):
    counts: dict[tuple[str, str], dict[str, int]] = {}
    listed = manifest.get("fixtures", {})
    on_disk = disk_fixtures()
    for key in sorted(set(on_disk) - set(listed)):
        problems.add(key, "fixture on disk is not in MANIFEST.json")
    for key in sorted(set(listed) - set(on_disk)):
        problems.add(key, "MANIFEST.json lists a fixture that is not on disk")

    reasons_used = set()
    for key in sorted(set(listed) & set(on_disk)):
        entry = listed[key]
        path = PROTOCOL / key
        parts = Path(key).parts  # fixtures / expected / schema / definition / name.json
        schema_path, definition, expected = entry.get("schema"), entry.get("definition"), entry.get("expected")
        if len(parts) != 5 or not FIXTURE_NAME.match(path.stem):
            problems.add(key, "path must be fixtures/<valid|invalid>/<schema>/<definition>/<kebab-case-name>.json")
            continue
        if (parts[1], f"schema/{parts[2]}.schema.json", parts[3]) != (expected, schema_path, definition):
            problems.add(key, "manifest entry does not match the directory the fixture is in")
            continue
        file_name = schema_path.split("/", 1)[1]
        if definition not in schemas.get(file_name, {}).get("$defs", {}):
            problems.add(key, f"{schema_path} has no definition {definition}")
            continue
        counts.setdefault((file_name, definition), {"valid": 0, "invalid": 0})[expected] += 1

        raw = path.read_bytes()
        if "sha256" in entry and hashlib.sha256(raw).hexdigest() != entry["sha256"]:
            problems.add(key, "content differs from the sha256 pinned in MANIFEST.json")
        try:
            document = strict_loads(raw)
        except StrictJsonError as exc:
            problems.add(key, f"fixture is not one strict JSON document ({exc}); unparseable input belongs in fixtures/malformed")
            continue
        errors = sorted(validator_for(registry, schema_path, definition).iter_errors(document), key=lambda e: list(map(str, e.absolute_path)))
        reason_file = path.with_name(path.stem + ".reason.txt")
        if expected == "valid":
            for error in errors:
                problems.add(key, f"expected valid, but: {describe(error)}")
            if reason_file.exists():
                problems.add(key, "a valid fixture must not have a .reason.txt")
        else:
            if not errors:
                problems.add(key, f"expected invalid, but it validates against {definition}")
            elif len(errors) > 1:
                problems.add(key, f"must fail for exactly one reason, but fails for {len(errors)}: " + "; ".join(describe(e) for e in errors))
            if not reason_file.exists():
                problems.add(key, "missing sibling .reason.txt")
            else:
                reasons_used.add(reason_file)
                lines = reason_file.read_text(encoding="utf-8").split("\n")
                if len(lines) != 2 or not lines[0].strip() or lines[1] != "":
                    problems.add(rel(reason_file), "must be exactly one non-empty line ending in a newline")
                elif entry.get("reason") != lines[0].strip():
                    problems.add(key, "reason in MANIFEST.json differs from the .reason.txt")

    for expected in ("valid", "invalid"):
        for path in sorted((FIXTURE_DIR / expected).rglob("*")):
            if path.is_file() and path.suffix != ".json" and path not in reasons_used:
                problems.add(rel(path), "stray file: not a fixture and not the reason of an invalid fixture")
    return counts


def check_coverage(manifest: dict, schemas: dict[str, dict], referenced, counts, problems: Problems):
    messages = message_definitions(schemas)
    declared = {(d["schema"].split("/", 1)[1], d["definition"]): d for d in manifest.get("definitions", [])}
    rows = []
    for file_name in sorted(schemas):
        for definition in schemas[file_name]["$defs"]:
            key = (file_name, definition)
            tally = counts.get(key, {"valid": 0, "invalid": 0})
            is_message = key in messages
            if not is_message and key not in counts:
                if key not in referenced:
                    problems.add(f"schema/{file_name}", f"definition {definition} is neither referenced nor covered by fixtures")
                continue
            kind = "message" if is_message else "type"
            rows.append((file_name, definition, kind, tally["valid"], tally["invalid"]))
            where = f"schema/{file_name}#/$defs/{definition}"
            for expected in ("valid", "invalid"):
                if tally[expected] < MIN_FIXTURES:
                    problems.add(where, f"needs at least {MIN_FIXTURES} {expected} fixtures, has {tally[expected]}")
            entry = declared.pop(key, None)
            if entry is None:
                problems.add(where, "missing from the definitions list of MANIFEST.json")
            elif (entry.get("kind"), entry.get("valid"), entry.get("invalid")) != (kind, tally["valid"], tally["invalid"]):
                problems.add(where, "definitions list of MANIFEST.json is out of date (run with --write-manifest)")
    for file_name, definition in declared:
        problems.add("fixtures/MANIFEST.json", f"definitions list names {file_name}#/$defs/{definition}, which needs no entry")
    return rows


def check_malformed(manifest: dict, problems: Problems) -> int:
    listed = manifest.get("malformed", {})
    on_disk = disk_malformed()
    for key in sorted(set(on_disk) ^ set(listed)):
        problems.add(key, "malformed fixtures on disk and in MANIFEST.json differ")
    for key in sorted(set(on_disk) & set(listed)):
        raw = (PROTOCOL / key).read_bytes()
        if not on_disk[key]["reason"] or on_disk[key]["reason"] != listed[key].get("reason"):
            problems.add(key, "needs a one-line .reason.txt that matches MANIFEST.json")
        body = raw[:-1] if raw.endswith(b"\n") else raw
        try:
            if b"\n" in body:
                raise StrictJsonError("contains a line feed inside the message")
            document = strict_loads(body)
        except StrictJsonError:
            continue
        if isinstance(document, dict):
            problems.add(key, "a strict parser accepts this line as a JSON object; it is not malformed")
    for path in sorted((FIXTURE_DIR / "malformed").glob("*")):
        if path.is_file() and path.suffix not in (".raw", ".txt"):
            problems.add(rel(path), "stray file in fixtures/malformed")
    return len(on_disk)


def check_exchanges(manifest: dict, registry: Registry, problems: Problems) -> int:
    listed = manifest.get("exchanges", {})
    on_disk = disk_exchanges(listed)
    for key in sorted(set(on_disk) ^ set(listed)):
        problems.add(key, "exchanges on disk and in MANIFEST.json differ")
    for key in sorted(set(on_disk) & set(listed)):
        entry = listed[key]
        raw = (PROTOCOL / key).read_bytes()
        if not raw.endswith(b"\n") or b"\r" in raw:
            problems.add(key, "every line must end with a single line feed")
        lines = raw.split(b"\n")[:-1]
        if not lines or len(lines) % 2:
            problems.add(key, "must hold request and reply lines in pairs")
            continue
        if entry.get("pairs") != len(lines) // 2:
            problems.add(key, "pair count in MANIFEST.json is out of date")
        if not on_disk[key]["controller"]:
            problems.add(key, "file name must start with the name of a reference controller: " + ", ".join(REFERENCE_CONTROLLERS))
        elif entry.get("controller") != on_disk[key]["controller"]:
            problems.add(key, "controller in MANIFEST.json does not match the file name")
        request_validator = validator_for(registry, entry["schema"], entry["request"])
        reply_validator = validator_for(registry, entry["schema"], entry["reply"])
        messages = []
        for number, line in enumerate(lines, 1):
            try:
                message = strict_loads(line)
            except StrictJsonError as exc:
                problems.add(f"{key}:{number}", str(exc))
                break
            validator = request_validator if number % 2 else reply_validator
            for error in validator.iter_errors(message):
                problems.add(f"{key}:{number}", describe(error))
            messages.append(message)
        else:
            requests, replies = messages[0::2], messages[1::2]
            if requests[0].get("state") != {} or requests[0].get("event") != {"type": "start"}:
                problems.add(f"{key}:1", "the first request must carry state {} and the start event")
            if len({request.get("id") for request in requests}) != len(requests):
                problems.add(key, "request ids must be distinct")
            for index, (request, reply) in enumerate(zip(requests, replies)):
                line = 2 * index + 1
                if reply.get("id") != request.get("id"):
                    problems.add(f"{key}:{line + 1}", "reply id differs from the request id")
                if (request.get("run"), request.get("input")) != (requests[0].get("run"), requests[0].get("input")):
                    problems.add(f"{key}:{line}", "run and input must be identical in every request")
                action = reply.get("action", {})
                last = index == len(requests) - 1
                if last != (action.get("type") in ("finish", "fail")):
                    problems.add(f"{key}:{line + 1}", "exactly the last reply must finish or fail")
                if not last:
                    following = requests[index + 1]
                    if following.get("state") != reply.get("state"):
                        problems.add(f"{key}:{line + 2}", "state must be the state of the previous reply")
                    event = following.get("event", {})
                    if (event.get("type"), event.get("name")) != (action.get("type"), action.get("name")):
                        problems.add(f"{key}:{line + 2}", "event must mirror the type and name of the previous action")
                    if ("value" in event) == ("error" in event):
                        problems.add(f"{key}:{line + 2}", "event must carry exactly one of value and error")
    return len(on_disk)


def check_spec_examples(problems: Problems) -> int:
    if not SPEC.exists():
        problems.add(rel(SPEC), "specification is missing")
        return 0
    text = SPEC.read_text(encoding="utf-8")
    quoted = 0
    for match in SPEC_FIXTURE.finditer(text):
        quoted += 1
        path = PROTOCOL / match.group("path")
        if not path.is_file():
            problems.add("README.md", f"quotes {match.group('path')}, which does not exist")
        elif path.read_text(encoding="utf-8").rstrip("\n") != match.group("body"):
            problems.add("README.md", f"example is not an exact copy of {match.group('path')}")
    if text.count("<!-- fixture:") != quoted:
        problems.add("README.md", "a '<!-- fixture: ... -->' marker is not followed by a json code block")
    return quoted


def _es_number(value: float) -> str:
    """ECMAScript Number::toString of a finite double, as RFC 8785 serializes numbers."""
    if value == 0:
        return "0"
    if value < 0:
        return "-" + _es_number(-value)
    mantissa, _, exponent = repr(value).partition("e")
    whole, _, fraction = mantissa.partition(".")
    digits = (whole + fraction).lstrip("0")
    # The decimal point after len(whole) digits of whole+fraction, shifted by the exponent.
    point = len(whole) + int(exponent or 0) - (len(whole + fraction) - len((whole + fraction).lstrip("0")))
    digits = digits.rstrip("0") or "0"
    k, n = len(digits), point
    if k <= n <= 21:
        return digits + "0" * (n - k)
    if 0 < n <= 21:
        return digits[:n] + "." + digits[n:]
    if -6 < n <= 0:
        return "0." + "0" * -n + digits
    sign = "+" if n - 1 >= 0 else "-"
    head = digits[0] + ("." + digits[1:] if k > 1 else "")
    return f"{head}e{sign}{abs(n - 1)}"


def canonical_json(value) -> str:
    """The RFC 8785 (JCS) form of a JSON value."""
    if value is None:
        return "null"
    if value is True:
        return "true"
    if value is False:
        return "false"
    if isinstance(value, int):
        return _es_number(float(value)) if abs(value) >= 2**53 else str(value)
    if isinstance(value, float):
        return _es_number(value)
    if isinstance(value, str):
        return json.dumps(value, ensure_ascii=False)
    if isinstance(value, list):
        return "[" + ",".join(canonical_json(item) for item in value) + "]"
    keys = sorted(value, key=lambda key: key.encode("utf-16-be"))
    return "{" + ",".join(json.dumps(key, ensure_ascii=False) + ":" + canonical_json(value[key]) for key in keys) + "}"


def args_digest(args) -> str:
    return "sha256:" + hashlib.sha256(canonical_json(args).encode("utf-8")).hexdigest()


def check_digests(manifest: dict, problems: Problems) -> int:
    """Every object with an object `args` and an `args_hash`, in a valid fixture or an example of the
    specification, carries the digest of its arguments. Returns how many digests were checked."""
    documents: list[tuple[str, object]] = []
    for key, entry in sorted(manifest.get("fixtures", {}).items()):
        if entry.get("expected") != "valid" or key in ILLUSTRATIVE_DIGESTS:
            continue
        try:
            documents.append((key, json.loads((PROTOCOL / key).read_text(encoding="utf-8"))))
        except (OSError, ValueError):
            continue  # reported by check_fixtures
    if SPEC.exists():
        for match in SPEC_EXAMPLE.finditer(SPEC.read_text(encoding="utf-8")):
            try:
                documents.append((f"README.md (example at offset {match.start()})", json.loads(match.group("body"))))
            except ValueError:
                continue  # not a single JSON document (a sketch, or JSON Lines)
    checked = 0
    for where, document in documents:
        for pointer, node in walk(document):
            if isinstance(node, dict) and isinstance(node.get("args"), dict) and isinstance(node.get("args_hash"), str):
                checked += 1
                want = args_digest(node["args"])
                if node["args_hash"] != want:
                    problems.add(where, f"args_hash at {pointer or '/'} is not the digest of its args ({want})")
    return checked


def check_spec_tables(schemas: dict[str, dict], problems: Problems) -> int:
    """Member tables in the specification must agree with the schemas on names, order and required flags."""
    if not SPEC.exists():
        return 0
    text = SPEC.read_text(encoding="utf-8")
    tables = 0
    for match in SPEC_MEMBERS.finditer(text):
        tables += 1
        file_name, definition = match.group("file"), match.group("definition")
        label = f"member table of {file_name}#/$defs/{definition}"
        schema = schemas.get(file_name, {}).get("$defs", {}).get(definition)
        for _ in range(8):  # follow aliases such as a reply's result
            if schema is None or "properties" in schema or "$ref" not in schema:
                break
            file_part, _, fragment = schema["$ref"].partition("#")
            file_name = file_part or file_name
            schema = schemas.get(file_name, {}).get("$defs", {}).get(fragment.rsplit("/", 1)[-1])
        if schema is None or not isinstance(schema.get("properties"), dict):
            problems.add("README.md", f"{label}: no such object definition")
            continue
        required = set(schema.get("required", []))
        expected = [(name, "yes" if name in required else "no") for name in schema["properties"]]
        found = []
        for line in match.group("table").splitlines()[2:]:
            cells = [cell.strip() for cell in re.split(r"(?<!\\)\|", line)]
            if len(cells) >= 5:
                found.append((cells[1].strip("`"), cells[3]))
        if found != expected:
            missing = [name for name, _ in expected if name not in dict(found)]
            extra = [name for name, _ in found if name not in dict(expected)]
            flags = [name for name, flag in found if dict(expected).get(name, flag) != flag]
            detail = "; ".join(part for part in (
                f"missing {missing}" if missing else "",
                f"not in the schema {extra}" if extra else "",
                f"wrong required flag {flags}" if flags else "",
            ) if part) or "members are in a different order"
            problems.add("README.md", f"{label} does not match the schema: {detail}")
    if text.count("<!-- members:") != tables:
        problems.add("README.md", "a '<!-- members: ... -->' marker is not followed by a table or does not name schema/<file>#/$defs/<Definition>")
    return tables


# --------------------------------------------------------------------------- main


def report(problems: Problems, note: str) -> int:
    """Print every problem and return the exit status of a failed run."""
    print(f"FAILED: {len(problems.items)} problem(s)")
    for item in problems.items:
        print(f"  - {item}")
    print(note)
    return 1


def main(argv=None) -> int:
    parser = argparse.ArgumentParser(description="Validate the Reins protocol schemas and fixtures.")
    parser.add_argument("--write-manifest", action="store_true", help="regenerate fixtures/MANIFEST.json from the files on disk, then check")
    parser.add_argument("--pin", action="append", default=[], metavar="PATH", help="with --write-manifest: pin the bytes of this fixture (path relative to protocol/)")
    parser.add_argument("--quiet", action="store_true", help="print problems and the final line only")
    args = parser.parse_args(argv)
    if args.pin and not args.write_manifest:
        parser.error("--pin requires --write-manifest")

    problems = Problems()
    schemas = load_schemas(problems)
    if problems:
        return report(problems, "the schema files have problems; nothing else was checked")
    registry = build_registry(schemas)
    referenced = check_refs(schemas, registry, problems)
    if problems:
        return report(problems, "the schemas have references that do not resolve; fixtures were not checked")

    if args.write_manifest:
        write_manifest(schemas, args.pin)
    try:
        manifest = strict_loads(MANIFEST.read_bytes())
    except (OSError, StrictJsonError) as exc:
        problems.add(rel(MANIFEST), f"cannot be read: {exc}")
        manifest = {}
    if manifest and (manifest.get("protocol"), manifest.get("schema_base")) != (PROTOCOL_VERSION, ID_BASE):
        problems.add(rel(MANIFEST), "protocol or schema_base does not match this validator")
    for name, path in manifest.get("schemas", {}).items():
        if path != f"schema/{name}.schema.json" or path.split("/", 1)[1] not in schemas:
            problems.add(rel(MANIFEST), f"schemas entry {name!r} does not name an existing schema file")
    if manifest and set(manifest.get("schemas", {}).values()) != {f"schema/{name}" for name in schemas}:
        problems.add(rel(MANIFEST), "schemas list does not match the files in schema/")

    counts = check_fixtures(manifest, schemas, registry, problems)
    rows = check_coverage(manifest, schemas, referenced, counts, problems)
    malformed = check_malformed(manifest, problems)
    exchanges = check_exchanges(manifest, registry, problems)
    quoted = check_spec_examples(problems)
    tables = check_spec_tables(schemas, problems)
    digests = check_digests(manifest, problems)

    if not args.quiet:
        width = max((len(f"{f.split('.', 1)[0]}/{d}") for f, d, *_ in rows), default=10)
        print(f"{'definition'.ljust(width)}  kind     valid  invalid")
        for file_name, definition, kind, valid, invalid in rows:
            print(f"{(file_name.split('.', 1)[0] + '/' + definition).ljust(width)}  {kind.ljust(7)}  {valid:5d}  {invalid:7d}")
        print()
    total_valid = sum(row[3] for row in rows)
    total_invalid = sum(row[4] for row in rows)
    summary = (
        f"{len(schemas)} schemas, {sum(len(s['$defs']) for s in schemas.values())} definitions, "
        f"{sum(1 for row in rows if row[2] == 'message')} message definitions, "
        f"{total_valid} valid and {total_invalid} invalid fixtures, {malformed} malformed lines, "
        f"{exchanges} exchanges, {quoted} examples and {tables} member tables in README.md, {digests} argument digests"
    )
    if problems:
        return report(problems, summary)
    print(f"OK: {summary}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
