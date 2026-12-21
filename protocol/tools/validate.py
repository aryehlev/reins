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
10. Wherever a valid fixture, an HTTP fixture or an example in protocol/README.md has an object
    `args` next to an `args_hash`, the digest is the sha256 of the RFC 8785 canonical form of
    `args` (except the seven fixtures of revision 1.0 listed in ILLUSTRATIVE_DIGESTS).
11. openapi.yaml is one strict JSON text (the JSON syntax of YAML 1.2), declares OpenAPI 3.1.1,
    the 2020-12 dialect, a bearer security scheme and the current revision of VERSIONING.md, and
    is well formed: unique operationIds, declared tags, path parameters that match the template,
    a description for every response, only application/json and text/event-stream bodies, Media
    Type Objects with only schema, example, examples, encoding and x- extensions. Every
    `$ref` resolves: `#/components/...` within the document, `schema/<file>#/$defs/<Definition>`
    (or a member of one) against the schema files. Definitions it refers to count as referenced.
12. Every operation of README.md sections 11.4 and 11.6 appears exactly once (`x-reins-ops`), with
    the method, path, query parameters, request body and success response of the tables there;
    for a host operation, path, query and body members together are exactly the members of its
    `<Operation>Params` definition, with the same schemas.
13. The status table of section 11.1 gives every registry code exactly one status (the 500 row
    spelled out in registry order); `x-reins-status` equals it; every error response of every
    operation is an ErrorBody whose `x-reins-codes` is that status's row; every code in an
    operation's `x-reins-errors` has a declared response, and every declared error status a code.
14. Every HTTP fixture under fixtures/http/<operation>/ is listed in MANIFEST.json with its
    operation, status and sha256, and matches its operation: routing (method, path, the `Accept`
    of subscribe, `unrouted` for none), authentication (fake tokens, token_missing exactly when no
    well-formed bearer token is sent, WWW-Authenticate by reason), the order of section 11.3 (a
    request refused at steps 6 and 7 fails with invalid_message whose data.path and data.reason
    name what is refused; any other failure or success comes with a valid request), the status of
    the error code and its presence in `x-reins-errors`, response headers (Cache-Control,
    Content-Type, Retry-After only where declared), success bodies against the operation's
    schemas, and event streams (ids, types, order, the final event). Every operation has a fixture
    of a success and one of a failure, and every status of the table appears in some fixture.
15. Every script journal fixture under fixtures/journal (README.md, section 6.8) is listed in
    MANIFEST.json with its sha256 and, for a conversation, its pair count and journal limit. Every
    line is a request with a reply or an error; requests are DecideRequests, replies DecideReplies
    with the request's id, and every state is a ScriptState (a `start` request's `{}` apart); in a
    file that does not start with `bad-`, a request that is not a `start` carries the state of the
    previous reply; a reply that proposes an action records it as `pending`, with the digest of
    section 6.8.4; a reply that ends the run has no `pending`; an error is `internal` with a
    `data.reason` of section 6.8.7 and the members that go with it. Every case of
    args-digests.json carries the digest of section 6.8.4.
16. Every verified-diff fixture under fixtures/vdiff (README.md, section 5.6) is listed in MANIFEST.json
    with its expected outcome and sha256, has the members description, diff, before, expect and
    optionally produced, and gives exactly its `expect` when this script's own applier of section 5.6
    plays it: the tree `after`, or the error `code` with every member of `data` it names. Together the
    fixtures expect a success, stale_revision, and validation_failed with each of bad_format, bad_path
    and digest_mismatch. The applier refuses what every applier refuses: aliases of `.git` in paths and
    link targets, a NUL byte in a link target, an escaped unpaired surrogate and a mode that is not a
    string in a verification line.
17. Every artifact put that a fixture answers (sections 7.10 and 8.16, revision 1.4) is answered
    truthfully: a valid `WorkerPutArtifactReply` or `PutArtifactReply` whose `id` is that of a valid
    `WorkerPutArtifactRequest` or `PutArtifactRequest`, and the 200 response of every HTTP
    `artifact_put` fixture, reports in `bytes` the length of the content put (decoded from base64
    when `encoding` says so) and, when it has a `digest`, the sha256 of that content. Replies that
    name the same `ref` report the same size and digest. Every chunk of an artifact read that a valid
    `ArtifactReply` or `WorkerArtifactReply` or the 200 response of an HTTP `artifact` or
    `artifact_read` fixture holds is consistent: its `content` is `next - offset` bytes (decoded from
    base64 when `encoding` says so), `next` is at most the artifact's `bytes`, and `eof` is whether
    `next` equals it; four chunks of revision 1.0 that carry illustrative sizes are exempt and named
    in READ_ILLUSTRATIVE (a valid fixture never changes).

