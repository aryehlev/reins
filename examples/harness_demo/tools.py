"""The tool registry of the demo and its one tool, `check_patch`.

A tool is a specification (typed input, typed output, declared side effects) and a native
function. The function receives the validated arguments and the context of one call, the
members of the protocol's `invoke` request: call ID, effect ID, run, deadline and scoped
handles. It returns `{"value": ..., "evidence": [...]}` or raises `ToolError`.

`check_patch` applies a unified diff to a private copy of the bundled `shout.py` and runs
the bundled unit tests against it:

* it writes exactly two files, the patched `shout.py` and the unchanged `test_shout.py`,
  into a fresh temporary directory, and nothing anywhere else;
* it runs the tests in a child process with a scrubbed environment, the temporary
  directory as working directory, a deadline and an output cap;
* it removes the directory before it returns.

The child process is not a sandbox. The patch is model output and runs as code, which is
why the example policy defers every `check_patch` call to the host.
"""

from __future__ import annotations

import json
import os
import signal
import subprocess
import sys
import tempfile
import threading
from dataclasses import dataclass
from pathlib import Path
from typing import Any, Callable

from .errors import DeadlineExceeded, ToolError
from .patching import PatchError, apply_patch, parse_patch
from .wire import is_name

SOURCE_FILE = "shout.py"
TEST_FILE = "test_shout.py"
TEST_MODULE = "test_shout"
OUTPUT_CAP_BYTES = 64 * 1024

# Isolation levels this runtime can provide on any machine (protocol section 10.12).
AVAILABLE_ISOLATION = ("none", "process")


@dataclass(frozen=True)
class ToolCall:
    """Context of one invocation: the members of an `invoke` request besides `args`."""

    id: str
    effect: str
    run: str
    deadline_ms: int
    handles: dict


@dataclass(frozen=True)
class Tool:
    """A tool: its specification and the native function that implements it.

    `paths` tells which workspace-relative paths a call touches, or None when the tool
    cannot tell; policy rules with a `paths` selector and approvals are bound to them.
    """

    spec: dict
    function: Callable[[dict, ToolCall], dict]
    paths: Callable[[dict], list[str] | None] | None = None

    @property
    def name(self) -> str:
        return self.spec["name"]


# --------------------------------------------------------------------------- schema subset

_ANNOTATIONS = ("description", "title", "$schema", "$comment", "default", "examples")
_KEYWORDS = (
    "type",
    "properties",
    "required",
    "additionalProperties",
    "enum",
    "const",
    "minLength",
    "maxLength",
    "minimum",
    "maximum",
    "items",
    "minItems",
    "maxItems",
)
_TYPES = {
    "object": lambda v: isinstance(v, dict),
    "array": lambda v: isinstance(v, list),
    "string": lambda v: isinstance(v, str),
    "boolean": lambda v: isinstance(v, bool),
    "null": lambda v: v is None,
    "number": lambda v: isinstance(v, (int, float)) and not isinstance(v, bool),
    "integer": lambda v: (isinstance(v, int) and not isinstance(v, bool)) or (isinstance(v, float) and v.is_integer()),
}


def schema_problem(schema: Any, where: str = "schema") -> str | None:
    """Return why this runtime cannot enforce `schema`, else None.

    The prototype checks tool arguments and values itself and supports a subset of JSON
    Schema. A schema that uses anything else is refused when the tool is registered, so
    that no keyword is ever silently ignored.
    """
    if isinstance(schema, bool):
        return None
    if not isinstance(schema, dict):
        return f"{where} is neither an object nor a boolean"
    for keyword, value in schema.items():
        if keyword in _ANNOTATIONS:
            continue
        if keyword not in _KEYWORDS:
            return f"{where}: the keyword {keyword!r} is not supported by this prototype"
        if keyword == "type":
            names = value if isinstance(value, list) else [value]
            if not names or any(name not in _TYPES for name in names):
                return f"{where}.type is not a JSON Schema type"
        elif keyword == "properties":
            if not isinstance(value, dict):
                return f"{where}.properties is not an object"
            for name, sub in value.items():
                found = schema_problem(sub, f"{where}.properties.{name}")
                if found:
                    return found
        elif keyword == "items":
            found = schema_problem(value, f"{where}.items")
            if found:
                return found
        elif keyword == "required":
            if not isinstance(value, list) or any(not isinstance(name, str) for name in value):
                return f"{where}.required is not an array of strings"
        elif keyword == "additionalProperties":
            if not isinstance(value, bool):
                return f"{where}.additionalProperties must be a boolean in this prototype"
        elif keyword == "enum":
            if not isinstance(value, list):
                return f"{where}.enum is not an array"
        elif keyword in ("minLength", "maxLength", "minItems", "maxItems"):
            if isinstance(value, bool) or not isinstance(value, int) or value < 0:
                return f"{where}.{keyword} is not a non-negative integer"
        elif keyword in ("minimum", "maximum"):
            if isinstance(value, bool) or not isinstance(value, (int, float)):
                return f"{where}.{keyword} is not a number"
    return None


