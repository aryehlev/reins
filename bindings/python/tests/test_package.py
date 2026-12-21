"""The sdist and the wheel hold the package, its schemas, its metadata and the licence text, and nothing else: no tests (they
import helpers, workers and fixtures of the repository, so they cannot run from an unpacked sdist), no caches,
no stray files of the working tree. The README works outside the repository.

Building needs the `build` package and setuptools 77 or later in this interpreter (it builds without isolation, so
nothing is downloaded); that test skips otherwise.
"""

from __future__ import annotations

import re
import shutil
import subprocess
import sys
import tarfile
import zipfile
from pathlib import Path

import pytest

PACKAGE = Path(__file__).resolve().parent.parent


def setuptools_version() -> tuple[int, ...]:
    try:
        import setuptools
    except ImportError:
        return (0,)
    return tuple(int(part) for part in re.findall(r"\d+", setuptools.__version__)[:2])


def test_the_readme_links_to_the_repository_with_absolute_links():
    """The package page on PyPI has no repository around it, so a relative link leads nowhere there."""
    links = re.findall(r"\]\(([^)\s]+)\)", (PACKAGE / "README.md").read_text(encoding="utf-8"))
    assert links
    assert [link for link in links if not link.startswith(("https://", "#"))] == []


def test_the_sdist_and_the_wheel_hold_the_package_and_nothing_else(tmp_path):
    pytest.importorskip("build")
    if setuptools_version() < (77,):
        pytest.skip("needs setuptools 77 or later (PEP 639 licence expressions)")
    tree = tmp_path / "tree"
    shutil.copytree(PACKAGE, tree, ignore=shutil.ignore_patterns(".pytest_cache", "build", "dist", "*.egg-info"))
    # What a working tree also holds: caches, and a file nobody meant to ship.
    (tree / "src" / "reins" / "__pycache__").mkdir(exist_ok=True)
    (tree / "src" / "reins" / "__pycache__" / "planted.cpython-312.pyc").write_bytes(b"\0")
    (tree / "tests" / "__pycache__").mkdir(exist_ok=True)
    (tree / "tests" / "__pycache__" / "planted.cpython-312.pyc").write_bytes(b"\0")
    out = tmp_path / "out"
    built = subprocess.run([sys.executable, "-m", "build", "--no-isolation", "--outdir", str(out), str(tree)],
                           capture_output=True, text=True, timeout=300)
    assert built.returncode == 0, built.stdout + built.stderr

    modules = sorted(p.name for p in (PACKAGE / "src" / "reins").glob("*.py"))
    schemas = sorted(p.name for p in (PACKAGE / "src" / "reins" / "schema").glob("*.schema.json"))
    package_files = [f"reins/{m}" for m in modules] + ["reins/py.typed"] + [f"reins/schema/{s}" for s in schemas]

    (sdist,) = out.glob("reins-*.tar.gz")
    with tarfile.open(sdist) as archive:
        names = [m.name.split("/", 1)[1] for m in archive.getmembers() if m.isfile()]
    files = names
    metadata = {"PKG-INFO", "pyproject.toml", "README.md", "LICENSE", "setup.cfg", "MANIFEST.in"}
    extra = [n for n in files if n not in metadata and n.removeprefix("src/") not in package_files
             and not n.startswith("src/reins.egg-info/")]
    assert extra == [], f"the sdist holds more than the package: {extra}"
    assert all(f"src/{f}" in names for f in package_files)
    assert "LICENSE" in names, "the sdist carries the licence text"

    (wheel,) = out.glob("reins-*.whl")
    with zipfile.ZipFile(wheel) as archive:
        names = archive.namelist()
    extra = [n for n in names if n not in package_files and not n.startswith("reins-0.1.0.dist-info/")]
    assert extra == [], f"the wheel holds more than the package: {extra}"
    assert all(f in names for f in package_files)
    with zipfile.ZipFile(wheel) as archive:
        assert archive.read("reins-0.1.0.dist-info/licenses/LICENSE") == (PACKAGE / "LICENSE").read_bytes()
        assert "License-Expression: Apache-2.0" in archive.read("reins-0.1.0.dist-info/METADATA").decode()