Exit status is 0 when everything holds and 1 otherwise. `--write-manifest` regenerates
MANIFEST.json from the files on disk (keeping existing `sha256` pins of schema fixtures; the
`sha256` of HTTP fixtures is always that of the file) before checking. `--pin PATH` adds a pin
for one fixture.
"""

from __future__ import annotations

import argparse
import base64
import binascii
import hashlib
import json
import re
import string
import sys
import urllib.parse
from pathlib import Path

try:
    from jsonschema import Draft202012Validator
    from jsonschema.exceptions import SchemaError
    from referencing import Registry, Resource
    from referencing.exceptions import NoSuchResource, Unresolvable, Unretrievable
    from referencing.jsonschema import DRAFT202012
except ImportError as exc:  # pragma: no cover - environment problem, reported plainly
    sys.stderr.write(f"validate.py needs the 'jsonschema' package (>= 4.18): {exc}\n")
    sys.exit(2)

PROTOCOL = Path(__file__).resolve().parent.parent
SCHEMA_DIR = PROTOCOL / "schema"
FIXTURE_DIR = PROTOCOL / "fixtures"
MANIFEST = FIXTURE_DIR / "MANIFEST.json"
SPEC = PROTOCOL / "README.md"
VERSIONING = PROTOCOL / "VERSIONING.md"
OPENAPI = PROTOCOL / "openapi.yaml"
HTTP_DIR = FIXTURE_DIR / "http"
JOURNAL_DIR = FIXTURE_DIR / "journal"

DIALECT = "https://json-schema.org/draft/2020-12/schema"
ID_BASE = "https://github.com/aryehlev/reins/protocol/v1/schema/"
PROTOCOL_VERSION = 1
REFERENCE_CONTROLLERS = ("one-pass", "repair")
MIN_FIXTURES = 2
FIXTURE_NAME = re.compile(r"^[a-z0-9][a-z0-9-]*$")
SPEC_FIXTURE = re.compile(r"<!-- fixture: (?P<path>[^ ]+) -->\n```(?:json|jsonl)\n(?P<body>.*?)\n```", re.S)
SPEC_EXAMPLE = re.compile(r"```json\n(?P<body>.*?)\n```", re.S)
SPEC_MEMBERS = re.compile(r"<!-- members: schema/(?P<file>[a-z]+\.schema\.json)#/\$defs/(?P<definition>\w+) -->\n(?P<table>(?:\|[^\n]*\n)+)")

# The HTTP binding (README.md, section 11; openapi.yaml; fixtures/http).
OPENAPI_VERSION = "3.1.1"
OPENAPI_ID = ID_BASE[: -len("schema/")] + "openapi.yaml"  # so that `schema/<file>` resolves to the schemas' $id
HTTP_METHODS = ("get", "put", "post", "delete", "options", "head", "patch", "trace")
JSON_MEDIA_TYPE = "application/json"
SSE_MEDIA_TYPE = "text/event-stream"
# The fixed fields of a Media Type Object of OpenAPI 3.1.1; any other member is an extension (x-...).
MEDIA_TYPE_FIELDS = {"schema", "example", "examples", "encoding"}
JSON_MEDIA = re.compile(r"application/json(\s*;\s*charset=utf-8)?", re.I)
TOKEN_HEADER = re.compile(r"[Bb][Ee][Aa][Rr][Ee][Rr] ([A-Za-z0-9._~+/-]+=*)")  # RFC 6750 b64token, section 11.2
MIN_TOKEN_CHARS, MAX_TOKEN_CHARS = 32, 1024
FAKE_TOKEN = "not-a-real-secret"
QUERY_INTEGER = re.compile(r"0|[1-9][0-9]*")
MAX_SAFE_INTEGER = 2**53 - 1
MAX_BODY_BYTES = 16 * 1024 * 1024
UNRESERVED = frozenset(string.ascii_letters + string.digits + "-._~")
UNROUTED = "unrouted"
UNROUTED_CODES = ("unauthorized", "unsupported_version", "unsupported_op")
BODY_REASONS = ("content_type", "not_json", "too_large")  # data.reason of invalid_message, section 11.3
COMMON_HTTP_CODES = ("invalid_message", "unauthorized", "internal")
FINAL_EVENTS = ("run.completed", "run.failed", "run.cancelled")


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


def disk_journal(previous: dict) -> dict[str, dict]:
    """The MANIFEST entries of fixtures/journal. `journal_limit` is kept from the previous manifest."""
    entries: dict[str, dict] = {}
    for path in sorted(JOURNAL_DIR.glob("*")) if JOURNAL_DIR.is_dir() else []:
        key = rel(path)
        digest = hashlib.sha256(path.read_bytes()).hexdigest()
        if path.name == ARGS_DIGESTS:
            entries[key] = {"kind": "args-digests", "sha256": digest}
            continue
        entry = {"schema": "schema/controller.schema.json", "script": JOURNAL_SCRIPT,
                 "pairs": path.read_bytes().count(b"\n")}
        if "journal_limit" in previous.get(key, {}):
            entry["journal_limit"] = previous[key]["journal_limit"]
        entry["sha256"] = digest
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
        "http": disk_http(),
        "journal": disk_journal(previous.get("journal", {})),
        "vdiff": disk_vdiff(),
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
    """Every object with an object `args` and an `args_hash`, in a valid fixture, an HTTP fixture or an example
    of the specification, carries the digest of its arguments. Returns how many digests were checked."""
    documents: list[tuple[str, object]] = []
    for key, entry in sorted(manifest.get("fixtures", {}).items()):
        if entry.get("expected") != "valid" or key in ILLUSTRATIVE_DIGESTS:
            continue
        try:
            documents.append((key, json.loads((PROTOCOL / key).read_text(encoding="utf-8"))))
        except (OSError, ValueError):
            continue  # reported by check_fixtures
    for key in sorted(manifest.get("http", {})):
        try:
            documents.append((key, json.loads((PROTOCOL / key).read_text(encoding="utf-8"))))
        except (OSError, ValueError):
            continue  # reported by check_http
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


# --------------------------------------------------------------------------- script journal (section 6.8)

ARGS_DIGESTS = "args-digests.json"
JOURNAL_SCRIPT = "journal-echo"
JOURNAL_LIMIT_DEFAULT = 1_048_576
JOURNAL_LIMIT_BOUNDS = (1_024, 8_388_608)
JOURNAL_ENTRY_TYPES = ("model", "tool", "input", "checkpoint", "spawn", "join")
JOURNAL_STEPS = ("model", "tool", "input", "checkpoint", "spawn", "join", "mcp_call", "emit", "success", "blocked", "fail")
# data.reason of a script controller's errors, and the members that go with each (section 6.8.7).
JOURNAL_REASONS = {
    "not_deterministic": {"step"},
    "unexpected_event": set(),
    "bad_journal": set(),
    "bad_arguments": set(),
    "awaited_outside": set(),
    "journal_limit": {"limit", "size"},
}


def journal_args(kind: str, *, args=None, workspace=None, prompt=None, schema=None, label=None, children=None,
                 runs=None):
    """The object whose digest is the `args` of a journal entry (section 6.8.4)."""
    if kind in ("model", "tool"):
        keyed = dict(args or {})
        if kind == "tool" and workspace is not None:
            keyed["\u0000workspace"] = workspace
        return keyed
    if kind == "input":
        keyed = {"prompt": prompt}
        if schema is not None:
            keyed["schema"] = schema
        return keyed
    if kind == "spawn":
        return {"children": children}
    if kind == "join":
        return {} if runs is None else {"runs": runs}
    return {"label": label}


def action_digest(action: dict) -> str:
    kind = action.get("type")
    return args_digest(journal_args(kind, args=action.get("args"), workspace=action.get("workspace"),
                                    prompt=action.get("prompt"), schema=action.get("schema"), label=action.get("label"),
                                    children=action.get("children"), runs=action.get("runs")))


def journal_size(state) -> int:
    return len(canonical_json(state).encode("utf-8"))


def check_args_digests(key: str, raw: bytes, problems: Problems) -> int:
    try:
        cases = strict_loads(raw)
    except StrictJsonError as exc:
        problems.add(key, str(exc))
        return 0
    if not isinstance(cases, list) or len(cases) < 12:
        problems.add(key, "must be an array of at least 12 cases")
        return 0
    kinds = set()
    for index, case in enumerate(cases):
        where = f"{key}#/{index}"
        allowed = {"type", "name", "args", "workspace", "prompt", "schema", "label", "children", "runs", "digest"}
        if not isinstance(case, dict) or set(case) - allowed or case.get("type") not in JOURNAL_ENTRY_TYPES \
                or not isinstance(case.get("digest"), str):
            problems.add(where, f"a case has type (one of {', '.join(JOURNAL_ENTRY_TYPES)}), digest and only {sorted(allowed)}")
            continue
        kinds.add(case["type"])
        want = args_digest(journal_args(case["type"], args=case.get("args"), workspace=case.get("workspace"),
                                        prompt=case.get("prompt"), schema=case.get("schema"), label=case.get("label"),
                                        children=case.get("children"), runs=case.get("runs")))
        if case["digest"] != want:
            problems.add(where, f"digest is not the digest of section 6.8.4 ({want})")
    if kinds != set(JOURNAL_ENTRY_TYPES):
        problems.add(key, "needs cases of every entry type")
    return len(cases)


def check_journal_line(key: str, number: int, line: dict, validators: dict, limit: int, problems: Problems) -> bool:
    """One line of a conversation. Returns whether the line is shaped well enough to chain."""
    where = f"{key}:{number}"
    if not isinstance(line, dict) or "request" not in line or len(set(line) & {"reply", "error"}) != 1 \
            or set(line) - {"request", "reply", "error"}:
        problems.add(where, "a line is an object with request and exactly one of reply and error")
        return False
    request = line["request"]
    for error in validators["DecideRequest"].iter_errors(request):
        problems.add(where, f"request: {describe(error)}")
    if not isinstance(request, dict):
        return False
    program = request.get("input")
    steps = program.get("steps") if isinstance(program, dict) else None
    if not isinstance(steps, list) or not all(isinstance(step, dict) and step.get("do") in JOURNAL_STEPS for step in steps):
        problems.add(where, f"request input is not a {JOURNAL_SCRIPT} program (section 6.8.8)")
    state = request.get("state")
    tampered = Path(key).name.startswith("bad-")
    if not tampered and not (state == {} and request.get("event") == {"type": "start"}):
        for error in validators["ScriptState"].iter_errors(state):
            problems.add(where, f"request state: {describe(error)}")
    if "error" in line:
        error = line["error"]
        data = error.get("data") if isinstance(error, dict) else None
        reason = data.get("reason") if isinstance(data, dict) else None
        if not isinstance(error, dict) or set(error) != {"code", "data"} or error.get("code") != "internal" \
                or reason not in JOURNAL_REASONS:
            problems.add(where, f"error is {{\"code\": \"internal\", \"data\": {{\"reason\": ...}}}} with a reason of section 6.8.7")
            return False
        if set(data) != {"reason"} | JOURNAL_REASONS[reason]:
            problems.add(where, f"data of {reason} has exactly the members {sorted({'reason'} | JOURNAL_REASONS[reason])}")
        elif reason == "journal_limit" and (data["limit"] != limit or not isinstance(data["size"], int) or data["size"] <= limit):
            problems.add(where, f"journal_limit names the limit {limit} and a size above it")
        elif reason == "not_deterministic" and (not isinstance(data["step"], int) or isinstance(data["step"], bool) or data["step"] < 0):
            problems.add(where, "step is a journal index")
        return True
    reply = line["reply"]
    for error in validators["DecideReply"].iter_errors(reply):
        problems.add(where, f"reply: {describe(error)}")
    if not isinstance(reply, dict):
        return False
    if reply.get("id") != request.get("id"):
        problems.add(where, "reply id differs from the request id")
    state = reply.get("state")
    for error in validators["ScriptState"].iter_errors(state):
        problems.add(where, f"reply state: {describe(error)}")
    if not isinstance(state, dict):
        return False
    if journal_size(state) > limit:
        problems.add(where, f"reply state is {journal_size(state)} bytes long, more than the journal limit {limit}")
    action = reply.get("action") if isinstance(reply.get("action"), dict) else {}
    pending = state.get("pending")
    if action.get("type") in JOURNAL_ENTRY_TYPES:
        want = {"type": action["type"], "args": action_digest(action)}
        if action["type"] in ("model", "tool"):
            want["name"] = action.get("name")
        if pending != want:
            problems.add(where, f"pending must record the proposed action: {json.dumps(want)}")
    elif pending is not None:
        problems.add(where, "a reply that ends the run has no pending")
    return True


def check_journal(manifest: dict, registry: Registry, problems: Problems) -> tuple[int, int]:
    """Section 6.8: the journal fixtures. Returns (conversations, argument digest cases)."""
    listed = manifest.get("journal", {})
    on_disk = {rel(path) for path in sorted(JOURNAL_DIR.glob("*"))} if JOURNAL_DIR.is_dir() else set()
    for key in sorted(on_disk - set(listed)):
        problems.add(key, "journal fixture on disk is not in MANIFEST.json (run with --write-manifest)")
    for key in sorted(set(listed) - on_disk):
        problems.add(key, "MANIFEST.json lists a journal fixture that is not on disk")
    validators = {name: validator_for(registry, "schema/controller.schema.json", name)
                  for name in ("DecideRequest", "DecideReply", "ScriptState")}
    conversations = cases = 0
    for key in sorted(on_disk & set(listed)):
        entry, path = listed[key], PROTOCOL / key
        raw = path.read_bytes()
        if entry.get("sha256") != hashlib.sha256(raw).hexdigest():
            problems.add(key, "sha256 in MANIFEST.json does not match the file (run with --write-manifest)")
        if path.name == ARGS_DIGESTS:
            if entry != {"kind": "args-digests", "sha256": entry.get("sha256")}:
                problems.add(key, "manifest entry is {\"kind\": \"args-digests\", \"sha256\": ...}")
            cases += check_args_digests(key, raw, problems)
            continue
        if path.suffix != ".jsonl" or not FIXTURE_NAME.match(path.stem):
            problems.add(key, "a journal fixture is <kebab-case-name>.jsonl or args-digests.json")
            continue
        conversations += 1
        limit = entry.get("journal_limit", JOURNAL_LIMIT_DEFAULT)
        if set(entry) - {"schema", "script", "pairs", "journal_limit", "sha256"} \
                or (entry.get("schema"), entry.get("script")) != ("schema/controller.schema.json", JOURNAL_SCRIPT) \
                or not isinstance(limit, int) or not JOURNAL_LIMIT_BOUNDS[0] <= limit <= JOURNAL_LIMIT_BOUNDS[1]:
            problems.add(key, f"manifest entry has schema, script {JOURNAL_SCRIPT}, pairs, sha256 and a journal_limit within "
                              f"{JOURNAL_LIMIT_BOUNDS[0]}..={JOURNAL_LIMIT_BOUNDS[1]}")
            continue
        if not raw.endswith(b"\n") or b"\r" in raw:
            problems.add(key, "every line must end with a single line feed")
        lines = raw.split(b"\n")[:-1]
        if entry.get("pairs") != len(lines) or not lines:
            problems.add(key, "pair count in MANIFEST.json is out of date")
        tampered = path.name.startswith("bad-")
        previous = None  # the previous line, when it was a reply
        first = None  # the first request of the current run
        for number, text in enumerate(lines, 1):
            try:
                line = strict_loads(text)
            except StrictJsonError as exc:
                problems.add(f"{key}:{number}", str(exc))
                break
            if not check_journal_line(key, number, line, validators, limit, problems):
                previous = None
                continue
            request = line["request"]
            if request.get("event") == {"type": "start"} and request.get("state") == {}:
                first = request
            elif first is None:
                problems.add(f"{key}:{number}", "a conversation starts with a start request and state {}")
            elif (request.get("run"), request.get("input")) != (first.get("run"), first.get("input")):
                problems.add(f"{key}:{number}", "run and input must be those of the run's first request")
            elif not tampered and request.get("event", {}).get("type") != "start":
                if previous is None or request.get("state") != previous["reply"].get("state"):
                    problems.add(f"{key}:{number}", "state must be the state of the previous reply")
                else:
                    action = previous["reply"].get("action", {})
                    event = request.get("event", {})
                    expected = "finish" if action.get("type") == "finish" else action.get("type")
                    if event.get("type") != expected or event.get("name") != action.get("name"):
                        problems.add(f"{key}:{number}", "event must answer the previous action")
            previous = line if "reply" in line else None
    return conversations, cases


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


# --------------------------------------------------------------------------- the HTTP binding


def escape_token(token) -> str:
    return str(token).replace("~", "~0").replace("/", "~1")


def json_pointer(parts) -> str:
    return "".join("/" + escape_token(part) for part in parts)


def resolve_pointer(document, pointer: str):
    """The value at a JSON Pointer (RFC 6901). Raises KeyError when there is none."""
    if pointer == "":
        return document
    if not pointer.startswith("/"):
        raise KeyError(pointer)
    node = document
    for token in pointer[1:].split("/"):
        token = token.replace("~1", "/").replace("~0", "~")
        if isinstance(node, dict) and token in node:
            node = node[token]
        elif isinstance(node, list) and re.fullmatch(r"0|[1-9][0-9]*", token) and int(token) < len(node):
            node = node[int(token)]
        else:
            raise KeyError(pointer)
    return node


def related(a: str, b: str) -> bool:
    """True when one JSON Pointer is the other or lies inside it."""
    return a == b or a.startswith(b + "/") or b.startswith(a + "/") or a == "" or b == ""


def markdown_cells(line: str) -> list[str]:
    return [cell.strip() for cell in re.split(r"(?<!\\)\|", line.strip())[1:-1]]


def markdown_tables(text: str):
    """Yield (header cells, rows of cells) for every pipe table in a piece of Markdown."""
    lines = text.split("\n")
    index = 0
    while index < len(lines):
        if lines[index].startswith("|") and index + 1 < len(lines) and re.fullmatch(r"\|[-| :]+\|", lines[index + 1]):
            header, rows = markdown_cells(lines[index]), []
            index += 2
            while index < len(lines) and lines[index].startswith("|"):
                rows.append(markdown_cells(lines[index]))
                index += 1
            yield header, rows
        else:
            index += 1


def spec_section(text: str, number: str) -> str:
    """The text of the section `### <number> ...` of the specification, up to the next heading."""
    match = re.search(rf"^### {re.escape(number)} .*$", text, re.M)
    if not match:
        return ""
    end = re.search(r"^#{2,3} ", text[match.end():], re.M)
    return text[match.start(): match.end() + end.start()] if end else text[match.start():]


def current_revision() -> str:
    """The protocol revision that VERSIONING.md names as current."""
    if not VERSIONING.exists():
        return ""
    match = re.search(r"^\| Protocol revision \|[^|]*\| `([0-9]+\.[0-9]+)` \|", VERSIONING.read_text(encoding="utf-8"), re.M)
    return match.group(1) if match else ""


def decode_segment(segment: str):
    """Percent-decode one path segment exactly once; None when it is not percent-encoded UTF-8."""
    out = bytearray()
    index = 0
    while index < len(segment):
        if segment[index] == "%":
            digits = segment[index + 1:index + 3]
            if not re.fullmatch(r"[0-9A-Fa-f]{2}", digits):
                return None
            out.append(int(digits, 16))
            index += 3
        else:
            out += segment[index].encode("utf-8")
            index += 1
    try:
        return out.decode("utf-8")
    except UnicodeDecodeError:
        return None


def encode_segment(value: str) -> str:
    """The percent-encoding a client sends (section 11.3): every byte outside the unreserved set, as %XX, and
    every dot of a value made only of dots (protocol 1.3)."""
    if value and value.strip(".") == "":
        return "%2E" * len(value)
    return "".join(char if char in UNRESERVED else "".join(f"%{byte:02X}" for byte in char.encode("utf-8")) for char in value)


def error_pointers(error) -> list[str]:
    """JSON Pointers to the members a schema error is about (the missing or unexpected member itself)."""
    base = json_pointer(error.absolute_path)
    instance = error.instance
    if error.validator == "required" and isinstance(instance, dict):
        return [f"{base}/{escape_token(name)}" for name in error.validator_value if name not in instance] or [base]
    if error.validator == "additionalProperties" and isinstance(instance, dict) and isinstance(error.schema, dict):
        known = set(error.schema.get("properties", {}))
        patterns = list(error.schema.get("patternProperties", {}))
        extra = [name for name in instance if name not in known and not any(re.search(p, name) for p in patterns)]
        return [f"{base}/{escape_token(name)}" for name in extra] or [base]
    return [base]


def spec_status_table(text: str, registry_codes: list[str], problems: Problems) -> dict[int, list[str]]:
    """The status table of section 11.1, with the 500 row spelled out. Every registry code has one status."""
    section = spec_section(text, "11.1")
    rows = next((rows for header, rows in markdown_tables(section) if header == ["HTTP status", "Codes"]), None)
    if rows is None:
        problems.add("README.md", "section 11.1 has no table | HTTP status | Codes |")
        return {}
    table: dict[int, list[str]] = {}
    for cells in rows:
        if len(cells) != 2 or not cells[0].isdigit():
            problems.add("README.md", f"status table of section 11.1: malformed row {cells}")
            continue
        codes = re.findall(r"`([a-z_]+)`", cells[1])
        if cells[1] == "every other code":
            spelled = re.search(r'"Every other code" is, in the order of section 4\.2: (.*?)\. Every code', section, re.S)
            if not spelled:
                problems.add("README.md", "section 11.1 does not spell out the codes of \"every other code\"")
            codes = re.findall(r"`([a-z_]+)`", spelled.group(1)) if spelled else []
            rest = [code for code in registry_codes if all(code not in listed for listed in table.values())]
            if codes != rest:
                problems.add("README.md", f"section 11.1: \"every other code\" must be, in registry order, {rest}")
        table[int(cells[0])] = codes
    seen: dict[str, int] = {}
    for status, codes in table.items():
        for code in codes:
            if code not in registry_codes:
                problems.add("README.md", f"status table of section 11.1 names {code}, which is not in the registry")
            elif code in seen:
                problems.add("README.md", f"status table of section 11.1 gives {code} two statuses ({seen[code]} and {status})")
            seen[code] = status
    for code in registry_codes:
        if code not in seen:
            problems.add("README.md", f"status table of section 11.1 gives the registry code {code} no status")
    return table


def spec_unauthorized(text: str, problems: Problems) -> dict[str, str]:
    """`data.reason` of `unauthorized` -> the WWW-Authenticate header that goes with it (section 11.2)."""
    section = spec_section(text, "11.2")
    rows = next((rows for header, rows in markdown_tables(section) if header and header[0] == "`data.reason`"), None)
    if rows is None:
        problems.add("README.md", "section 11.2 has no table of `unauthorized` reasons")
        return {}
    headers = {}
    for cells in rows:
        reason, error = cells[0].strip("`"), cells[-1].strip("`")
        headers[reason] = 'Bearer realm="reins"' + ("" if error == "none" else f', error="{error}"')
    return headers


def spec_operations(text: str, problems: Problems) -> dict[str, dict]:
    """The operations of section 11.4 and the steps of section 11.6, with their tables of requests and bodies."""
    found: dict[str, dict] = {}
    for number, role, first in (("11.4", "host", "Operation"), ("11.6", "worker", "Step")):
        tables = list(markdown_tables(spec_section(text, number)))
        routes = next((rows for header, rows in tables if header[:2] == [first, "Request"]), None)
        bodies = next((rows for header, rows in tables if header[:2] == [first, "Request body"]), None)
        if routes is None or bodies is None:
            problems.add("README.md", f"section {number} needs a table | {first} | Request | and a table | {first} | Request body | ... |")
            continue
        previous = None
        for cells in routes:
            name = cells[0].strip("`")
            route = re.fullmatch(r"`(GET|POST|PUT|PATCH|DELETE) ([^`?]+)(?:\?([^`]*))?`", cells[1])
            if route:
                query = [part.split("=", 1)[0] for part in (route.group(3) or "").split("&") if part]
                spec = {"method": route.group(1), "path": route.group(2), "query": query}
            elif previous and cells[1].startswith(f"the same `{previous['method']}`"):
                spec = {"method": previous["method"], "path": previous["path"], "query": None}
            else:
                problems.add("README.md", f"section {number}: cannot read the request of {name}: {cells[1]}")
                continue
            if name in found:
                problems.add("README.md", f"section {number}: {name} is listed twice")
            spec.update(role=role, stream_request="text/event-stream" in cells[1])
            found[name] = previous = spec
        described = set()
        for cells in bodies:
            name = cells[0].strip("`")
            if name not in found or len(cells) < 3:
                problems.add("README.md", f"section {number}: the table of bodies names {name}, which has no request")
                continue
            described.add(name)
            request, response = cells[1], cells[2]
            quoted = re.findall(r"`([^`]+)`", request)
            spec = found[name]
            spec["body"] = [item for item in quoted if re.fullmatch(r"[A-Z][A-Za-z]*", item)]
            spec["body_optional"] = "none" in request
            listed_query = [item for item in quoted if re.fullmatch(r"[a-z_]+", item)]
            if spec["query"] is None:
                spec["query"] = listed_query
            elif listed_query and listed_query != spec["query"]:
                problems.add("README.md", f"section {number}: the query parameters of {name} differ between its two tables")
            spec["result"] = [item for item in re.findall(r"`([^`]+)`", response) if re.fullmatch(r"[A-Z][A-Za-z]*", item)]
            spec["stream"] = "event stream" in response
            spec["no_content"] = "204" in response
        for name, spec in found.items():
            if spec["role"] == role and name not in described:
                problems.add("README.md", f"section {number}: the table of bodies has no row for {name}")
    return found


class HttpBinding:
    """openapi.yaml, read once, with what the checks of the HTTP fixtures need from it and from section 11."""

    def __init__(self, document: dict, registry: Registry):
        self.document = document
        resource = Resource.from_contents(document, default_specification=DRAFT202012)
        self.registry = registry.with_resource(OPENAPI_ID, resource)
        self.operations: dict[tuple[str, str], str] = {}  # (METHOD, path template) -> JSON Pointer of the operation
        self.carried: dict[str, tuple[str, str]] = {}  # operation of section 11 -> (METHOD, path template)
        self.validators: dict[str, Draft202012Validator] = {}

    def node(self, pointer: str):
        try:
            return resolve_pointer(self.document, pointer)
        except KeyError:
            return None

    def follow(self, pointer: str) -> str:
        """The pointer of what `pointer` names once Reference Objects (`$ref` to `#/...`) are followed."""
        for _ in range(8):
            node = self.node(pointer)
            if isinstance(node, dict) and isinstance(node.get("$ref"), str) and node["$ref"].startswith("#/"):
                pointer = node["$ref"][1:]
            else:
                break
        return pointer

    def validator(self, pointer: str) -> Draft202012Validator:
        """A validator for the schema object at `pointer` in openapi.yaml, whose relative `$ref`s reach schema/."""
        if pointer not in self.validators:
            fragment = urllib.parse.quote(pointer, safe="/~$")
            self.validators[pointer] = Draft202012Validator({"$ref": f"{OPENAPI_ID}#{fragment}"}, registry=self.registry)
        return self.validators[pointer]

    def parameters(self, operation: str) -> list[tuple[str, dict]]:
        """(pointer, parameter object) for every parameter of an operation."""
        found = []
        for index, _ in enumerate(self.node(f"{operation}/parameters") or []):
            pointer = self.follow(f"{operation}/parameters/{index}")
            parameter = self.node(pointer)
            if isinstance(parameter, dict):
                found.append((pointer, parameter))
        return found

    def media(self, pointer: str, media_type: str) -> str:
        return f"{self.follow(pointer)}/content/{escape_token(media_type)}"

    def route(self, method: str, path: str):
        """(operation pointer, raw path parameters) of the operation that a method and path name, or (None, {})."""
        segments = path.split("/")
        for (template_method, template), pointer in self.operations.items():
            parts = template.split("/")
            if template_method != method or len(parts) != len(segments):
                continue
            values = {}
            for part, segment in zip(parts, segments):
                if part.startswith("{") and part.endswith("}") and segment:
                    values[part[1:-1]] = segment
                elif part != segment:
                    break
            else:
                return pointer, values
        return None, {}


def schema_refs(schema) -> list[str]:
    """Names of the definitions a body schema of openapi.yaml refers to: one `$ref`, or a `oneOf` of them."""
    if not isinstance(schema, dict):
        return []
    members = schema.get("oneOf", [schema])
    return [member["$ref"].rsplit("/", 1)[-1] for member in members if isinstance(member, dict) and isinstance(member.get("$ref"), str)]


def terminal_schema(schemas: dict[str, dict], file_name: str, schema, depth: int = 0):
    """Follow `$ref`s from a schema of `file_name` to the schema that says something itself."""
    if not isinstance(schema, dict) or not isinstance(schema.get("$ref"), str) or depth > 8:
        return schema
    file_part, _, fragment = schema["$ref"].partition("#")
    if file_part.startswith("schema/"):
        file_part = file_part[len("schema/"):]
    file_name = file_part or file_name
    try:
        target = resolve_pointer(schemas.get(file_name, {}), fragment)
    except KeyError:
        return None
    return terminal_schema(schemas, file_name, target, depth + 1)


def same_schema(a, b) -> bool:
    """Whether two schemas say the same, descriptions aside."""
    def bare(node):
        if isinstance(node, dict):
            return {key: bare(value) for key, value in node.items() if key not in ("description", "$comment")}
        if isinstance(node, list):
            return [bare(value) for value in node]
        return node
    return bare(a) == bare(b)


def find_definition(schemas: dict[str, dict], name: str):
    """(file name, definition) of the definition called `name` in any schema file."""
    for file_name in sorted(schemas):
        if name in schemas[file_name]["$defs"]:
            return file_name, schemas[file_name]["$defs"][name]
    return None, None


def load_openapi(schemas: dict[str, dict], registry: Registry, problems: Problems):
    """Parse openapi.yaml and check its structure and its references. Returns (binding, referenced definitions)."""
    where = rel(OPENAPI)
    if not OPENAPI.exists():
        problems.add(where, "is missing")
        return None, set()
    try:
        document = strict_loads(OPENAPI.read_bytes())
    except StrictJsonError as exc:
        problems.add(where, f"must be written in the JSON syntax of YAML, as one strict JSON text: {exc}")
        return None, set()
    if not isinstance(document, dict):
        problems.add(where, "is not an object")
        return None, set()
    binding = HttpBinding(document, registry)

    if document.get("openapi") != OPENAPI_VERSION:
        problems.add(where, f"openapi must be {OPENAPI_VERSION!r}")
    info = document.get("info")
    if not isinstance(info, dict) or not isinstance(info.get("title"), str) or not isinstance(info.get("version"), str):
        problems.add(where, "info needs a title and a version")
    elif info["version"] != current_revision():
        problems.add(where, f"info.version {info['version']!r} is not the current revision of VERSIONING.md ({current_revision()!r})")
    if document.get("jsonSchemaDialect") != DIALECT:
        problems.add(where, f"jsonSchemaDialect must be {DIALECT}")
    components = document.get("components") if isinstance(document.get("components"), dict) else {}
    schemes = components.get("securitySchemes", {})
    if not any(isinstance(s, dict) and (s.get("type"), str(s.get("scheme")).lower()) == ("http", "bearer") for s in schemes.values()):
        problems.add(where, "needs a security scheme of type http with scheme bearer")
    security = document.get("security")
    if not security or any(name not in schemes for requirement in security for name in requirement):
        problems.add(where, "security must require the declared bearer scheme")
    tags = {tag.get("name") for tag in document.get("tags", []) if isinstance(tag, dict)}

    referenced: set[tuple[str, str]] = set()
    for pointer, node in walk(document):
        target = node.get("$ref")
        if not isinstance(target, str):
            continue
        in_schema = re.search(r"/(schema|x-reins-event-data)(/|$)", pointer)
        if not in_schema and set(node) - {"$ref", "summary", "description"}:
            problems.add(where, f"{pointer}: a Reference Object has only $ref, summary and description")
        file_part, _, fragment = target.partition("#")
        if file_part == "":
            if not fragment.startswith("/components/") or binding.node(fragment) is None:
                problems.add(where, f"{pointer}/$ref does not resolve to a component: {target}")
            continue
        file_name = file_part[len("schema/"):] if file_part.startswith("schema/") else None
        if file_name not in schemas:
            problems.add(where, f"{pointer}/$ref must name a schema file of schema/: {target}")
            continue
        try:
            resolve_pointer(schemas[file_name], fragment)
        except KeyError:
            problems.add(where, f"{pointer}/$ref does not resolve: {target}")
            continue
        match = re.fullmatch(r"/\$defs/([^/]+)(/properties/[^/]+)?", fragment)
        if not match:
            problems.add(where, f"{pointer}/$ref must point at a definition or a member of one: {target}")
            continue
        referenced.add((file_name, match.group(1)))
    # A reference that names a schema resolves for a validator too (the registry decides, not this script).
    for pointer, node in walk(document):
        if isinstance(node.get("$ref"), str) and not node["$ref"].startswith("#") and re.search(r"/(schema|x-reins-event-data)(/|$)", pointer):
            try:
                binding.registry.resolver(base_uri=OPENAPI_ID).lookup(node["$ref"])
            except (Unresolvable, NoSuchResource, Unretrievable) as exc:
                problems.add(where, f"{pointer}/$ref does not resolve for a validator: {node['$ref']} ({exc.__class__.__name__})")

    # Every Media Type Object (a member of a `content` map) has only the fields of OpenAPI 3.1.1 and
    # extensions: a description belongs to the Response or Request Body Object around it.
    for pointer, node in walk(document):
        if re.search(r"/(schema|x-reins-event-data)(/|$)", pointer) or not isinstance(node.get("content"), dict):
            continue
        for media_type, media in node["content"].items():
            where_media = f"{pointer}/content/{escape_token(media_type)}"
            if not isinstance(media, dict):
                problems.add(where, f"{where_media}: is not a Media Type Object")
                continue
            extra = sorted(member for member in media if member not in MEDIA_TYPE_FIELDS and not member.startswith("x-"))
            if extra:
                problems.add(where, f"{where_media}: a Media Type Object has only {sorted(MEDIA_TYPE_FIELDS)} and x- extensions, not {extra}")

    operation_ids: set[str] = set()
    paths = document.get("paths")
    if not isinstance(paths, dict) or not paths:
        problems.add(where, "has no paths")
        return binding, referenced
    for path, item in paths.items():
        if not re.fullmatch(r"/v1(/([a-z]+|\{[a-z]+\}))+", path):
            problems.add(where, f"path {path} must start with /v1 and consist of literal or {{parameter}} segments")
        template_names = re.findall(r"\{([^}]+)\}", path)
        for method, operation in item.items():
            label = f"{method.upper()} {path}"
            if method not in HTTP_METHODS or not isinstance(operation, dict):
                problems.add(where, f"{path}: {method} is not an operation")
                continue
            pointer = f"/paths/{escape_token(path)}/{method}"
            binding.operations[(method.upper(), path)] = pointer
            name = operation.get("x-reins-operation")
            if operation.get("operationId") != name or not isinstance(name, str):
                problems.add(where, f"{label}: operationId must equal x-reins-operation")
            if operation.get("operationId") in operation_ids:
                problems.add(where, f"{label}: operationId {operation.get('operationId')} is used twice")
            operation_ids.add(operation.get("operationId"))
            carried = operation.get("x-reins-ops", [name])
            if name not in carried:
                problems.add(where, f"{label}: x-reins-ops must include x-reins-operation")
            for op in carried:
                if op in binding.carried:
                    problems.add(where, f"operation {op} appears twice ({' '.join(binding.carried[op])} and {label})")
                binding.carried[op] = (method.upper(), path)
            if not isinstance(operation.get("summary"), str) or not operation.get("tags") or not set(operation["tags"]) <= tags:
                problems.add(where, f"{label}: needs a summary and tags declared at the top level")
            seen = set()
            for parameter_pointer, parameter in binding.parameters(pointer):
                key = (parameter.get("name"), parameter.get("in"))
                if key in seen:
                    problems.add(where, f"{label}: parameter {key[0]} ({key[1]}) is declared twice")
                seen.add(key)
                if key[1] not in ("path", "query", "header") or not isinstance(parameter.get("schema"), dict):
                    problems.add(where, f"{label}: parameter {key[0]} needs `in` path, query or header and a schema")
                if key[1] == "path" and parameter.get("required") is not True:
                    problems.add(where, f"{label}: path parameter {key[0]} must be required")
            declared_path = sorted(name for name, location in seen if location == "path")
            if declared_path != sorted(template_names):
                problems.add(where, f"{label}: path parameters {declared_path} differ from the template {sorted(template_names)}")
            body = operation.get("requestBody")
            if body is not None:
                content = binding.node(binding.follow(f"{pointer}/requestBody") + "/content")
                if not isinstance(content, dict) or set(content) != {JSON_MEDIA_TYPE} or "schema" not in content[JSON_MEDIA_TYPE]:
                    problems.add(where, f"{label}: a request body is application/json with a schema")
                if method == "get":
                    problems.add(where, f"{label}: a GET has no body")
            responses = operation.get("responses")
            if not isinstance(responses, dict) or not responses:
                problems.add(where, f"{label}: has no responses")
                continue
            for status in responses:
                response = binding.node(binding.follow(f"{pointer}/responses/{status}"))
                if not re.fullmatch(r"[1-5][0-9][0-9]", status) or not isinstance(response, dict):
                    problems.add(where, f"{label}: response {status} is not a status with a Response Object")
                    continue
                if not isinstance(response.get("description"), str):
                    problems.add(where, f"{label}: response {status} needs a description")
                media = set(response.get("content", {}))
                if status.startswith("2") and status not in ("200", "204"):
                    problems.add(where, f"{label}: a successful operation answers 200 or 204 (section 11.1)")
                if (status == "204") == bool(media) or not media <= {JSON_MEDIA_TYPE, SSE_MEDIA_TYPE}:
                    problems.add(where, f"{label}: response {status} has content {sorted(media)}; 204 has none, every other status application/json")
    return binding, referenced


def check_operation_coverage(binding: HttpBinding, spec_ops: dict[str, dict], schemas: dict[str, dict], problems: Problems) -> None:
    """Every operation of section 11 appears exactly once, with the method, path, parameters and bodies of section 11."""
    where = rel(OPENAPI)
    for name in sorted(set(spec_ops) - set(binding.carried)):
        problems.add(where, f"operation {name} of section 11 is missing")
    for name in sorted(set(binding.carried) - set(spec_ops)):
        problems.add(where, f"{name} is not an operation of section 11")
    query_by_operation: dict[str, set[str]] = {}
    for name, spec in spec_ops.items():
        if name not in binding.carried:
            continue
        method, path = binding.carried[name]
        label = f"operation {name}"
        if (spec["method"], spec["path"]) != (method, path):
            problems.add(where, f"{label} is {method} {path}, but section 11 says {spec['method']} {spec['path']}")
            continue
        pointer = binding.operations[(method, path)]
        operation = binding.node(pointer)
        if operation.get("tags") != [spec["role"]]:
            problems.add(where, f"{label}: tags must be [{spec['role']!r}]")
        parameters = {(p.get("name"), p.get("in")): (ptr, p) for ptr, p in binding.parameters(pointer)}
        query = {n for n, location in parameters if location == "query"}
        query_by_operation.setdefault(pointer, set()).update(spec["query"])
        if not set(spec["query"]) <= query:
            problems.add(where, f"{label}: section 11 allows the query parameters {spec['query']}, openapi.yaml declares {sorted(query)}")
        if spec["stream_request"] != ("subscribe" == name):
            problems.add("README.md", f"section 11.4: only subscribe asks for text/event-stream ({name})")

        # Bodies, as the tables of bodies of sections 11.4 and 11.6 list them.
        body_pointer = binding.follow(f"{pointer}/requestBody")
        body = operation.get("requestBody") and binding.node(body_pointer)
        if spec["body"]:
            refs = schema_refs(binding.node(f"{body_pointer}/content/{escape_token(JSON_MEDIA_TYPE)}/schema")) if body else []
            if refs != spec["body"]:
                problems.add(where, f"{label}: the request body is {refs}, section 11 says {spec['body']}")
            elif bool(body.get("required")) == spec["body_optional"]:
                problems.add(where, f"{label}: requestBody.required must be {not spec['body_optional']}")
        elif body:
            problems.add(where, f"{label}: section 11 gives it no request body")
        responses = operation.get("responses", {})
        ok = binding.node(binding.follow(f"{pointer}/responses/200")) or {}
        content = ok.get("content", {})
        if spec["result"] and schema_refs(content.get(JSON_MEDIA_TYPE, {}).get("schema")) != spec["result"]:
            problems.add(where, f"{label}: the 200 response must be {spec['result']}")
        if spec["stream"] and SSE_MEDIA_TYPE not in content:
            problems.add(where, f"{label}: the 200 response must offer {SSE_MEDIA_TYPE}")
        if spec["no_content"] != ("204" in responses):
            problems.add(where, f"{label}: a 204 response is {'required' if spec['no_content'] else 'not allowed'} by section 11")

        # A host operation's params are its path, query and body members together (section 11.3, step 7).
        if spec["role"] != "host":
            continue
        params = schemas["host.schema.json"]["$defs"].get(name[0].upper() + name[1:] + "Params")
        if not isinstance(params, dict) or not isinstance(params.get("properties"), dict):
            problems.add("schema/host.schema.json", f"{label} has no params definition")
            continue
        members = params["properties"]
        in_path = re.findall(r"\{([^}]+)\}", path)
        rest = [member for member in members if member not in in_path]
        if not set(in_path) <= set(members):
            problems.add(where, f"{label}: path parameters {in_path} are not members of its params")
        for member in in_path:
            ptr, parameter = parameters.get((member, "path"), (None, {}))
            if member in members and not same_schema(terminal_schema(schemas, "", parameter.get("schema")), terminal_schema(schemas, "host.schema.json", members[member])):
                problems.add(where, f"{label}: the schema of path parameter {member} differs from its params member")
        if method == "GET":
            if set(spec["query"]) != set(rest):
                problems.add(where, f"{label}: query parameters {spec['query']} differ from the params members {rest}")
            for member in spec["query"]:
                ptr, parameter = parameters.get((member, "query"), (None, {}))
                if member in members and not same_schema(terminal_schema(schemas, "", parameter.get("schema")), terminal_schema(schemas, "host.schema.json", members[member])):
                    problems.add(where, f"{label}: the schema of query parameter {member} differs from its params member")
        elif len(spec["body"]) == 1:
            file_name, definition = find_definition(schemas, spec["body"][0])
            if not isinstance(definition, dict) or not isinstance(definition.get("properties"), dict):
                problems.add(where, f"{label}: the body {spec['body'][0]} is not an object definition")
                continue
            if list(definition["properties"]) != rest:
                problems.add(where, f"{label}: the members of {spec['body'][0]} {list(definition['properties'])} differ from its params without the path {rest}")
            elif sorted(definition.get("required", [])) != sorted(set(params.get("required", [])) - set(in_path)):
                problems.add(where, f"{label}: {spec['body'][0]} requires other members than its params")
            else:
                for member in rest:
                    if not same_schema(terminal_schema(schemas, file_name, definition["properties"][member]), terminal_schema(schemas, "host.schema.json", members[member])):
                        problems.add(where, f"{label}: member {member} of {spec['body'][0]} differs from its params member")
    for pointer, names in query_by_operation.items():
        declared = {p.get("name") for _, p in binding.parameters(pointer) if p.get("in") == "query"}
        if declared != names:
            problems.add(where, f"{pointer}: declares the query parameters {sorted(declared)}, section 11 allows {sorted(names)}")


def check_statuses(binding: HttpBinding, table: dict[int, list[str]], registry_codes: list[str], problems: Problems) -> dict[str, int]:
    """x-reins-status is the table of section 11.1; every response and every operation's codes agree with it."""
    where = rel(OPENAPI)
    status_of = {code: status for status, codes in table.items() for code in codes}
    declared = binding.document.get("x-reins-status")
    if declared != {str(status): codes for status, codes in table.items()}:
        problems.add(where, "x-reins-status differs from the status table of section 11.1")
    for (method, path), pointer in binding.operations.items():
        label = f"{method} {path}"
        operation = binding.node(pointer)
        errors = operation.get("x-reins-errors")
        if not isinstance(errors, list) or len(set(errors)) != len(errors or []):
            problems.add(where, f"{label}: x-reins-errors must be a list of distinct codes")
            continue
        for code in COMMON_HTTP_CODES:
            if code not in errors:
                problems.add(where, f"{label}: every operation can fail with {code} (section 11.3)")
        statuses = {int(status) for status in operation.get("responses", {}) if not status.startswith("2")}
        for code in errors:
            if code not in registry_codes:
                problems.add(where, f"{label}: x-reins-errors names {code}, which is not in the registry")
            elif status_of.get(code) not in statuses:
                problems.add(where, f"{label}: can fail with {code} but declares no {status_of.get(code)} response")
        for status in sorted(statuses):
            if not any(status_of.get(code) == status for code in errors):
                problems.add(where, f"{label}: declares a {status} response but no code of it in x-reins-errors")
            response = binding.node(binding.follow(f"{pointer}/responses/{status}")) or {}
            if response.get("x-reins-codes") != table.get(status):
                problems.add(where, f"{label}: the x-reins-codes of its {status} response differ from the status table")
            schema = response.get("content", {}).get(JSON_MEDIA_TYPE, {}).get("schema")
            if schema_refs(schema) != ["ErrorBody"]:
                problems.add(where, f"{label}: the body of its {status} response must be ErrorBody")
    return status_of