def _same(left: Any, right: Any) -> bool:
    if isinstance(left, bool) or isinstance(right, bool):
        return isinstance(left, bool) and isinstance(right, bool) and left == right
    return left == right


def validation_problem(value: Any, schema: Any, path: str = "") -> tuple[str, str] | None:
    """Return `(json_pointer, reason)` when `value` violates `schema`, else None."""
    if schema is True:
        return None
    if schema is False:
        return path, "no value is allowed here"
    if "type" in schema:
        names = schema["type"] if isinstance(schema["type"], list) else [schema["type"]]
        if not any(_TYPES[name](value) for name in names):
            return path, f"expected {' or '.join(names)}"
    if "const" in schema and not _same(value, schema["const"]):
        return path, "the value is not the required constant"
    if "enum" in schema and not any(_same(value, option) for option in schema["enum"]):
        return path, "the value is not one of the allowed values"
    if isinstance(value, str):
        if len(value) < schema.get("minLength", 0):
            return path, "the string is too short"
        if "maxLength" in schema and len(value) > schema["maxLength"]:
            return path, "the string is too long"
    if isinstance(value, (int, float)) and not isinstance(value, bool):
        if "minimum" in schema and value < schema["minimum"]:
            return path, "the number is too small"
        if "maximum" in schema and value > schema["maximum"]:
            return path, "the number is too large"
    if isinstance(value, list):
        if len(value) < schema.get("minItems", 0):
            return path, "the array is too short"
        if "maxItems" in schema and len(value) > schema["maxItems"]:
            return path, "the array is too long"
        if "items" in schema:
            for index, item in enumerate(value):
                found = validation_problem(item, schema["items"], f"{path}/{index}")
                if found:
                    return found
    if isinstance(value, dict):
        for name in schema.get("required", []):
            if name not in value:
                return f"{path}/{_escape(name)}", "a required member is missing"
        properties = schema.get("properties", {})
        for name, item in value.items():
            if name in properties:
                found = validation_problem(item, properties[name], f"{path}/{_escape(name)}")
                if found:
                    return found
            elif schema.get("additionalProperties") is False:
                return f"{path}/{_escape(name)}", "this member is not allowed"
    return None


def _escape(name: str) -> str:
    return name.replace("~", "~0").replace("/", "~1")


def spec_problem(spec: Any) -> str | None:
    """Return why `spec` is not a tool specification this runtime can serve, else None."""
    if not isinstance(spec, dict):
        return "the tool specification is not an object"
    allowed = ("name", "description", "input_schema", "output_schema", "effects", "idempotent", "isolation")
    for name in spec:
        if name not in allowed:
            return f"{name!r} is not a member of a tool specification"
    for name in ("name", "description", "input_schema", "effects", "idempotent"):
        if name not in spec:
            return f"the tool specification has no {name}"
    if not is_name(spec["name"]):
        return "the tool name is not a valid name"
    if not isinstance(spec["description"], str):
        return "the tool description is not a string"
    effects = spec["effects"]
    known = ("fs.read", "fs.write", "exec", "net", "model")
    if not isinstance(effects, list) or any(e not in known for e in effects) or len(set(effects)) != len(effects):
        return "effects is not a set of side-effect classes"
    if not isinstance(spec["idempotent"], bool):
        return "idempotent is not a boolean"
    if spec.get("isolation", "none") not in ("none", "process", "sandbox"):
        return "isolation is not none, process or sandbox"
    for name in ("input_schema", "output_schema"):
        if name in spec:
            found = schema_problem(spec[name], name)
            if found:
                return found
    return None


