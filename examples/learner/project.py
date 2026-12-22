"""A project that a harness repairs: its files, and its tests."""

import ast
import asyncio
import hashlib
import os
import re
import shutil
import signal
import subprocess
import sys
import tempfile
from pathlib import Path

TEST_SECONDS = 60
# A model wrote the code that the tests run: it gets none of the secrets in the environment.
ENVIRONMENT = ("PATH", "HOME", "LANG", "TMPDIR", "TEMP", "TMP", "SYSTEMROOT")
# What unittest prints when tests ran, and all passed. Its exit status is not enough: it is also 0 when the code under
# test ends the process, when it skips the tests, and in older Pythons when there are none.
PASSED = re.compile(r"^Ran [1-9]\d* tests? in \S+\n\nOK$", re.M)


class Project:
    """A directory <name> with goal.txt, <name>.py and test_<name>.py."""

    def __init__(self, directory: Path):
        self.directory, self.name = directory, directory.name
        self.source, self.tests = f"{self.name}.py", f"test_{self.name}.py"
        self.goal = (directory / "goal.txt").read_text(encoding="utf-8").strip()

    def secrets(self) -> list[str]:
        """What a harness has no reason to contain: the names of its files, functions and classes, and the texts in
        its tests."""
        code, tests = ((self.directory / name).read_text(encoding="utf-8") for name in (self.source, self.tests))
        names = re.findall(r"^(?:async +def|def|class) +(\w+)", code, re.M)  # it need not be valid Python yet
        texts = [node.value for node in ast.walk(ast.parse(tests, self.tests)) if isinstance(node, ast.Constant)]
        return [self.source, self.tests, *names, *(text for text in texts if isinstance(text, str) and len(text) > 5)]


async def run_tests(root: Path) -> tuple[bool, str]:
    """Whether the tests in a directory pass, and what they print."""
    with tempfile.TemporaryFile() as output:
        process = await asyncio.create_subprocess_exec(
            sys.executable, "-B", "-m", "unittest", "--failfast", cwd=root, start_new_session=True,
            env={name: os.environ[name] for name in ENVIRONMENT if name in os.environ},
            stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=output)
        try:
            await asyncio.wait_for(process.wait(), TEST_SECONDS)
        except asyncio.TimeoutError:
            return False, f"the tests took more than {TEST_SECONDS} seconds"
        finally:
            await stop(process)
        output.seek(max(0, output.seek(0, os.SEEK_END) - 8000))
        text = output.read().decode("utf-8", "replace").replace("\r\n", "\n").replace(str(root) + os.sep, "")
    return process.returncode == 0 and bool(PASSED.search(text)), text[-2000:]


async def stop(process: asyncio.subprocess.Process) -> None:
    """End a process and what it started."""
    if os.name != "nt":
        try:
            os.killpg(process.pid, signal.SIGKILL)
        except (ProcessLookupError, PermissionError):
            pass  # all of it has ended
    elif process.returncode is None:
        subprocess.run(["taskkill", "/F", "/T", "/PID", str(process.pid)], capture_output=True)
    await process.wait()


def lines(text: str) -> list[str]:
    """The lines as Python sees them: a carriage return ends one too."""
    return re.split("\r\n|\r|\n", text)


def files(directory: Path) -> list[str]:
    paths = (path.relative_to(directory) for path in directory.rglob("*") if path.is_file())
    return sorted(path.as_posix() for path in paths if "__pycache__" not in path.parts)


def read(directory: Path) -> dict[str, str]:
    return {path: (directory / path).read_text(encoding="utf-8", errors="replace") for path in files(directory)}


def copy(source: Path, target: Path) -> Path:
    for path in files(source):
        (target / path).parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(source / path, target / path)
    return target


def fingerprint(directory: Path) -> str:
    """The same for directories with the same files."""
    digest = hashlib.sha256()
    for path in files(directory):
        content = (directory / path).read_bytes()
        digest.update(f"{path}\0{len(content)}\0".encode() + content)
    return digest.hexdigest()[:16]