def disk_http() -> dict[str, dict]:
    """Manifest entries of the HTTP fixtures on disk: {operation, status, sha256}."""
    entries: dict[str, dict] = {}
    if not HTTP_DIR.exists():
        return entries
    for path in sorted(HTTP_DIR.rglob("*.json")):
        raw = path.read_bytes()
        entry = {"operation": None, "status": None, "sha256": hashlib.sha256(raw).hexdigest()}
        try:
            document = strict_loads(raw)
            entry["operation"] = document.get("operation")
            entry["status"] = document.get("response", {}).get("status")
        except (StrictJsonError, AttributeError):
            pass
        entries[rel(path)] = entry
    return entries


class HttpContext:
    """What the check of one HTTP fixture needs."""

    def __init__(self, binding, spec_ops, status_of, unauthorized, registry, schemas):
        self.binding = binding
        self.spec_ops = spec_ops
        self.status_of = status_of
        self.unauthorized = unauthorized
        self.registry = registry
        self.schemas = schemas
        self.error_body = validator_for(registry, "schema/common.schema.json", "ErrorBody")
        self.params: dict[str, Draft202012Validator] = {}

    def params_validator(self, name: str):
        definition = name[0].upper() + name[1:] + "Params"
        if definition not in self.schemas["host.schema.json"]["$defs"]:
            return None
        if definition not in self.params:
            self.params[definition] = validator_for(self.registry, "schema/host.schema.json", definition)
        return self.params[definition]