# --------------------------------------------------------------------------- check_patch

CHECK_PATCH_SPEC = {
    "name": "check_patch",
    "description": "Apply a unified diff to a private copy of the bundled shout.py and run its unit tests there.",
    "input_schema": {
        "type": "object",
        "properties": {"patch": {"type": "string", "description": "Unified diff against shout.py.", "maxLength": 20000}},
        "required": ["patch"],
        "additionalProperties": False,
    },
    "output_schema": {
        "type": "object",
        "properties": {
            "passed": {"type": "boolean", "description": "True when every test passed."},
            "failure": {"type": "string", "description": "The first failing test and what it reported."},
        },
        "required": ["passed"],
        "additionalProperties": False,
    },
    "effects": ["fs.read", "exec"],
    "idempotent": True,
    "isolation": "process",
}

# The child process runs this program. It loads the test module from its working
# directory, runs it with the standard unittest machinery and prints one JSON report.
# Output of the tests themselves is discarded, so the report is all the parent reads.
_RUNNER = r"""
import importlib, json, os, sys, unittest

class Discard:
    def write(self, text):
        return len(text)
    def flush(self):
        pass

class Result(unittest.TestResult):
    def __init__(self):
        super().__init__()
        self.failed = []
    def note(self, test, text):
        lines = text.splitlines()
        self.failed.append({"test": test.id().rsplit(".", 1)[-1], "message": lines[0] if lines else ""})
    def addFailure(self, test, err):
        super().addFailure(test, err)
        self.note(test, str(err[1]))
    def addError(self, test, err):
        super().addError(test, err)
        self.note(test, "%s: %s" % (err[0].__name__, err[1]))
    def addUnexpectedSuccess(self, test):
        super().addUnexpectedSuccess(test)
        self.note(test, "unexpected success")

report_stream = sys.stdout
sys.stdout = sys.stderr = Discard()
sys.path.insert(0, os.getcwd())
try:
    module = importlib.import_module(sys.argv[1])
    result = Result()
    unittest.defaultTestLoader.loadTestsFromModule(module).run(result)
    report = {"total": result.testsRun, "failed": result.failed}
except BaseException as exc:
    text = ("%s: %s" % (type(exc).__name__, exc)).splitlines()
    report = {"total": 0, "failed": [{"test": "import", "message": text[0] if text else ""}]}
report_stream.write(json.dumps(report) + "\n")
report_stream.flush()
"""


def _check_patch_paths(args: dict) -> list[str] | None:
    try:
        return [file_patch.path for file_patch in parse_patch(args["patch"])]
    except (PatchError, KeyError, TypeError):
        return None


def _child_environment() -> dict[str, str]:
    """Nothing of the host's environment reaches the tests except what a process needs to start."""
    keep = ("SYSTEMROOT", "SystemRoot", "LD_LIBRARY_PATH", "DYLD_LIBRARY_PATH")
    return {name: os.environ[name] for name in keep if name in os.environ}


def _kill(process: subprocess.Popen) -> None:
    try:
        if os.name == "posix":
            os.killpg(process.pid, signal.SIGKILL)
        else:
            process.kill()
    except (ProcessLookupError, PermissionError, OSError):
        pass


