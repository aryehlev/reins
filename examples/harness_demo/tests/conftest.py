"""Fixtures: the protocol schemas, loaded from the repository and never from the network."""

from __future__ import annotations

import json

import pytest

from .support import PROTOCOL

ID_BASE = "https://github.com/aryehlev/reins/protocol/v1/schema/"


@pytest.fixture(scope="session")
def schema_problems():
    """`schema_problems("controller#DecideReplyBase", value)` lists what the schema rejects.

    The first part names a file under `protocol/schema`, the second a definition in it. An
    empty list means the value is valid. `jsonschema` is needed by the tests only.
    """
    jsonschema = pytest.importorskip("jsonschema", reason="jsonschema is needed to check messages against protocol/schema")
    referencing = pytest.importorskip("referencing", reason="referencing (installed with jsonschema) is needed")
    directory = PROTOCOL / "schema"
    if not directory.is_dir():
        pytest.skip(f"{directory} is missing: the schemas live in the repository, next to examples/")
    resources = []
    for path in sorted(directory.glob("*.schema.json")):
        contents = json.loads(path.read_text(encoding="utf-8"))
        resources.append((contents["$id"], referencing.Resource.from_contents(contents)))
    registry = referencing.Registry().with_resources(resources)
    validators: dict[str, object] = {}

    def problems(reference: str, value) -> list[str]:
        if reference not in validators:
            name, definition = reference.split("#")
            target = {"$ref": f"{ID_BASE}{name}.schema.json#/$defs/{definition}"}
            validators[reference] = jsonschema.Draft202012Validator(target, registry=registry)
        errors = validators[reference].iter_errors(value)
        return [f"/{'/'.join(str(part) for part in error.absolute_path)}: {error.message}" for error in errors]

    return problems