def check_http_shape(key: str, document, problems: Problems) -> bool:
    """The members of an HTTP fixture (README.md, section 14). Returns whether the rest can be checked."""
    if not isinstance(document, dict) or set(document) != {"operation", "description", "request", "response"}:
        problems.add(key, "must have exactly the members operation, description, request and response")
        return False
    good = True
    if not isinstance(document["description"], str) or not document["description"].strip() or "\n" in document["description"]:
        problems.add(key, "description must be one non-empty line")
    request, response = document["request"], document["response"]
    if not isinstance(request, dict) or not {"method", "target", "headers"} <= set(request) or set(request) - {"method", "target", "headers", "body", "raw", "omitted"}:
        problems.add(key, "request must have method, target and headers, and may have one of body, raw and omitted")
        return False
    if len(set(request) & {"body", "raw", "omitted"}) > 1:
        problems.add(key, "request may have at most one of body, raw and omitted")
        good = False
    if not isinstance(request["method"], str) or not re.fullmatch(r"[A-Z]+", request["method"]):
        problems.add(key, "request method must be an upper-case token")
        good = False
    if not isinstance(request["target"], str) or not re.fullmatch(r"/[!-~]*", request["target"]) or "#" in request["target"]:
        problems.add(key, "request target must be an origin-form path and query")
        good = False
    for member in ("raw", "omitted"):
        if member in request and not isinstance(request[member], str):
            problems.add(key, f"request {member} must be a string")
            good = False
    if not isinstance(response, dict) or not {"status", "headers"} <= set(response) or set(response) - {"status", "headers", "body", "stream"}:
        problems.add(key, "response must have status and headers, and may have body or stream")
        return False
    if not isinstance(response["status"], int) or isinstance(response["status"], bool):
        problems.add(key, "response status must be an integer")
        good = False
    for part, headers in (("request", request["headers"]), ("response", response["headers"])):
        if not isinstance(headers, dict) or not all(isinstance(v, str) and re.fullmatch(r"[a-z0-9-]+", k) for k, v in headers.items()):
            problems.add(key, f"{part} headers must map lower-case names to strings")
            good = False
    return good


