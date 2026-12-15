"""The bundled schemas and the validator."""

from __future__ import annotations

import json
from pathlib import Path

import pytest

from reins import _json, _schema

PROTOCOL = Path(__file__).resolve().parents[3] / "protocol"


def test_bundled_schemas_are_copies_of_the_protocol():
    names = sorted(path.name for path in (PROTOCOL / "schema").glob("*.schema.json"))
    assert names == sorted(_schema.FILES), "protocol/schema and the package list different files"
    for name in _schema.FILES:
        assert _schema.raw(name) == (PROTOCOL / "schema" / name).read_bytes(), (
            f"src/reins/schema/{name} differs from protocol/schema/{name}; run python3 tests/sync_schemas.py"
        )


def _manifest():
    return json.loads((PROTOCOL / "fixtures" / "MANIFEST.json").read_text())


def test_protocol_fixtures():
    manifest = _manifest()
    validator = _schema.default()
    counts = {"valid": 0, "invalid": 0}
    for path, entry in manifest["fixtures"].items():
        content = (PROTOCOL / path).read_bytes()
        definition = _schema.definition(Path(entry["schema"]).name, entry["definition"])
        try:
            validator.check(definition, _json.parse_strict(content))
            error = None
        except (_json.Malformed, _schema.SchemaError) as failure:
            error = failure
        counts[entry["expected"]] += 1
        if entry["expected"] == "valid":
            assert error is None, f"{path} should validate against {definition}: {error}"
        else:
            assert error is not None, f"{path} should be rejected by {definition} ({entry.get('reason')})"
    assert counts["valid"] > 100 and counts["invalid"] > 100, counts
    for path, entry in manifest["malformed"].items():
        content = (PROTOCOL / path).read_bytes()
        if content.endswith(b"\n"):
            content = content[:-1]
        for line in content.split(b"\n"):
            if _json.blank(line):
                continue
            with pytest.raises(_json.Malformed):
                _json.parse_line(line)
    for path, entry in manifest["exchanges"].items():
        lines = (PROTOCOL / path).read_text().rstrip("\n").split("\n")
        assert len(lines) == 2 * entry["pairs"]
        file = Path(entry["schema"]).name
        for index, line in enumerate(lines):
            name = entry["reply"] if index % 2 else entry["request"]
            validator.check(_schema.definition(file, name), _json.parse_line(line.encode()))


def test_issues_point_at_the_member():
    validator = _schema.default()
    value = _json.parse_line(
        b'{"v":1,"id":"h1","op":"start","params":{"task":{"input":{}},"config":{"version":1,'
        b'"controller":{"kind":"builtin","name":"x","worker":"w"}}}}'
    )
    with pytest.raises(_schema.SchemaError) as caught:
        validator.check(_schema.definition("host.schema.json", "StartRequest"), value)
    assert caught.value.path.startswith("/params/config/controller")
    with pytest.raises(_schema.SchemaError) as caught:
        validator.check(_schema.definition("common.schema.json", "Name"), "bad name\n")
    assert "must match" in str(caught.value)
    assert validator.valid(_schema.definition("common.schema.json", "Name"), "good.name-1")
    assert not validator.valid(_schema.definition("common.schema.json", "Name"), "good\n")
