"""The parity checker of the reduced migration harness of ``tests/test_exit.py``, served with reins.worker.serve.

It is ``examples/port/parity/parity_worker.py`` made small: the legacy program is a POSIX shell script
(``legacy/slug.sh``) instead of a Go command, and the port is a Python module (``port/slug.py``) instead of a
Rust crate, so nothing is built. Two tools, both reading the workspace of their call only:

* ``capture`` runs the legacy script over every file of ``corpus/`` and returns the baseline: per file its name
  and the script's standard output and exit status.
* ``parity`` runs the port over the same files and compares its output with a baseline, byte for byte. It
  returns evidence ``parity`` and, when something differs, the smallest mismatch (the mismatched input with
  the fewest bytes) as feedback for the editor.

Programs run without a shell of ours (the legacy script is run by ``sh``), with ``LC_ALL=C``, a time limit and
the worker's ``PATH`` only. The runtime starts the worker from a run's ``config.workers``; it imports ``reins``
from this checkout, so the test sets ``PYTHONPATH`` in the worker's ``env``.
"""

from __future__ import annotations

import os
import shutil
import subprocess
import sys
from pathlib import Path
from typing import Any

import reins
from reins import worker

CASE_TIMEOUT = 20

BASELINE = {
    "type": "object",
    "properties": {
        "cases": {
            "type": "array",
            "items": {
                "type": "object",
                "properties": {
                    "name": {"type": "string"},
                    "stdout": {"type": "string"},
                    "exit_code": {"type": "integer"},
                },
                "required": ["name", "stdout", "exit_code"],
            },
        }
    },
    "required": ["cases"],
}


def _root(call: reins.ToolCall) -> Path:
    if call.workspace is None or not call.workspace.root:
        raise reins.Error(reins.Code.TOOL_FAILED, "the call has no workspace directory")
    return Path(call.workspace.root)


def _corpus(root: Path) -> list[Path]:
    corpus = root / "corpus"
    if not corpus.is_dir():
        raise reins.Error(reins.Code.TOOL_FAILED, "the workspace has no corpus/ directory")
    return sorted(path for path in corpus.iterdir() if path.is_file())


def _run(argv: list[str], root: Path, stdin: bytes) -> tuple[str, int]:
    environment = {"PATH": os.environ.get("PATH", "/usr/bin:/bin"), "LC_ALL": "C"}
    try:
        done = subprocess.run(argv, cwd=root, input=stdin, capture_output=True, env=environment, timeout=CASE_TIMEOUT)
    except subprocess.TimeoutExpired:
        return "", -1
    return done.stdout.decode("utf-8", "replace"), done.returncode


@reins.tool(
    "capture",
    description="Runs legacy/slug.sh over every file of corpus/ and returns the baseline.",
    input_schema={"type": "object", "additionalProperties": False},
    effects=[reins.Effect.FS_READ, reins.Effect.EXEC],
    idempotent=True,
)
def capture(call: reins.ToolCall, progress: Any) -> reins.ToolResult:
    root = _root(call)
    shell = shutil.which("sh") or "/bin/sh"
    cases = []
    for path in _corpus(root):
        stdout, code = _run([shell, "legacy/slug.sh"], root, path.read_bytes())
        cases.append({"name": path.name, "stdout": stdout, "exit_code": code})
    progress({"captured": len(cases)})
    return reins.ToolResult({"cases": cases})


@reins.tool(
    "parity",
    description="Runs port/slug.py over corpus/ and compares its output with the baseline.",
    input_schema={
        "type": "object",
        "properties": {"baseline": BASELINE},
        "required": ["baseline"],
        "additionalProperties": False,
    },
    effects=[reins.Effect.FS_READ, reins.Effect.EXEC],
    idempotent=True,
)
def parity(call: reins.ToolCall, progress: Any) -> reins.ToolResult:
    root = _root(call)
    want = {case["name"]: case for case in call.args["baseline"]["cases"]}
    mismatches = []
    for path in _corpus(root):
        data = path.read_bytes()
        stdout, code = _run([sys.executable, "-B", "port/slug.py"], root, data)
        expected = want.get(path.name)
        if expected is None or (stdout, code) != (expected["stdout"], expected["exit_code"]):
            mismatches.append(
                {
                    "name": path.name,
                    "bytes": len(data),
                    "input": data.decode("utf-8", "replace"),
                    "want": None if expected is None else expected["stdout"],
                    "got": stdout,
                }
            )
    progress({"compared": len(want)})
    passed = not mismatches
    smallest = min(mismatches, key=lambda case: (case["bytes"], case["name"])) if mismatches else None
    summary = f"{len(want)} cases match" if passed else f"{len(mismatches)} of {len(want)} cases differ"
    value = {"passed": passed, "summary": summary, "mismatches": len(mismatches), "smallest_mismatch": smallest}
    return reins.ToolResult(value, [reins.Evidence("parity", passed, summary=summary)])


if __name__ == "__main__":
    worker.serve(tools=[capture, parity], name="slug-parity")