def query_is_integer(context: HttpContext, pointer: str) -> bool:
    """Whether the query parameter at `pointer` of openapi.yaml takes a decimal integer."""
    schema = terminal_schema(context.schemas, "", context.binding.node(f"{pointer}/schema"))
    return isinstance(schema, dict) and schema.get("type") == "integer"


def request_refusals(context: HttpContext, key: str, name: str, operation: str, raw_params: dict, query_text: str,
                     request: dict, problems: Problems) -> list[tuple[str, object, str]]:
    """Why a server refuses a routed, authenticated request at steps 6 and 7 of section 11.3:
    (JSON Pointer into the params, `data.reason`, explanation). Empty when the request is valid."""
    binding = context.binding
    refusals: list[tuple[str, object, str]] = []
    headers = request["headers"]
    params: dict = {}
    parameters = {(p.get("name"), p.get("in")): ptr for ptr, p in binding.parameters(operation)}
    for member, segment in raw_params.items():
        value = decode_segment(segment)
        if value is None:
            refusals.append((f"/{member}", None, f"path parameter {member} is not percent-encoded UTF-8"))
            continue
        pointer = parameters.get((member, "path"))
        for error in binding.validator(f"{pointer}/schema").iter_errors(value) if pointer else []:
            refusals.append((f"/{member}", None, f"path parameter {member}: {describe(error)}"))
        params[member] = value
    allowed = set(context.spec_ops[name]["query"])
    seen = set()
    for part in query_text.split("&") if query_text else []:
        member, _, value = part.partition("=")
        pointer = f"/{escape_token(member)}"
        declared = parameters.get((member, "query"))
        if member not in allowed:
            refusals.append((pointer, None, f"query parameter {member!r} is not allowed for {name}"))
        elif member in seen:
            refusals.append((pointer, None, f"query parameter {member} is repeated"))
        elif declared and not query_is_integer(context, declared):
            # A query parameter that is not a number (the `run` of `artifact_read`, revision 1.4) is
            # percent-encoded like a path parameter and checked against its schema.
            text = decode_segment(value)
            if text is None:
                refusals.append((pointer, None, f"query parameter {member} is not percent-encoded UTF-8"))
            else:
                for error in binding.validator(f"{declared}/schema").iter_errors(text):
                    refusals.append((pointer, None, f"query parameter {member}: {describe(error)}"))
                params[member] = text
        elif not QUERY_INTEGER.fullmatch(value) or int(value) > MAX_SAFE_INTEGER:
            refusals.append((pointer, None, f"query parameter {member} is not a decimal integer"))
        else:
            params[member] = int(value)
        seen.add(member)
    if name == "subscribe" and "last-event-id" in headers:
        value = headers["last-event-id"]
        if not QUERY_INTEGER.fullmatch(value) or int(value) > MAX_SAFE_INTEGER:
            refusals.append(("/after", None, "Last-Event-ID is not a decimal integer"))
        else:
            params["after"] = int(value)

    method = request["method"]
    has_body = bool(set(request) & {"body", "raw", "omitted"})
    content_type = headers.get("content-type")
    body = None
    if method == "GET":
        if has_body:
            refusals.append(("", None, "a GET has no body"))
    elif "omitted" in request:
        length = headers.get("content-length", "")
        if not length.isdigit() or int(length) <= MAX_BODY_BYTES:
            problems.add(key, f"`omitted` stands for a body larger than {MAX_BODY_BYTES} bytes, whose size content-length states")
        refusals.append(("", "too_large", "the body is larger than the limit"))
    elif has_body and (content_type is None or not JSON_MEDIA.fullmatch(content_type)):
        refusals.append(("", "content_type", f"the media type {content_type!r} is not application/json"))
    elif "raw" in request:
        try:
            parsed = strict_loads(request["raw"].encode("utf-8"))
        except StrictJsonError:
            parsed = None
        if isinstance(parsed, dict):
            problems.add(key, "`raw` is for a body that is not a JSON object; this one belongs in `body`")
        refusals.append(("", "not_json", "the body is not a JSON object"))
    else:
        body = request.get("body", {})
        if not isinstance(body, dict):
            refusals.append(("", "not_json", "the body is not a JSON object"))
            body = None
    if body is not None:
        schema = binding.media(f"{operation}/requestBody", JSON_MEDIA_TYPE) + "/schema"
        if binding.node(schema) is None:
            if body:
                refusals.append(("", None, f"{name} has no request body"))
        else:
            for error in binding.validator(schema).iter_errors(body):
                refusals.extend((pointer, None, describe(error)) for pointer in error_pointers(error))
        if context.spec_ops[name]["role"] == "host":
            params.update(body)
    if context.spec_ops[name]["role"] == "host" and (body is not None or method == "GET"):
        validator = context.params_validator(name)
        for error in validator.iter_errors(params) if validator else []:
            for pointer in error_pointers(error):
                if not any(pointer == known for known, _, _ in refusals):
                    refusals.append((pointer, None, f"params: {describe(error)}"))
    return refusals


def check_stream(context: HttpContext, key: str, items, run: str, cursor, event_schema: str, problems: Problems) -> None:
    """The SSE messages of a subscribe fixture (section 11.5)."""
    if not isinstance(items, list):
        problems.add(key, "stream must be a list of SSE messages")
        return
    validator = context.binding.validator(event_schema)
    last = cursor
    final = False
    for index, item in enumerate(items):
        where = f"{key} stream[{index}]"
        if not isinstance(item, dict) or not item or set(item) - {"id", "event", "data", "retry", "comment"}:
            problems.add(where, "an SSE message has some of id, event, data, retry and comment")
            continue
        if "comment" in item or "retry" in item:
            if len(item) != 1:
                problems.add(where, "a comment or a retry line stands alone")
            elif "comment" in item and (not isinstance(item["comment"], str) or "\n" in item["comment"]):
                problems.add(where, "a comment is one line of text")
            elif "retry" in item and (not isinstance(item["retry"], int) or isinstance(item["retry"], bool) or item["retry"] < 0):
                problems.add(where, "retry is a number of milliseconds")
            continue
        data = item.get("data")
        if final:
            problems.add(where, "the stream ends after run.completed, run.failed or run.cancelled")
        for error in validator.iter_errors(data):
            problems.add(where, f"data is not an event: {describe(error)}")
        if not isinstance(data, dict):
            continue
        if item.get("event") != data.get("type"):
            problems.add(where, "event must be the type of the event in data")
        if data.get("run") != run:
            problems.add(where, "an event of another run")
        if data.get("ephemeral") is True:
            if "id" in item:
                problems.add(where, "an ephemeral event has no id")
            continue
        if item.get("id") != str(data.get("seq")):
            problems.add(where, "id must be the seq of the durable event")
        elif isinstance(last, int) and isinstance(data.get("seq"), int):
            if data["seq"] <= last:
                problems.add(where, "durable events follow the cursor in seq order")
            last = data["seq"]
        final = data.get("type") in FINAL_EVENTS


def check_http_fixture(context: HttpContext, key: str, document, problems: Problems) -> tuple[str, int, bool]:
    """Check one HTTP fixture. Returns (operation or unrouted, status, whether the response is a success)."""
    binding = context.binding
    directory = Path(key).parts[2]
    request, response = document["request"], document["response"]
    name = document["operation"]
    status = response["status"]
    headers, response_headers = request["headers"], response["headers"]
    success = 200 <= status < 300
    if (directory == UNROUTED) != (name is None) or (name is not None and name != directory):
        problems.add(key, f"operation must be {'null' if directory == UNROUTED else repr(directory)}, as the directory says")
        return directory, status, success

    # Body of the response: a success of the operation, or an ErrorBody whose code has this status.
    code, data = None, {}
    if response_headers.get("cache-control") != "no-store":
        problems.add(key, "every response carries cache-control: no-store")
    if "body" in response and "stream" in response:
        problems.add(key, "a response has a body or a stream, not both")
    if not success:
        body = response.get("body")
        if "body" not in response or response_headers.get("content-type") != JSON_MEDIA_TYPE:
            problems.add(key, "an error response has an application/json body")
        for error in context.error_body.iter_errors(body):
            problems.add(key, f"response body is not an ErrorBody: {describe(error)}")
        if isinstance(body, dict) and isinstance(body.get("error"), dict):
            code = body["error"].get("code")
            data = body["error"].get("data") if isinstance(body["error"].get("data"), dict) else {}
            if context.status_of.get(code) != status:
                problems.add(key, f"{code} is HTTP {context.status_of.get(code)} (section 11.1), not {status}")
    elif status not in (200, 204):
        problems.add(key, "a successful operation answers 200 or 204")
    retry_after = response_headers.get("retry-after")
    if retry_after is not None and not re.fullmatch(r"[1-9][0-9]*", retry_after):
        problems.add(key, "retry-after is a number of seconds, at least 1")
    expected_challenge = context.unauthorized.get(data.get("reason")) if code == "unauthorized" else None
    if code == "unauthorized" and expected_challenge is None:
        problems.add(key, f"unauthorized needs a data.reason of section 11.2: {sorted(context.unauthorized)}")
    if response_headers.get("www-authenticate") != expected_challenge:
        problems.add(key, f"www-authenticate must be {expected_challenge!r}" if expected_challenge else "www-authenticate goes with 401 only")

    # Steps 2 to 4 of section 11.3: authentication, version, route.
    authorization = headers.get("authorization")
    token = TOKEN_HEADER.fullmatch(authorization) if isinstance(authorization, str) else None
    if authorization is not None and FAKE_TOKEN not in authorization:
        problems.add(key, f"tokens in fixtures are obviously fake: they contain {FAKE_TOKEN!r}")
    if token and not MIN_TOKEN_CHARS <= len(token.group(1)) <= MAX_TOKEN_CHARS:
        problems.add(key, f"a token has {MIN_TOKEN_CHARS} to {MAX_TOKEN_CHARS} characters")
    missing = token is None
    if missing != (code == "unauthorized" and data.get("reason") == "token_missing"):
        problems.add(key, "a request without a well-formed bearer token, and only such a request, fails with token_missing")
    path, _, query_text = request["target"].partition("?")
    operation, raw_params = binding.route(request["method"], path)
    if name is None:
        if operation is not None:
            problems.add(key, f"{request['method']} {path} is an operation; this fixture belongs in its directory")
        version = re.match(r"/v([0-9]+)(/|$)", path)
        if code == "unauthorized":
            pass
        elif version and version.group(1) != str(PROTOCOL_VERSION):
            if code != "unsupported_version" or data.get("received") != int(version.group(1)):
                problems.add(key, f"the version prefix /v{version.group(1)} fails with unsupported_version and data.received {version.group(1)}")
        elif code != "unsupported_op" or data.get("op") != f"{request['method']} {path}":
            problems.add(key, f"a request that matches no operation fails with unsupported_op and data.op {request['method'] + ' ' + path!r}")
        if code not in UNROUTED_CODES:
            problems.add(key, f"a request that matches no operation fails with one of {UNROUTED_CODES}")
        if success:
            problems.add(key, "a request that matches no operation cannot succeed")
        return directory, status, success

    if operation is None:
        problems.add(key, f"{request['method']} {path} matches no operation of openapi.yaml")
        return directory, status, success
    carried = binding.node(operation).get("x-reins-ops", [binding.node(operation).get("x-reins-operation")])
    wants_stream = SSE_MEDIA_TYPE in headers.get("accept", "")
    selected = "subscribe" if "subscribe" in carried and wants_stream else next((op for op in carried if op != "subscribe"), None)
    if selected != name:
        problems.add(key, f"{request['method']} {request['target']} with these headers is {selected}, not {name}")
        return directory, status, success
    if "last-event-id" in headers and name != "subscribe":
        problems.add(key, "only subscribe sends Last-Event-ID")
    responses = binding.node(operation).get("responses", {})
    if str(status) not in responses:
        problems.add(key, f"{name} declares no {status} response")
    elif retry_after is not None:
        declared = binding.node(binding.follow(f"{operation}/responses/{status}")).get("headers", {})
        if "retry-after" not in {header.lower() for header in declared}:
            problems.add(key, f"{name} declares no Retry-After header for {status}")
    if code is not None and code not in binding.node(operation).get("x-reins-errors", []):
        problems.add(key, f"{name} does not list {code} in x-reins-errors")

    # Steps 6 and 7: the request is refused exactly when the response says so.
    refusals = request_refusals(context, key, name, operation, raw_params, query_text, request, problems)
    if code == "invalid_message":
        if not refusals:
            # The request passed steps 6 and 7: the operation itself refused it (section 8, for example an
            # artifact offset beyond the end), which never concerns the body's media type, syntax or size.
            if data.get("reason") in BODY_REASONS:
                problems.add(key, f"data.reason {data['reason']} is a refusal of the body, but the body is acceptable")
        else:
            reason, pointer = data.get("reason"), data.get("path")
            if reason is not None and not any(r == reason for _, r, _ in refusals):
                problems.add(key, f"data.reason {reason} does not describe the request: " + "; ".join(m for _, _, m in refusals))
            if pointer is not None and not any(related(pointer, p) for p, _, _ in refusals):
                problems.add(key, f"data.path {pointer!r} names no refused member: " + "; ".join(f"{p} {m}" for p, _, m in refusals))
            if reason == "too_large" and data.get("limit") != MAX_BODY_BYTES:
                problems.add(key, f"data.limit of too_large is {MAX_BODY_BYTES}")
    elif refusals and code not in ("unsupported_version", "unsupported_op") and status != 401:
        problems.add(key, "the request would be refused with invalid_message: " + "; ".join(f"{p or '/'}: {m}" for p, _, m in refusals))
    if success:
        for member, segment in raw_params.items():
            value = decode_segment(segment)
            if value is not None and encode_segment(value) != segment:
                problems.add(key, f"path parameter {member} must be percent-encoded as {encode_segment(value)}")

    if status == 204:
        if set(response) & {"body", "stream"} or "content-type" in response_headers:
            problems.add(key, "a 204 response has no body")
    elif success and "stream" in response:
        if name != "subscribe" or response_headers.get("content-type") != SSE_MEDIA_TYPE:
            problems.add(key, f"only subscribe answers with an event stream, as {SSE_MEDIA_TYPE}")
        run = decode_segment(raw_params.get("run", ""))
        cursor = headers.get("last-event-id") or dict(part.partition("=")[::2] for part in query_text.split("&") if part).get("after")
        cursor = int(cursor) if isinstance(cursor, str) and cursor.isdigit() else None
        schema = binding.media(f"{operation}/responses/200", SSE_MEDIA_TYPE) + "/x-reins-event-data"
        check_stream(context, key, response["stream"], run, cursor, schema, problems)
    elif success:
        if "body" not in response or response_headers.get("content-type") != JSON_MEDIA_TYPE:
            problems.add(key, "a 200 response has an application/json body")
        else:
            schema = binding.media(f"{operation}/responses/{status}", JSON_MEDIA_TYPE) + "/schema"
            if binding.node(schema) is None:
                problems.add(key, f"{name} declares no application/json body for {status}")
            else:
                for error in binding.validator(schema).iter_errors(response["body"]):
                    problems.add(key, f"response body: {describe(error)}")
    return directory, status, success


