"""The verified-diff applier against the protocol's fixtures (specification section 5.6): every fixture of
``protocol/fixtures/vdiff`` that ``MANIFEST.json`` lists is materialized in a directory, parsed and applied,
and the directory must hold exactly the expected tree, or the error must have the expected code and
``data`` members and the directory must be unchanged. The Python port of
``bindings/go/vdiff_fixtures_test.go``."""

from __future__ import annotations

import base64
import hashlib
import json
import os
import re
import stat
from pathlib import Path
from typing import Any

import pytest

import reins
from reins.vdiff import MODE_FILE, MODE_LINK, VerifiedDiff

from conftest import PROTOCOL

VDIFF = PROTOCOL / "fixtures" / "vdiff"


def manifest_vdiff() -> dict[str, dict[str, str]]:
    manifest = json.loads((PROTOCOL / "fixtures" / "MANIFEST.json").read_text(encoding="utf-8"))
    assert manifest.get("vdiff"), "MANIFEST.json has no member vdiff"
    return manifest["vdiff"]


def node(entry: dict[str, Any]) -> tuple[str, bytes]:
    """A fixture's tree entry as (kind, bytes)."""
    if entry["kind"] == "link":
        return ("link", entry["target"].encode("utf-8"))
    if "content" in entry:
        return (entry["kind"], entry["content"].encode("utf-8"))
    return (entry["kind"], base64.b64decode(entry["content_base64"], validate=True))


def tree_of(entries: dict[str, Any]) -> dict[str, tuple[str, bytes]]:
    return {path: node(entry) for path, entry in entries.items()}


def needs_posix(fixture: dict[str, Any]) -> bool:
    """Whether the fixture has a symbolic link or an executable file, in its trees or in its diff. The applier
    refuses links on Windows, which has no executable mode either."""
    trees = (fixture["before"], fixture["expect"].get("after", {}))
    return any(entry["kind"] != "file" for tree in trees for entry in tree.values()) or bool(
        re.search(r'"(?:base|result)_mode":"(?:100755|120000)"', fixture["diff"])
    )


def write_tree(root: Path, tree: dict[str, tuple[str, bytes]]) -> None:
    for path, (kind, content) in tree.items():
        full = root.joinpath(*path.split("/"))
        full.parent.mkdir(parents=True, exist_ok=True)
        if kind == "link":
            os.symlink(content.decode("utf-8"), full)
        else:
            full.write_bytes(content)
            os.chmod(full, 0o755 if kind == "exec" else 0o644)


def read_tree(root: Path) -> dict[str, tuple[str, bytes]]:
    """Every file and link under root (directories are implied by paths)."""
    tree: dict[str, tuple[str, bytes]] = {}
    for directory, dirs, files in os.walk(root):
        for name in sorted(files + [d for d in dirs if os.path.islink(os.path.join(directory, d))]):
            full = os.path.join(directory, name)
            relative = os.path.relpath(full, root).replace(os.sep, "/")
            info = os.lstat(full)
            if stat.S_ISLNK(info.st_mode):
                tree[relative] = ("link", os.readlink(os.fsencode(full)))
            elif stat.S_ISREG(info.st_mode):
                tree[relative] = ("exec" if info.st_mode & 0o100 else "file", Path(full).read_bytes())
            else:
                tree[relative] = ("other", oct(info.st_mode).encode())
    return tree


def check_error(error: BaseException | None, code: str, data: dict[str, Any]) -> None:
    assert isinstance(error, reins.Error), f"got {error!r}, want {code} with {data}"
    assert error.code == code and error.message, f"got {error!r}, want {code} with {data}"
    for key, want in data.items():
        assert error.data is not None and error.data.get(key) == want, f"{error.message}: data.{key} is not {want!r} ({error.data})"


def fixtures() -> list[str]:
    return sorted(manifest_vdiff())


def test_the_manifest_lists_every_fixture() -> None:
    listed = sorted(f"fixtures/vdiff/{p.name}" for p in VDIFF.glob("*.json"))
    assert listed == fixtures()
    expects = {entry["expect"] for entry in manifest_vdiff().values()}
    assert "applies" in expects and len(expects) > 1, expects


@pytest.mark.parametrize("key", fixtures(), ids=lambda key: Path(key).stem)
def test_vdiff_fixture(key: str, tmp_path: Path) -> None:
    entry = manifest_vdiff()[key]
    raw = (PROTOCOL / key).read_bytes()
    assert hashlib.sha256(raw).hexdigest() == entry["sha256"], f"the digest of {key} is not the one MANIFEST.json lists"
    fixture = json.loads(raw)
    if os.name == "nt" and needs_posix(fixture):
        pytest.skip("a symbolic link or an executable file, which Windows does not have")
    before = tree_of(fixture["before"])
    root = tmp_path / "root"
    root.mkdir()
    write_tree(root, before)
    assert read_tree(root) == before, "the before tree was not materialized exactly"
    expected_error = fixture["expect"].get("error")
    error: BaseException | None = None
    diff = None
    try:
        diff = VerifiedDiff.parse(fixture["diff"])
        try:
            diff.check(root)
            checked = None
        except reins.Error as exc:
            checked = exc
        assert (checked is None) == (expected_error is None), f"check gives {checked!r}, the fixture expects {expected_error}"
        diff.apply_to(root)
    except reins.Error as exc:
        error = exc
    got = read_tree(root)
    if expected_error is not None:
        assert entry["expect"] == expected_error["code"], f"MANIFEST.json says {entry}"
        check_error(error, expected_error["code"], expected_error["data"])
        if entry.get("reason"):
            assert error.data is not None and error.data.get("reason") == entry["reason"], f"MANIFEST.json says {entry}"
        assert got == before, "a refused diff changed the directory"
        return
    assert error is None, f"{error!r}\n{fixture['diff']}"
    assert got == tree_of(fixture["expect"]["after"])
    # Applied once, the diff no longer applies: every path differs from its base.
    assert diff is not None
    if diff.files:
        with pytest.raises(reins.Error) as again:
            diff.apply_to(root)
        check_error(again.value, "stale_revision", {"paths": [f.path for f in diff.files], "expected": diff.base_revision})
        assert read_tree(root) == got, "a second application changed the directory"


def test_parse_exposes_the_file_lines(tmp_path: Path) -> None:
    fixture = json.loads((VDIFF / "file-to-link.json").read_text(encoding="utf-8"))
    diff = reins.parse_verified_diff(fixture["diff"].encode("utf-8"))
    assert diff.base_revision.startswith("rev_") and diff.revision.startswith("rev_") and len(diff.files) == 1
    (file,) = diff.files
    assert file.path == "config" and file.base_mode == MODE_FILE and file.result_mode == MODE_LINK
    assert file.base is not None and file.result == "sha256:" + hashlib.sha256(b"a.txt").hexdigest()
    empty = VerifiedDiff.parse(b"")
    assert empty.files == () and empty.base_revision == ""
    empty.apply_to(tmp_path)
    empty.check(tmp_path)
    with pytest.raises(TypeError):
        VerifiedDiff("rev_a", "rev_b", [])
