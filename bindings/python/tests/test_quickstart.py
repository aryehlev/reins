"""The README's promises: the example it tells a newcomer to run works, prints what the README shows, and the code
in the README is the code of the example and of a tested script."""

from __future__ import annotations

import os
import re
import shutil
import subprocess
import sys
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parents[3]
README = ROOT / "README.md"
QUICKSTART = ROOT / "examples" / "quickstart" / "quickstart.py"


def function(path: Path, name: str) -> str:
    """The source of the top-level async function ``name``, without the blank lines after it."""
    found = re.search(rf"^async def {name}\(.*?(?=^\S|\Z)", path.read_text(encoding="utf-8"), re.M | re.S)
    assert found, f"{name} in {path}"
    return found.group().rstrip()


def without_times(text: str) -> list[str]:
    return re.sub(r"in \d+\.\d s", "in N s", text).splitlines()


def test_the_quickstart_repairs_the_project_and_prints_what_the_readme_shows(runtime: str) -> None:
    if shutil.which("cargo") is None:
        pytest.skip("the example's check is `cargo test`")
    done = subprocess.run(
        [sys.executable, str(QUICKSTART)], env={**os.environ, "REINS_RUNTIME": runtime},
        capture_output=True, text=True, timeout=240,
    )
    assert done.returncode == 0, done.stderr
    shown = re.search(r"^```text\n(check:.*?)^```", README.read_text(encoding="utf-8"), re.M | re.S)
    assert shown, "the README shows the output"
    expected = without_times(shown.group(1))
    printed = without_times(done.stdout)
    assert printed[: len(expected)] == expected
    assert "    a + b" in printed and "    a - b" not in printed, "the diff was applied to the project"


def test_the_code_in_the_readme_is_tested_code() -> None:
    readme = README.read_text(encoding="utf-8")
    assert function(QUICKSTART, "fix_tests") in readme
    assert function(Path(__file__).with_name("test_script.py"), "port_package") in readme


def test_the_links_in_the_readme_lead_somewhere() -> None:
    links = re.findall(r"\]\(([^)#]+)(?:#([^)]*))?\)", README.read_text(encoding="utf-8"))
    assert any(anchor for _, anchor in links)
    for path, anchor in links:
        if "://" in path:
            continue
        assert (ROOT / path).exists(), path
        if anchor:
            headings = re.findall(r"^#+ (.+)$", (ROOT / path).read_text(encoding="utf-8"), re.M)
            slugs = [re.sub(r"[^\w\- ]", "", heading.lower()).replace(" ", "-") for heading in headings]
            assert anchor in slugs, f"{path}#{anchor}"