def check_http(manifest: dict, context, problems: Problems) -> int:
    """The HTTP fixtures under fixtures/http: layout, manifest entries and digests, and each exchange."""
    listed = manifest.get("http", {})
    on_disk = disk_http()
    for key in sorted(set(on_disk) - set(listed)):
        problems.add(key, "HTTP fixture on disk is not in MANIFEST.json (run with --write-manifest)")
    for key in sorted(set(listed) - set(on_disk)):
        problems.add(key, "MANIFEST.json lists an HTTP fixture that is not on disk")
    if HTTP_DIR.exists():
        for path in sorted(HTTP_DIR.rglob("*")):
            if path.is_file() and path.suffix != ".json":
                problems.add(rel(path), "stray file in fixtures/http")
    if context is None:
        return len(on_disk)
    operations = set(context.spec_ops)
    outcomes: dict[str, set[bool]] = {}
    statuses: set[int] = set()
    for key in sorted(set(listed) & set(on_disk)):
        entry, actual = listed[key], on_disk[key]
        if entry.get("sha256") != actual["sha256"]:
            problems.add(key, "content differs from the sha256 in MANIFEST.json")
        elif entry != actual:
            problems.add(key, "entry in MANIFEST.json is out of date (run with --write-manifest)")
        parts = Path(key).parts  # fixtures / http / operation / name.json
        if len(parts) != 4 or parts[2] not in operations | {UNROUTED} or not FIXTURE_NAME.fullmatch(Path(key).stem):
            problems.add(key, f"path must be fixtures/http/<operation or {UNROUTED}>/<kebab-case-name>.json")
            continue
        try:
            document = strict_loads((PROTOCOL / key).read_bytes())
        except StrictJsonError as exc:
            problems.add(key, f"not one strict JSON document ({exc})")
            continue
        if not check_http_shape(key, document, problems):
            continue
        directory, status, success = check_http_fixture(context, key, document, problems)
        outcomes.setdefault(directory, set()).add(success)
        statuses.add(status)
    for name in sorted(operations):
        for success, kind in ((True, "a success"), (False, "a failure")):
            if success not in outcomes.get(name, set()):
                problems.add(f"fixtures/http/{name}", f"needs at least one fixture of {kind}")
    for status in sorted(set(context.status_of.values()) - statuses):
        problems.add("fixtures/http", f"no fixture answers with status {status}")
    return len(on_disk)


def check_http_binding(manifest: dict, schemas: dict[str, dict], registry: Registry, binding, problems: Problems) -> tuple[int, int]:
    """openapi.yaml against section 11 and the schemas, then the HTTP fixtures. Returns (operations, HTTP fixtures)."""
    text = SPEC.read_text(encoding="utf-8") if SPEC.exists() else ""
    registry_codes = schemas.get("common.schema.json", {}).get("$defs", {}).get("ErrorCode", {}).get("anyOf", [{}])[0].get("enum", [])
    if not registry_codes:
        problems.add("schema/common.schema.json", "ErrorCode has no enum of registry codes")
    table = spec_status_table(text, registry_codes, problems)
    unauthorized = spec_unauthorized(text, problems)
    spec_ops = spec_operations(text, problems)
    context = None
    if binding is not None:
        check_operation_coverage(binding, spec_ops, schemas, problems)
        status_of = check_statuses(binding, table, registry_codes, problems)
        context = HttpContext(binding, spec_ops, status_of, unauthorized, registry, schemas)
    count = check_http(manifest, context, problems)
    return (len(binding.carried) if binding else 0), count


# --------------------------------------------------------------------------- main


# --------------------------------------------------------------------------- verified diffs (section 5.6)
#
# A second, independent applier of section 5.6 (the first is reins-tools' `VerifiedDiff`), on a tree held
# in memory: {path: (kind, bytes)}, kind "file", "exec" or "link" (a link's bytes are its target).
# Directories are implied by paths. Every fixture under fixtures/vdiff is played through it.

VDIFF_DIR = FIXTURE_DIR / "vdiff"
VDIFF_MODES = {"100644": "file", "100755": "exec", "120000": "link"}
VDIFF_MODE_OF = {kind: mode for mode, kind in VDIFF_MODES.items()}
VDIFF_DIGEST = re.compile(r"sha256:[0-9a-f]{64}")
VDIFF_HUNK = re.compile(r"@@ -(0|[1-9][0-9]*),(0|[1-9][0-9]*) \+(0|[1-9][0-9]*),(0|[1-9][0-9]*) @@")
VDIFF_INDEX = re.compile(r"index ([0-9a-f]{40})\.\.([0-9a-f]{40})(?: (100644|100755|120000))?")
VDIFF_LITERAL = re.compile(r"literal (0|[1-9][0-9]*)")
VDIFF_MAX_LITERAL = 1 << 30
VDIFF_NO_NEWLINE = "\\ No newline at end of file"
VDIFF_BASE85 = "0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz!#$%&()*+-;<=>?@^_`{|}~"
VDIFF_EMPTY = "sha256:" + hashlib.sha256(b"").hexdigest()
VDIFF_REASONS = ("bad_format", "bad_path", "not_regular", "digest_mismatch")
# The code points HFS+ ignores in names (git's is_hfs_dotgit list): steps 2 and 8 of section 5.6.
VDIFF_HFS_IGNORABLE = re.compile("[\u200c-\u200f\u202a-\u202e\u206a-\u206f\ufeff]")
VDIFF_SURROGATE = re.compile("[\ud800-\udfff]")
# Unicode's White_Space property (a path does not end with one of them).
VDIFF_WHITE_SPACE = frozenset("\t\n\u000b\u000c\r \u0085\u00a0\u1680\u2000\u2001\u2002\u2003\u2004\u2005\u2006"
                              "\u2007\u2008\u2009\u200a\u2028\u2029\u202f\u205f\u3000")
VDIFF_NOT_PATH = re.compile("[\u0000-\u001f\u007f-\u009f\u2028\u2029\\\\]")
VDIFF_FIXTURE_MEMBERS = {"description", "diff", "produced", "before", "expect"}


class VdiffRefusal(Exception):
    """An applier's refusal: the error code, the `data` members of section 5.6, and why."""

    def __init__(self, code: str, why: str, **data) -> None:
        super().__init__(why)
        self.code = code
        self.data = data


def vdiff_bad_format(why: str):
    raise VdiffRefusal("validation_failed", why, stage="input", reason="bad_format")


def vdiff_bad_path(path: str, why: str):
    raise VdiffRefusal("validation_failed", f"{path!r} {why}", stage="input", reason="bad_path", file=path)


def vdiff_digest(content: bytes) -> str:
    return "sha256:" + hashlib.sha256(content).hexdigest()


def vdiff_utf8_key(path: str) -> bytes:
    return path.encode("utf-8", "surrogatepass")


def vdiff_json_line(text: str, members: tuple) -> dict:
    try:
        value = strict_loads(text.encode("utf-8", "surrogatepass"))
    except StrictJsonError as exc:
        vdiff_bad_format(f"a verification line is not JSON: {exc}")
    if not isinstance(value, dict) or set(value) != set(members):
        vdiff_bad_format(f"a verification line does not have exactly the members {', '.join(members)}")
    for member in value.values():
        # An escaped unpaired surrogate decodes to no Unicode scalar value: no UTF-8 text holds it (step 1).
        if isinstance(member, str) and VDIFF_SURROGATE.search(member):
            vdiff_bad_format("a verification line holds an unpaired surrogate escape")
    return value


def vdiff_side(entry: dict, digest: str, mode: str):
    value, kind = entry[digest], entry[mode]
    if value is None and kind is None:
        return None
    if not isinstance(value, str) or not VDIFF_DIGEST.fullmatch(value) or not isinstance(kind, str) \
            or kind not in VDIFF_MODES:
        vdiff_bad_format(f"{digest} and {mode} are not a digest and a mode, or both null")
    return value, kind


def vdiff_path_problem(path: str):
    """Why a reins-file path breaks the rules of section 5.6, step 2; None when it does not."""
    if not path:
        return "is empty"
    if path.startswith("/") or (len(path) >= 2 and path[0] in string.ascii_letters and path[1] == ":"):
        return "is absolute"
    if VDIFF_NOT_PATH.search(path):
        return "contains a control character, a line or paragraph separator or a backslash"
    if path[-1] in VDIFF_WHITE_SPACE:
        return "ends with white space"
    for segment in path.split("/"):
        if segment in ("", ".", ".."):
            return "has an empty, `.` or `..` segment"
        if vdiff_git_alias(segment):
            return "has a `.git` segment, or one that NTFS or HFS+ reads as `.git`"
    return None


def vdiff_git_alias(segment: str) -> bool:
    """Whether a segment is `.git` or a name NTFS or HFS+ reads as `.git` (section 5.6, steps 2 and 8): `.git` in
    any ASCII letter case once the code points HFS+ ignores are removed, everything from the first `:` is cut and
    trailing dots and spaces are removed; or `git~` in any ASCII letter case followed by one or more digits."""
    trimmed = VDIFF_HFS_IGNORABLE.sub("", segment).split(":", 1)[0].rstrip(". ")
    if not trimmed.isascii():
        return False
    lowered = trimmed.lower()
    return lowered == ".git" or (len(lowered) > 4 and lowered.startswith("git~")
                                 and all("0" <= c <= "9" for c in lowered[4:]))


def vdiff_base85(line: str) -> bytes:
    if not line or not ("A" <= line[0] <= "Z" or "a" <= line[0] <= "z"):
        vdiff_bad_format("a base85 line does not start with a length character")
    length = ord(line[0]) - ord("A") + 1 if line[0] <= "Z" else ord(line[0]) - ord("a") + 27
    body = line[1:]
    if len(body) != (length + 3) // 4 * 5:
        vdiff_bad_format("a base85 line has the wrong length")
    out = bytearray()
    for at in range(0, len(body), 5):
        value = 0
        for symbol in body[at:at + 5]:
            digit = VDIFF_BASE85.find(symbol)
            if digit < 0:
                vdiff_bad_format("a base85 line has a character outside the alphabet")
            value = value * 85 + digit
        if value > 0xFFFFFFFF:
            vdiff_bad_format("a base85 group is larger than four bytes")
        out += value.to_bytes(4, "big")
    return bytes(out[:length])


def vdiff_adler32(data: bytes) -> int:
    a, b = 1, 0
    for byte in data:
        a = (a + byte) % 65521
        b = (b + a) % 65521
    return (b << 16) | a


def vdiff_inflate_stored(stream: bytes) -> bytes:
    """The content of a zlib stream made of stored blocks only (section 5.6, format rule 4)."""
    if len(stream) < 2:
        vdiff_bad_format("a zlib stream is too short")
    cmf, flg = stream[0], stream[1]
    if cmf & 0x0F != 8 or (cmf * 256 + flg) % 31 or flg & 0x20:
        vdiff_bad_format("a binary literal is not a zlib stream")
    position, out = 2, bytearray()
    while True:
        if position + 5 > len(stream):
            vdiff_bad_format("a zlib stream ends early")
        header = stream[position]
        if (header >> 1) & 3:
            vdiff_bad_format("a binary literal has a compressed block; only stored blocks are allowed")
        length = int.from_bytes(stream[position + 1:position + 3], "little")
        if int.from_bytes(stream[position + 3:position + 5], "little") != length ^ 0xFFFF:
            vdiff_bad_format("a stored block's length and its complement disagree")
        start = position + 5
        if start + length > len(stream):
            vdiff_bad_format("a zlib stream ends early")
        out += stream[start:start + length]
        position = start + length
        if header & 1:
            break
    if position + 4 != len(stream):
        vdiff_bad_format("a zlib stream lacks its checksum or has bytes after it")
    if int.from_bytes(stream[position:], "big") != vdiff_adler32(bytes(out)):
        vdiff_bad_format("a zlib stream's Adler-32 checksum does not match")
    return bytes(out)