def _run_tests(directory: str, deadline_ms: int) -> dict:
    """Run the bundled test module in `directory` in a child process and return its report."""
    if not sys.executable:
        raise ToolError("tool_failed", "no Python interpreter is available to run the tests")
    command = [sys.executable, "-I", "-S", "-B", "-c", _RUNNER, TEST_MODULE]
    try:
        process = subprocess.Popen(
            command,
            cwd=directory,
            env=_child_environment(),
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            start_new_session=os.name == "posix",
        )
    except OSError as exc:
        raise ToolError("tool_failed", f"the test process could not be started: {exc.strerror or exc}") from None
    # The child is only ever signalled before it is reaped, under this lock, so the
    # process group that is killed is always the one that was started here.
    lock = threading.Lock()
    reaped = expired = False

    def on_deadline() -> None:
        nonlocal expired
        with lock:
            if not reaped:
                expired = True
                _kill(process)

    watchdog = threading.Timer(deadline_ms / 1000, on_deadline)
    watchdog.daemon = True
    watchdog.start()
    output = b""
    try:
        while True:
            chunk = process.stdout.read(65536)
            if not chunk:
                break
            if len(output) < OUTPUT_CAP_BYTES:
                output += chunk[: OUTPUT_CAP_BYTES - len(output)]
    finally:
        with lock:
            _kill(process)  # stops whatever the tests left running in the process group
            process.wait()
            reaped = True
        watchdog.cancel()
        process.stdout.close()
    if expired:
        raise DeadlineExceeded(deadline_ms)
    lines = [line for line in output.decode("utf-8", "replace").splitlines() if line.strip()]
    try:
        report = json.loads(lines[-1]) if lines else None
    except ValueError:
        report = None
    if (
        not isinstance(report, dict)
        or isinstance(report.get("total"), bool)
        or not isinstance(report.get("total"), int)
        or not isinstance(report.get("failed"), list)
        or any(
            not isinstance(item, dict) or not isinstance(item.get("test"), str) or not isinstance(item.get("message"), str)
            for item in report["failed"]
        )
    ):
        raise ToolError("tool_failed", "the test process ended without a report")
    return report


def run_check_patch(args: dict, call: ToolCall) -> dict:
    """The function behind `check_patch`."""
    handle = call.handles.get("workspace")
    if handle is None or "root" not in handle:
        raise ToolError("tool_failed", "check_patch needs a workspace handle with a root")
    if not {"fs.read", "exec"} <= set(handle.get("grants", [])):
        raise ToolError("tool_failed", "check_patch needs the grants fs.read and exec on its workspace")
    try:
        files = parse_patch(args["patch"])
    except PatchError as exc:
        raise ToolError(
            "validation_failed", f"the patch is not a usable unified diff: {exc}", {"stage": "input", "path": "/patch"}
        ) from None
    if [file_patch.path for file_patch in files] != [SOURCE_FILE]:
        raise ToolError(
            "validation_failed",
            f"check_patch only tests a patch of {SOURCE_FILE}",
            {"stage": "input", "path": "/patch", "paths": [file_patch.path for file_patch in files]},
        )
    root = Path(handle["root"])
    try:
        source = (root / SOURCE_FILE).read_bytes().decode("utf-8")
        tests = (root / TEST_FILE).read_bytes()
    except (OSError, UnicodeDecodeError) as exc:
        raise ToolError("tool_failed", f"the bundled source could not be read: {exc}") from None
    try:
        patched = apply_patch(source, files[0])
    except PatchError as exc:
        raise ToolError(
            "validation_failed",
            f"the patch does not apply to {SOURCE_FILE}: {exc}",
            {"stage": "input", "path": "/patch"},
        ) from None

    with tempfile.TemporaryDirectory(prefix="reins-check-") as directory:
        Path(directory, SOURCE_FILE).write_bytes(patched.encode("utf-8"))
        Path(directory, TEST_FILE).write_bytes(tests)
        report = _run_tests(directory, call.deadline_ms)

    total, failed = report["total"], report["failed"]
    if total > 0 and not failed:
        value = {"passed": True}
        summary = f"{total} of {total} tests passed"
    else:
        first = failed[0] if failed else {"test": TEST_MODULE, "message": "no test ran"}
        value = {"passed": False, "failure": f"{first['test']}: {first['message']}"}
        summary = f"{len(failed)} of {total} tests failed" if total else "the tests could not be run"
    return {"value": value, "evidence": [{"name": "check_patch", "passed": value["passed"], "summary": summary}]}


CHECK_PATCH = Tool(spec=CHECK_PATCH_SPEC, function=run_check_patch, paths=_check_patch_paths)