class VdiffReader:
    """The lines of a diff's body, read in order."""

    def __init__(self, lines: list, at: int) -> None:
        self.lines, self.at = lines, at

    def peek(self):
        return self.lines[self.at] if self.at < len(self.lines) else None

    def take(self, expected=None) -> str:
        line = self.peek()
        if line is None:
            vdiff_bad_format("the diff ends early")
        if expected is not None and line != expected:
            vdiff_bad_format(f"expected {expected!r}, found {line!r}")
        self.at += 1
        return line

    def literal(self) -> bytes:
        match = VDIFF_LITERAL.fullmatch(self.take())
        if not match:
            vdiff_bad_format("expected a `literal <n>` line")
        size = int(match.group(1))
        if size > VDIFF_MAX_LITERAL:
            vdiff_bad_format("a binary literal is larger than 1 GiB")
        stream = bytearray()
        while (line := self.take()) != "":
            stream += vdiff_base85(line)
        content = vdiff_inflate_stored(bytes(stream))
        if len(content) != size:
            vdiff_bad_format("a binary literal does not hold the number of bytes its header states")
        return content

    def hunks(self) -> list:
        hunks = []
        while (line := self.peek()) is not None and line.startswith("@@ "):
            match = VDIFF_HUNK.fullmatch(self.take())
            if not match:
                vdiff_bad_format(f"a bad hunk header {line!r}")
            old_start, old_count, _, new_count = (int(group) for group in match.groups())
            if old_count and not old_start:
                vdiff_bad_format("a hunk that removes or keeps lines starts at line 0")
            body, old_left, new_left = [], old_count, new_count
            old_end = new_end = False
            while old_left or new_left or self.peek() == VDIFF_NO_NEWLINE:
                text = self.take()
                if text == VDIFF_NO_NEWLINE:
                    if not body:
                        vdiff_bad_format("a no-newline marker without a line before it")
                    tag = body[-1][0]
                    if (tag in " -" and old_end) or (tag in " +" and new_end):
                        vdiff_bad_format("two no-newline markers for one side of a hunk")
                    old_end, new_end = old_end or tag in " -", new_end or tag in " +"
                    continue
                if old_end and text[:1] in " -" or new_end and text[:1] in " +":
                    vdiff_bad_format("a line follows the no-newline marker of its side")
                if text[:1] == " " and old_left and new_left:
                    old_left, new_left = old_left - 1, new_left - 1
                elif text[:1] == "-" and old_left:
                    old_left -= 1
                elif text[:1] == "+" and new_left:
                    new_left -= 1
                else:
                    vdiff_bad_format(f"a hunk line {text!r} that does not fit its header")
                body.append((text[0], text[1:].encode("utf-8", "surrogatepass")))
            hunks.append((old_start, old_count, body, old_end, new_end))
        if not hunks:
            vdiff_bad_format("a text patch without hunks")
        return hunks


def vdiff_split(content: bytes):
    if not content:
        return [], True
    newline = content.endswith(b"\n")
    return (content[:-1] if newline else content).split(b"\n"), newline


def vdiff_join(lines: list, newline: bool) -> bytes:
    if not lines:
        return b""
    return b"\n".join(lines) + (b"\n" if newline else b"")


def vdiff_patch_text(old: bytes, hunks: list) -> bytes:
    """Section 5.6, step 6: hunks at exactly their stated positions, no fuzz, no offset."""
    lines, newline = vdiff_split(old)
    out, done = [], 0
    for old_start, old_count, body, old_end, new_end in hunks:
        start = old_start - 1 if old_count else old_start
        if start < done or start + old_count > len(lines):
            vdiff_bad_format("a hunk overlaps the one before it or lies beyond the end of the file")
        expected = [text for tag, text in body if tag in " -"]
        if lines[start:start + old_count] != expected:
            vdiff_bad_format("a hunk's context or removed lines do not match at its stated position")
        reaches_end = start + old_count == len(lines)
        if old_end and not (reaches_end and old_count):
            vdiff_bad_format("a no-newline marker on a line that is not the last line of the old content")
        if reaches_end and old_count and old_end == newline:
            vdiff_bad_format("a hunk disagrees with the old content about its final line feed")
        if new_end and not reaches_end:
            vdiff_bad_format("a no-newline marker on a line that is not the last line of the new content")
        out += lines[done:start] + [text for tag, text in body if tag in " +"]
        done = start + old_count
        if reaches_end:
            newline = not new_end
    out += lines[done:]
    return vdiff_join(out, newline)


def vdiff_parse(text: str):
    """Steps 1 to 3 of section 5.6: the header lines, the paths and the body. Returns the header and,
    per reins-file line, (path, base side, result side, [sections]); a section is (op, mode, body)."""
    if not text.endswith("\n"):
        vdiff_bad_format("the text does not end with a line feed")
    lines = text[:-1].split("\n")
    if not lines[0].startswith("reins-diff: "):
        vdiff_bad_format("the first line is not a reins-diff line")
    header = vdiff_json_line(lines[0][len("reins-diff: "):], ("version", "base_revision", "revision"))
    if type(header["version"]) is not int or header["version"] != 1:
        vdiff_bad_format("the reins-diff version is not 1")
    if not all(isinstance(header[key], str) and re.fullmatch("[!-~]{1,200}", header[key])
               for key in ("base_revision", "revision")):
        vdiff_bad_format("base_revision and revision are not revision identifiers")
    files, at = [], 1
    while at < len(lines) and lines[at].startswith("reins-file: "):
        entry = vdiff_json_line(lines[at][len("reins-file: "):], ("path", "base", "result", "base_mode", "result_mode"))
        if not isinstance(entry["path"], str):
            vdiff_bad_format("a reins-file path is not a string")
        base, result = vdiff_side(entry, "base", "base_mode"), vdiff_side(entry, "result", "result_mode")
        if base is None and result is None:
            vdiff_bad_format("a reins-file line with neither a base nor a result")
        if base == result:
            vdiff_bad_format("a reins-file line that changes nothing")
        if files and vdiff_utf8_key(files[-1][0]) >= vdiff_utf8_key(entry["path"]):
            vdiff_bad_format("the reins-file paths are not in strictly increasing byte order")
        files.append((entry["path"], base, result))
        at += 1
    if not files:
        vdiff_bad_format("no reins-file line")
    if at >= len(lines) or lines[at] != "":
        vdiff_bad_format("the reins-file lines are not followed by one empty line")
    for path, _, _ in files:                                            # step 2
        problem = vdiff_path_problem(path)
        if problem:
            vdiff_bad_path(path, problem)
    reader, parsed = VdiffReader(lines, at + 1), []                     # step 3
    for path, base, result in files:
        if base is None:
            plan = [("create", result[1], result[0] != VDIFF_EMPTY)]
        elif result is None:
            plan = [("delete", base[1], base[0] != VDIFF_EMPTY)]
        elif (base[1] == "120000") != (result[1] == "120000"):
            plan = [("delete", base[1], base[0] != VDIFF_EMPTY), ("create", result[1], result[0] != VDIFF_EMPTY)]
        else:
            plan = [("modify", (base[1], result[1]), base[0] != result[0])]
        sections = []
        for op, mode, changes in plan:
            reader.take(f"diff --git a/{path} b/{path}")
            if op == "create":
                reader.take(f"new file mode {mode}")
            elif op == "delete":
                reader.take(f"deleted file mode {mode}")
            elif mode[0] != mode[1]:
                reader.take(f"old mode {mode[0]}")
                reader.take(f"new mode {mode[1]}")
            body, line = None, reader.peek()
            if line is not None and line.startswith("--- "):
                reader.take("--- /dev/null" if op == "create" else f"--- a/{path}")
                reader.take("+++ /dev/null" if op == "delete" else f"+++ b/{path}")
                body = ("text", reader.hunks())
            elif line is not None and line.startswith("index "):
                match = VDIFF_INDEX.fullmatch(reader.take())
                same = mode[0] if op == "modify" and mode[0] == mode[1] else None
                if not match or match.group(3) != same:
                    vdiff_bad_format(f"a bad index line for {path!r}")
                reader.take("GIT binary patch")
                body = ("binary", reader.literal(), reader.literal())
            if changes != (body is not None):
                vdiff_bad_format(f"the section of {path!r} {'lacks' if changes else 'has'} a content part")
            sections.append((op, mode, body))
        parsed.append((path, base, result, sections))
    if reader.peek() is not None:
        vdiff_bad_format("the body has lines after the last section, or a section of a path no reins-file line lists")
    return header, parsed


def vdiff_state(node):
    return None if node is None else (vdiff_digest(node[1]), VDIFF_MODE_OF[node[0]])


def vdiff_apply_sections(node, sections):
    """Step 6: the new state of one path, from its old state (already checked against its base)."""
    for op, mode, body in sections:
        old = b"" if node is None else node[1]
        if body is None:
            new = old
        elif body[0] == "text":
            new = vdiff_patch_text(old, body[1])
        else:
            if body[2] != old:
                vdiff_bad_format("a reverse binary literal is not the content before")
            new = body[1]
        if op == "delete":
            if new:
                vdiff_bad_format("a deletion leaves content behind")
            node = None
        else:
            node = (VDIFF_MODES[mode if op == "create" else mode[1]], new)
    return node


def vdiff_link_problem(path: str, target: bytes):
    """Step 8: why the target of a link the diff writes leaves the directory or names `.git`."""
    try:
        text = target.decode("utf-8")
    except UnicodeDecodeError:
        return "would become a link whose target is not UTF-8"
    if "\x00" in text:
        return "would become a link whose target contains a NUL byte"
    if not text or text.startswith("/"):
        return "would become a link with an empty or absolute target"
    resolved = path.split("/")[:-1]
    for segment in text.split("/"):
        if segment in ("", "."):
            continue
        if segment == "..":
            if not resolved:
                return "would become a link that leads outside the directory"
            resolved.pop()
            continue
        if vdiff_git_alias(segment):
            return "would become a link into .git"
        resolved.append(segment)
    return None


def vdiff_apply(text: str, tree: dict) -> dict:
    """Section 5.6: the tree after applying `text` to `tree`, or a VdiffRefusal."""
    if text == "":
        return dict(tree)
    header, parsed = vdiff_parse(text)
    current = {}
    for path, _, _, _ in parsed:                                        # step 4
        parts = path.split("/")
        for depth in range(1, len(parts)):
            if "/".join(parts[:depth]) in tree:
                vdiff_bad_path(path, "lies beneath a file or a link")
        if any(other.startswith(path + "/") for other in tree):
            vdiff_bad_path(path, "is a directory")
        current[path] = tree.get(path)
    stale = [path for path, base, _, _ in parsed if vdiff_state(current[path]) != base]  # step 5
    if stale:
        raise VdiffRefusal("stale_revision", "the base differs", paths=stale, expected=header["base_revision"])
    new = {path: vdiff_apply_sections(current[path], sections) for path, _, _, sections in parsed}  # step 6
    for path, _, result, _ in parsed:                                   # step 7
        if vdiff_state(new[path]) != result:
            raise VdiffRefusal("validation_failed", f"{path!r} does not get its result digest",
                               stage="input", reason="digest_mismatch", file=path)
    after = dict(tree)
    for path, node in new.items():
        if node is None:
            after.pop(path, None)
        else:
            after[path] = node
    for path, node in new.items():                                      # step 8
        if node is None:
            continue
        parts = path.split("/")
        for depth in range(1, len(parts)):
            if "/".join(parts[:depth]) in after:
                vdiff_bad_path(path, "lies beneath a file or a link of the result")
        if node[0] == "link":
            problem = vdiff_link_problem(path, node[1])
            if problem:
                vdiff_bad_path(path, problem)
    return after


def vdiff_tree(where: str, value, problems: Problems):
    """A fixture's tree as {path: (kind, bytes)}, or None after reporting a problem."""
    if not isinstance(value, dict):
        problems.add(where, "is not an object")
        return None
    tree = {}
    for path, entry in value.items():
        kind = entry.get("kind") if isinstance(entry, dict) else None
        allowed = {"kind", "target"} if kind == "link" else {"kind", "content", "content_base64"}
        if kind not in ("file", "exec", "link") or not set(entry) <= allowed or len(entry) != 2 \
                or vdiff_path_problem(path):
            problems.add(where, f"the entry {path!r} is not a file, an executable file or a link at a valid path")
            return None
        if kind == "link":
            if not isinstance(entry["target"], str) or not entry["target"]:
                problems.add(where, f"the link {path!r} has no target")
                return None
            content = entry["target"].encode("utf-8")
        elif "content" in entry:
            if not isinstance(entry["content"], str):
                problems.add(where, f"the content of {path!r} is not a string")
                return None
            content = entry["content"].encode("utf-8", "surrogatepass")
        else:
            try:
                content = base64.b64decode(entry["content_base64"], validate=True)
            except (ValueError, TypeError):
                problems.add(where, f"the content_base64 of {path!r} is not base64")
                return None
        tree[path] = (kind, content)
    for path in tree:
        parts = path.split("/")
        if any("/".join(parts[:depth]) in tree for depth in range(1, len(parts))):
            problems.add(where, f"{path!r} lies beneath another entry of the tree")
            return None
    return tree


def vdiff_expectation(document) -> tuple:
    """(expect, reason) of the MANIFEST entry of a vdiff fixture, from its `expect` member."""
    expect = document.get("expect") if isinstance(document, dict) else None
    if isinstance(expect, dict) and isinstance(expect.get("error"), dict):
        error = expect["error"]
        data = error.get("data") if isinstance(error.get("data"), dict) else {}
        return error.get("code"), data.get("reason")
    return "applies", None


def disk_vdiff() -> dict[str, dict]:
    entries = {}
    for path in sorted(VDIFF_DIR.glob("*")) if VDIFF_DIR.is_dir() else []:
        raw = path.read_bytes()
        try:
            expect, reason = vdiff_expectation(strict_loads(raw))
        except StrictJsonError:
            expect, reason = None, None
        entry = {"expect": expect}
        if reason is not None:
            entry["reason"] = reason
        entry["sha256"] = hashlib.sha256(raw).hexdigest()
        entries[rel(path)] = entry
    return entries


def check_vdiff_fixture(key: str, document, problems: Problems) -> bool:
    if not isinstance(document, dict) or not {"description", "diff", "before", "expect"} <= set(document) \
            or not set(document) <= VDIFF_FIXTURE_MEMBERS:
        problems.add(key, f"does not have exactly the members {sorted(VDIFF_FIXTURE_MEMBERS)} (produced optional)")
        return False
    if not isinstance(document["description"], str) or not document["description"].strip():
        problems.add(key, "has no description")
    if not isinstance(document["diff"], str):
        problems.add(key, "diff is not a string")
        return False
    before = vdiff_tree(f"{key} before", document["before"], problems)
    expect = document["expect"]
    if before is None:
        return False
    if not isinstance(expect, dict) or len(expect) != 1 or not {"after", "error"} & set(expect):
        problems.add(key, "expect is not {\"after\": tree} or {\"error\": {code, data}}")
        return False
    try:
        outcome, refusal = vdiff_apply(document["diff"], before), None
    except VdiffRefusal as exc:
        outcome, refusal = None, exc
    if "after" in expect:
        after = vdiff_tree(f"{key} expect.after", expect["after"], problems)
        if refusal is not None:
            problems.add(key, f"expected to apply, but section 5.6 refuses it: {refusal.code} {refusal.data} ({refusal})")
        elif after is not None and outcome != after:
            problems.add(key, "applying the diff does not give expect.after")
        if document.get("produced", True) is not True:
            problems.add(key, "produced is present but not true")
        return True
    error = expect["error"]
    if not isinstance(error, dict) or set(error) - {"code", "data"} or "code" not in error \
            or not isinstance(error.get("data", {}), dict):
        problems.add(key, "expect.error is not {code, data}")
        return False
    if "produced" in document:
        problems.add(key, "a fixture that fails is not produced")
    data = error.get("data", {})
    if error["code"] == "validation_failed" and data.get("reason") not in VDIFF_REASONS:
        problems.add(key, f"data.reason is not one of {', '.join(VDIFF_REASONS)}")
    if refusal is None:
        problems.add(key, f"expected {error['code']}, but section 5.6 applies the diff")
        return False
    got = {"code": refusal.code, "data": refusal.data}
    if refusal.code != error["code"] or any(refusal.data.get(member) != value for member, value in data.items()):
        problems.add(key, f"expected {error}, but section 5.6 gives {got} ({refusal})")
    elif set(refusal.data) - set(data):
        problems.add(key, f"expect.error.data lacks members section 5.6 gives: {sorted(set(refusal.data) - set(data))}")
    return True


def check_vdiff(manifest: dict, problems: Problems) -> int:
    """Check 16: every verified-diff fixture under fixtures/vdiff (README.md, section 5.6)."""
    listed = manifest.get("vdiff", {})
    on_disk = disk_vdiff()
    for key in sorted(set(listed) ^ set(on_disk)):
        problems.add(key, "is listed in MANIFEST.json but missing on disk" if key in listed
                     else "is on disk but not listed in MANIFEST.json (member vdiff)")
    seen_reasons, seen_codes, played = set(), set(), 0
    for key in sorted(set(listed) & set(on_disk)):
        path = PROTOCOL / key
        if path.suffix != ".json" or not FIXTURE_NAME.fullmatch(path.stem):
            problems.add(key, "a vdiff fixture is named <lower-case-name>.json")
            continue
        if listed[key] != on_disk[key]:
            problems.add(key, f"its MANIFEST entry {listed[key]} does not match the file ({on_disk[key]})")
        try:
            document = strict_loads(path.read_bytes())
        except StrictJsonError as exc:
            problems.add(key, f"is not strict JSON: {exc}")
            continue
        if check_vdiff_fixture(key, document, problems):
            played += 1
            expect, reason = vdiff_expectation(document)
            seen_codes.add(expect)
            if reason:
                seen_reasons.add(reason)
    for needed in ("applies", "stale_revision", "validation_failed"):
        if listed and needed not in seen_codes:
            problems.add(rel(VDIFF_DIR), f"no fixture expects {needed}")
    for reason in ("bad_format", "bad_path", "digest_mismatch"):
        if listed and reason not in seen_reasons:
            problems.add(rel(VDIFF_DIR), f"no fixture expects validation_failed with reason {reason}")
    return played


# --------------------------------------------------------------------------- artifact puts (sections 7.10, 8.16)

PUT_PAIRS = (
    ("adapter", "WorkerPutArtifactRequest", "WorkerPutArtifactReply"),
    ("host", "PutArtifactRequest", "PutArtifactReply"),
)


def put_content(params) -> bytes | None:
    """The bytes an ArtifactPut (or put_artifact params) stores, or None when it cannot be decoded."""
    if not isinstance(params, dict) or not isinstance(params.get("content"), str):
        return None
    if params.get("encoding", "utf8") == "base64":
        try:
            return base64.b64decode(params["content"], validate=True)
        except ValueError:
            return None
    return params["content"].encode("utf-8")


def check_put_answer(key: str, content: bytes, answer, problems: Problems, by_ref: dict) -> None:
    """One ArtifactRef answering a put of `content`."""
    if not isinstance(answer, dict):
        return
    if answer.get("bytes") != len(content):
        problems.add(key, f"answers a put of {len(content)} bytes with bytes {answer.get('bytes')}")
    digest = "sha256:" + hashlib.sha256(content).hexdigest()
    if "digest" in answer and answer["digest"] != digest:
        problems.add(key, f"answers a put with digest {answer['digest']}, but the content's is {digest}")
    if isinstance(answer.get("ref"), str):
        by_ref.setdefault(answer["ref"], (key, len(content), digest))


def check_artifact_puts(manifest: dict, problems: Problems) -> int:
    """Check 17: put replies report the size (and digest) of what their request put."""
    listed = manifest.get("fixtures", {})
    by_ref: dict[str, tuple] = {}
    checked = 0
    unpaired = []
    for schema, request_name, reply_name in PUT_PAIRS:
        requests = {}
        for path in sorted((FIXTURE_DIR / "valid" / schema / request_name).glob("*.json")):
            try:
                document = strict_loads(path.read_bytes())
            except StrictJsonError:
                continue  # check 4 reports it
            content = put_content(document.get("params"))
            if content is not None and document.get("id") is not None:
                requests[document["id"]] = content
        for path in sorted((FIXTURE_DIR / "valid" / schema / reply_name).glob("*.json")):
            key = rel(path)
            if key not in listed:
                continue  # check 3 reports it
            try:
                document = strict_loads(path.read_bytes())
            except StrictJsonError:
                continue
            answer = document.get("result")
            if document.get("id") in requests:
                check_put_answer(key, requests[document["id"]], answer, problems, by_ref)
                checked += 1
            else:
                unpaired.append((key, answer))
    for path in sorted((HTTP_DIR / "artifact_put").glob("*.json")) if (HTTP_DIR / "artifact_put").exists() else []:
        try:
            document = strict_loads(path.read_bytes())
        except StrictJsonError:
            continue  # check 14 reports it
        response = document.get("response", {}) if isinstance(document, dict) else {}
        if not isinstance(response, dict) or response.get("status") != 200:
            continue
        content = put_content(document.get("request", {}).get("body"))
        if content is None:
            problems.add(rel(path), "a 200 response to an artifact_put whose body puts no readable content")
            continue
        check_put_answer(rel(path), content, response.get("body"), problems, by_ref)
        checked += 1
    for key, answer in unpaired:
        if not isinstance(answer, dict) or answer.get("ref") not in by_ref:
            continue
        first, size, digest = by_ref[answer["ref"]]
        if answer.get("bytes") != size:
            problems.add(key, f"names the ref {answer['ref']} of {first} ({size} bytes) with bytes {answer.get('bytes')}")
        if "digest" in answer and answer["digest"] != digest:
            problems.add(key, f"names the ref {answer['ref']} of {first} with another digest")
        checked += 1
    return checked


#: Chunks of revision 1.0 whose sizes are illustrative (README.md, section 14): valid fixtures never change.
READ_ILLUSTRATIVE = frozenset({
    "fixtures/valid/host/ArtifactReply/middle-of-large-log.json",
    "fixtures/valid/host/ArtifactReply/unicode-chunk.json",
    "fixtures/valid/host/ArtifactReply/whole-diff.json",
    "fixtures/http/artifact/chunk.json",
})


def check_read_chunk(key: str, chunk, problems: Problems) -> bool:
    """One chunk of an artifact read (an `ArtifactResult`); True when it is consistent."""
    if not isinstance(chunk, dict) or not isinstance(chunk.get("artifact"), dict):
        return True  # the schema checks report it
    content, encoding = chunk.get("content"), chunk.get("encoding")
    offset, after, size = chunk.get("offset"), chunk.get("next"), chunk["artifact"].get("bytes")
    if not isinstance(content, str) or not all(isinstance(n, int) for n in (offset, after, size)):
        return True
    try:
        length = len(base64.b64decode(content, validate=True)) if encoding == "base64" else len(content.encode("utf-8"))
    except (binascii.Error, ValueError, UnicodeEncodeError):
        problems.add(key, "the content of the chunk cannot be decoded as its encoding says")
        return False
    consistent = True
    if length != after - offset:
        problems.add(key, f"the chunk holds {length} bytes, but next - offset is {after - offset}")
        consistent = False
    if after > size:
        problems.add(key, f"next {after} is past the artifact's {size} bytes")
        consistent = False
    if chunk.get("eof") != (after == size):
        problems.add(key, f"eof is {chunk.get('eof')} with next {after} and the artifact's {size} bytes")
        consistent = False
    return consistent


def check_artifact_reads(manifest: dict, problems: Problems) -> int:
    """Check 17, reads: every chunk a valid reply or an HTTP 200 response holds is consistent."""
    listed = manifest.get("fixtures", {})
    chunks: list[tuple[str, object]] = []
    for schema, name in (("host", "ArtifactReply"), ("adapter", "WorkerArtifactReply")):
        for path in sorted((FIXTURE_DIR / "valid" / schema / name).glob("*.json")):
            if rel(path) not in listed:
                continue  # check 3 reports it
            try:
                chunks.append((rel(path), strict_loads(path.read_bytes()).get("result")))
            except StrictJsonError:
                continue  # check 4 reports it
    for operation in ("artifact", "artifact_read"):
        folder = HTTP_DIR / operation
        for path in sorted(folder.glob("*.json")) if folder.exists() else []:
            try:
                document = strict_loads(path.read_bytes())
            except StrictJsonError:
                continue  # check 14 reports it
            response = document.get("response", {}) if isinstance(document, dict) else {}
            if isinstance(response, dict) and response.get("status") == 200:
                chunks.append((rel(path), response.get("body")))
    checked = 0
    for key, chunk in chunks:
        if key in READ_ILLUSTRATIVE:
            scratch = Problems()
            if check_read_chunk(key, chunk, scratch):
                problems.add(key, "is consistent now: remove it from READ_ILLUSTRATIVE")
            continue
        check_read_chunk(key, chunk, problems)
        checked += 1
    for key in sorted(READ_ILLUSTRATIVE - {key for key, _ in chunks}):
        problems.add(key, "is named in READ_ILLUSTRATIVE but is not an artifact read fixture")
    return checked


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

    binding, openapi_referenced = load_openapi(schemas, registry, problems)
    referenced |= openapi_referenced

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
    operations, http_fixtures = check_http_binding(manifest, schemas, registry, binding, problems)
    journal, journal_digests = check_journal(manifest, registry, problems)
    vdiffs = check_vdiff(manifest, problems)
    puts = check_artifact_puts(manifest, problems)
    reads = check_artifact_reads(manifest, problems)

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
        f"{exchanges} exchanges, {quoted} examples and {tables} member tables in README.md, {digests} argument digests, "
        f"{operations} operations in openapi.yaml, {http_fixtures} HTTP fixtures, "
        f"{journal} journal conversations, {journal_digests} journal digest cases, {vdiffs} verified diffs, "
        f"{puts} artifact put answers and {reads} artifact read chunks"
    )
    if problems:
        return report(problems, summary)
    print(f"OK: {summary}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
