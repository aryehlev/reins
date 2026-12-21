#!/usr/bin/env python3
"""The parity checker of the Go-to-Rust migration example: a Reins tool worker.

    python3 -I parity_worker.py

Standard library only. It speaks the worker protocol of protocol/README.md (sections 2, 3, 4,
7 and 13) on standard input and output, one JSON object per line, and serves two tools:

* ``capture_go`` builds the Go command of the workspace and runs it over every file of the
  input corpus. Its value is the *baseline*: per input file its name, size and digest, and the
  Go implementation's standard output and exit status.
* ``parity`` builds the Rust crate of the workspace, runs it over the same corpus and compares
  its output with a baseline, byte for byte. It returns evidence ``parity`` with ``passed`` and,
  when something differs, the smallest mismatch (the mismatched input with the fewest bytes),
  its input and both outputs cut to their first 16 KiB.

What to build and where the corpus is comes from ``port.json`` at the root of the workspace:

    {"package": "ini",
     "go": {"module": "go", "command": "./cmd/inidump"},
     "rust": {"crate": "rust", "bin": "inidump"},
     "corpus": "corpus"}

Both tools touch the workspace only through the handle of the call, and only to read: the Go
module and the Rust crate are copied into a private temporary directory and built there, so
the workspace and its revision stay as they were (effects ``fs.read`` and ``exec``). Commands
run without a shell, in their own process group, with a time limit and an output cap, and the
programs under test (the Rust code is model output) get an empty environment. That is process
isolation, not a sandbox: they can still reach the file system and the network.

When the runtime offers the worker capability ``artifacts`` (protocol section 7.10, revision 1.4),
the worker takes it: ``capture_go`` also puts the baseline as a ``json`` artifact during its call
and adds its reference (``ref``) to its value, and ``parity`` accepts that reference as
``baseline_ref`` instead of the baseline itself and reads the artifact. A host's controller then
passes the reference, not the baseline. Without the capability, or when the baseline is larger
than one put may be, the baseline travels inline as before.

Both tools are idempotent. A result is also kept per effect, workspace revision and arguments
(in the directory named by ``PORT_CACHE``, or in memory without it), so an effect the runtime
sends again after a restart is answered from the record instead of being built and run again;
equal revisions denote identical content, so the record is the same answer.

Environment: ``PORT_GO`` and ``PORT_CARGO`` name the programs (default: ``go`` and ``cargo``
from ``PATH``); ``PORT_CASE_TIMEOUT_MS`` bounds each run of a program under test (default
10000); toolchain variables (``GOCACHE``, ``GOPATH``, ``GOMODCACHE``, ``CARGO_HOME``,
``RUSTUP_HOME``) are passed to the builds when they are set.
"""

import base64
import hashlib
import json
import os
import shutil
import signal
import stat
import subprocess
import sys
import tempfile
import threading
import time

WORKER = {"name": "port-parity", "version": "0.1.0"}
BASE_CAPABILITIES = ["model", "tool", "finish", "fail"]
# The worker capability of the artifact requests (protocol sections 3.3 and 7.10).
ARTIFACTS = "artifacts"
MAX_INPUT_BYTES = 1 << 20
MAX_OUTPUT_BYTES = 1 << 20
BUILD_LOG_BYTES = 4000
# The smallest mismatch shows at most this much of the input and of each output: it is feedback
# for the editor, and the report travels in the controller's journal on every later decision.
EXCERPT_BYTES = 16 << 10
TOOLCHAIN_VARIABLES = ("GOCACHE", "GOPATH", "GOMODCACHE", "CARGO_HOME", "RUSTUP_HOME")
# On Windows: the system's own, and where the toolchains find their caches and the linker.
if os.name == "nt":
    TOOLCHAIN_VARIABLES += ("SystemRoot", "SystemDrive", "PATHEXT", "TEMP", "TMP", "USERPROFILE", "LOCALAPPDATA",
                            "APPDATA", "ProgramData", "ProgramFiles")
# A baseline read by reference is at most this large: capture_go puts it in one put, and the
# runtime's artifacts.put_bytes is at most 8 MiB (protocol section 7.10). One read returns at most
# READ_BYTES, the most an artifact read may return.
MAX_BASELINE_BYTES = 8 << 20
READ_BYTES = 1 << 20

CASE = {
    "type": "object",
    "properties": {
        "name": {"type": "string"},
        "bytes": {"type": "integer", "minimum": 0},
        "digest": {"type": "string"},
        "exit_code": {"type": "integer"},
        "stdout": {"type": "string"},
        "encoding": {"enum": ["utf-8", "base64"]},
    },
    "required": ["name", "bytes", "digest", "exit_code", "stdout", "encoding"],
    "additionalProperties": False,
}

BASELINE = {
    "type": "object",
    "properties": {
        "package": {"type": "string"},
        "digest": {"type": "string"},
        "cases": {"type": "array", "items": CASE},
    },
    "required": ["package", "digest", "cases"],
    "additionalProperties": False,
}

# The value of capture_go: the baseline and, when the worker put it as an artifact, its reference.
CAPTURE = dict(BASELINE, properties=dict(BASELINE["properties"], ref={"type": "string", "minLength": 1}))

TOOLS = [
    {
        "name": "capture_go",
        "description": "Build the Go implementation of the package in the workspace and run it over "
        "every file of the input corpus. Returns the baseline: per input its digest and the Go "
        "implementation's standard output and exit status.",
        "input_schema": {
            "type": "object",
            "properties": {"package": {"type": "string", "minLength": 1}},
            "required": ["package"],
            "additionalProperties": False,
        },
        "output_schema": CAPTURE,
        "effects": ["fs.read", "exec"],
        "idempotent": True,
        "isolation": "process",
    },
    {
        "name": "parity",
        "description": "Build the Rust implementation in the workspace, run it over the corpus of "
        "the baseline and compare its outputs with the Go implementation's. Returns evidence "
        "parity and the smallest mismatch. The baseline is given inline (baseline) or as the "
        "reference capture_go returned (baseline_ref).",
        "input_schema": {
            "type": "object",
            "properties": {
                "package": {"type": "string", "minLength": 1},
                "baseline": BASELINE,
                "baseline_ref": {"type": "string", "minLength": 1},
            },
            "required": ["package"],
            "oneOf": [{"required": ["baseline"]}, {"required": ["baseline_ref"]}],
            "additionalProperties": False,
        },
        "output_schema": {
            "type": "object",
            "properties": {
                "passed": {"type": "boolean"},
                "compared": {"type": "integer", "minimum": 0},
                "matched": {"type": "integer", "minimum": 0},
                "mismatched": {"type": "array", "items": {"type": "string"}},
                "smallest_mismatch": {"type": ["object", "null"]},
                "baseline": {"type": "string"},
            },
            "required": ["passed", "compared", "matched", "mismatched", "smallest_mismatch", "baseline"],
            "additionalProperties": False,
        },
        "effects": ["fs.read", "exec"],
        "idempotent": True,
        "isolation": "process",
    },
]


class Failure(Exception):
    """An error reply: a code of section 4.4 a tool may use, a message and data."""

    def __init__(self, code, message, data=None):
        super().__init__(message)
        self.code = code
        self.message = message
        self.data = data

    def error(self):
        error = {"code": self.code, "message": self.message}
        if self.data:
            error["data"] = self.data
        return error


class Cancelled(Exception):
    """The runtime cancelled the call: nothing is sent."""


def say(text):
    sys.stderr.write("parity_worker: " + text + "\n")
    sys.stderr.flush()


def digest(data):
    return "sha256:" + hashlib.sha256(data).hexdigest()


def canonical(value):
    return json.dumps(value, sort_keys=True, separators=(",", ":"), ensure_ascii=True).encode("ascii")


def text_of(data):
    """Bytes as JSON text: UTF-8 when they are, else base64."""
    try:
        return data.decode("utf-8"), "utf-8"
    except UnicodeDecodeError:
        return base64.b64encode(data).decode("ascii"), "base64"


def excerpt(data):
    """The first EXCERPT_BYTES bytes as JSON text: UTF-8 (cut at a character boundary) when the
    whole is UTF-8, else base64."""
    if len(data) <= EXCERPT_BYTES:
        return text_of(data)
    try:
        data.decode("utf-8")
    except UnicodeDecodeError:
        return text_of(data[:EXCERPT_BYTES])
    return data[:EXCERPT_BYTES].decode("utf-8", "ignore"), "utf-8"


def bytes_of(text, encoding):
    if encoding == "base64":
        return base64.b64decode(text.encode("ascii"), validate=True)
    return text.encode("utf-8")


class Output:
    """One writer for standard output: every message is one line, written whole."""

    def __init__(self):
        self.lock = threading.Lock()

    def send(self, message):
        line = json.dumps(message, ensure_ascii=True, separators=(",", ":")) + "\n"
        with self.lock:
            sys.stdout.buffer.write(line.encode("ascii"))
            sys.stdout.buffer.flush()

    def reply(self, request_id, value=None, evidence=None, error=None):
        message = {"v": 1, "id": request_id}
        if error is not None:
            message["error"] = error
        else:
            message["value"] = value
            if evidence:
                message["evidence"] = evidence
        self.send(message)


class Refused(Exception):
    """The runtime answered a request of this worker with an error."""

    def __init__(self, error):
        super().__init__(error.get("message", ""))
        self.code = error.get("code")
        self.data = error.get("data") if isinstance(error.get("data"), dict) else {}


class Requests:
    """The requests this worker sends the runtime (protocol section 7.10): ids w1, w2, ...; the
    runtime's replies arrive on standard input among its own requests and are handed over here."""

    def __init__(self, output):
        self.output = output
        self.lock = threading.Lock()
        self.count = 0
        self.waiting = {}
        self.ended = False

    def ask(self, call, op, params):
        """Sends a request for the call and returns its result. Raises Refused for an error reply,
        and Cancelled or Failure when the call is cancelled or runs out of time first."""
        with self.lock:
            if self.ended:
                raise Cancelled()
            self.count += 1
            request_id = "w%d" % self.count
            slot = {"done": threading.Event(), "reply": None}
            self.waiting[request_id] = slot
        try:
            self.output.send({"v": 1, "id": request_id, "op": op, "params": dict(params, invoke=call.id)})
            while not slot["done"].wait(0.05):
                call.check()
        finally:
            with self.lock:
                self.waiting.pop(request_id, None)
        reply = slot["reply"]
        if reply is None:
            raise Cancelled()
        if isinstance(reply.get("error"), dict):
            raise Refused(reply["error"])
        if not isinstance(reply.get("result"), dict):
            raise Failure("internal", "the runtime's reply to %s has no result" % op)
        return reply["result"]

    def answer(self, message):
        """Hands a reply to the request it answers; False when it answers none."""
        with self.lock:
            slot = self.waiting.get(message.get("id"))
        if slot is None:
            return False
        slot["reply"] = message
        slot["done"].set()
        return True

    def end(self):
        """The runtime's output ended: no reply will come."""
        with self.lock:
            self.ended = True
            slots = list(self.waiting.values())
        for slot in slots:
            slot["done"].set()


class Call:
    """One invoke in progress: its deadline, its cancellation and the command it runs. requests
    is the worker's Requests when the runtime negotiated the worker capability artifacts."""

    def __init__(self, request_id, deadline_ms, requests=None):
        self.id = request_id
        self.deadline = time.monotonic() + deadline_ms / 1000.0
        self.cancelled = threading.Event()
        self.lock = threading.Lock()
        self.process = None
        self.requests = requests

    def remaining(self):
        return self.deadline - time.monotonic()

    def cancel(self):
        self.cancelled.set()
        with self.lock:
            if self.process is not None:
                kill_group(self.process)

    def check(self):
        if self.cancelled.is_set():
            raise Cancelled()
        if self.remaining() <= 0:
            raise Failure("tool_failed", "the call ran out of time", {"reason": "deadline"})


def parent_death_signal():
    """On Linux, a function for subprocess's preexec_fn that makes the child receive SIGKILL when
    the worker thread that started it dies. The commands run in their own session, so a worker
    killed with its process group (by the runtime or with the host) would otherwise leave a build
    or a program under test running. Elsewhere None: the cancel and deadline paths still stop
    them. The function only calls prctl(2), prepared before any fork, so it is safe in the child
    of a threaded process."""
    if not sys.platform.startswith("linux"):
        return None
    try:
        import ctypes

        prctl = ctypes.CDLL(None, use_errno=True).prctl
    except (OSError, AttributeError):
        return None
    prctl.argtypes = (ctypes.c_int, ctypes.c_ulong, ctypes.c_ulong, ctypes.c_ulong, ctypes.c_ulong)
    prctl.restype = ctypes.c_int
    PR_SET_PDEATHSIG = 1
    kill = int(signal.SIGKILL)

    def arm():
        prctl(PR_SET_PDEATHSIG, kill, 0, 0, 0)

    return arm


DIE_WITH_WORKER = parent_death_signal()

#: What the name of a built program ends with.
EXE = ".exe" if os.name == "nt" else ""


def kill_group(process):
    """Kills the command and what it started: its process group, and on Windows, which has none, its tree.
    There the tree of a command that has ended cannot be found any more; what it left ends with the
    worker, which the runtime holds in a job object."""
    try:
        if os.name == "posix":
            os.killpg(process.pid, signal.SIGKILL)
        elif process.poll() is None:
            kill_tree(process)
    except (ProcessLookupError, PermissionError):
        pass


def kill_tree(process):
    taskkill = os.path.join(os.environ.get("SystemRoot", "C:\\Windows"), "System32", "taskkill.exe")
    try:
        subprocess.run(
            [taskkill, "/T", "/F", "/PID", str(process.pid)],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            timeout=10,
        )
    except (OSError, subprocess.TimeoutExpired):
        pass
    if process.poll() is None:
        process.kill()


#: How long, in seconds, the output of a command that has ended is still read when something it started
#: holds it open and could not be killed.
LEFT_OPEN = 2.0


def run(call, argv, cwd, env, timeout, cap=MAX_OUTPUT_BYTES):
    """Run argv without a shell in its own process group (on Windows, as a process tree), bounded by
    timeout, the call's deadline and an output cap. Returns (exit code or None when killed, stdout, stderr, reason)."""
    call.check()
    limit = min(timeout, call.remaining())
    try:
        process = subprocess.Popen(
            argv,
            cwd=cwd,
            env=env,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            start_new_session=True,
            preexec_fn=DIE_WITH_WORKER,
        )
    except OSError as error:
        raise Failure("tool_failed", "%s cannot be started: %s" % (os.path.basename(argv[0]), error.strerror), {"reason": "start", "program": argv[0]})
    with call.lock:
        call.process = process
    if call.cancelled.is_set():
        kill_group(process)
    streams = {"stdout": bytearray(), "stderr": bytearray()}
    over = threading.Event()

    def drain(name, pipe):
        while True:
            chunk = pipe.read1(65536)  # what there is: a child that holds the pipe must not hold this back
            if not chunk:
                break
            room = cap - len(streams[name])
            if room > 0:
                streams[name] += chunk[:room]
            if len(chunk) > room:
                over.set()
                kill_group(process)

    readers = [
        threading.Thread(target=drain, args=("stdout", process.stdout), daemon=True),
        threading.Thread(target=drain, args=("stderr", process.stderr), daemon=True),
    ]
    for reader in readers:
        reader.start()
    reason = None
    try:
        process.wait(timeout=max(limit, 0.001))
    except subprocess.TimeoutExpired:
        reason = "timeout"
        kill_group(process)
        process.wait()
    # The group may hold children that keep the pipes open.
    kill_group(process)
    until = time.monotonic() + LEFT_OPEN
    for reader in readers:
        reader.join(None if os.name == "posix" else max(until - time.monotonic(), 0))
    with call.lock:
        call.process = None
    if call.cancelled.is_set():
        raise Cancelled()
    if over.is_set():
        reason = "output_cap"
    code = None if reason else process.returncode
    if code is not None and code < 0:
        reason = "signal %d" % -code
        code = None
    return code, bytes(streams["stdout"]), bytes(streams["stderr"]), reason


class Workspace:
    """The workspace of a call, read through its handle."""

    def __init__(self, request):
        handle = (request.get("handles") or {}).get("workspace")
        if not isinstance(handle, dict) or not isinstance(handle.get("root"), str):
            raise Failure("validation_failed", "the tool needs a workspace with a root directory", {"reason": "no_workspace"})
        grants = handle.get("grants") or []
        missing = [grant for grant in ("fs.read", "exec") if grant not in grants]
        if missing:
            raise Failure(
                "validation_failed",
                "the workspace handle does not grant " + ", ".join(missing),
                {"reason": "grants", "missing": missing},
            )
        self.root = os.path.realpath(handle["root"])
        self.revision = handle.get("revision")
        self.manifest = self.read_manifest()

    def path(self, relative, what):
        if not isinstance(relative, str) or not relative or relative.startswith("/") or "\\" in relative or "\0" in relative:
            raise Failure("validation_failed", "port.json: %s is not a relative path" % what, {"reason": "manifest", "member": what})
        full = os.path.realpath(os.path.join(self.root, relative))
        if full != self.root and not full.startswith(self.root + os.sep):
            raise Failure("validation_failed", "port.json: %s leaves the workspace" % what, {"reason": "manifest", "member": what})
        return full

    def read_manifest(self):
        path = os.path.join(self.root, "port.json")
        try:
            info = os.lstat(path)
        except OSError:
            raise Failure("validation_failed", "the workspace has no port.json", {"reason": "manifest"})
        if not stat.S_ISREG(info.st_mode) or info.st_size > 65536:
            raise Failure("validation_failed", "port.json is not a small regular file", {"reason": "manifest"})
        try:
            with open(path, "rb") as file:
                manifest = json.loads(file.read().decode("utf-8"))
            return {
                "package": manifest["package"],
                "go_module": self.path(manifest["go"]["module"], "go.module"),
                "go_command": manifest["go"]["command"],
                "rust_crate": self.path(manifest["rust"]["crate"], "rust.crate"),
                "rust_bin": manifest["rust"]["bin"],
                "corpus": self.path(manifest["corpus"], "corpus"),
            }
        except Failure:
            raise
        except (ValueError, KeyError, TypeError):
            raise Failure("validation_failed", "port.json does not describe the package", {"reason": "manifest"})

    def corpus(self):
        """The regular files of the corpus directory, sorted, with their content. Links and special
        files are refused: a link could lead out of the workspace, a named pipe would block."""
        directory = self.manifest["corpus"]
        try:
            names = sorted(os.listdir(directory))
        except OSError as error:
            raise Failure("validation_failed", "the corpus directory cannot be read: %s" % error.strerror, {"reason": "corpus"})
        files = []
        for name in names:
            try:
                name.encode("utf-8")
            except UnicodeEncodeError:
                # os.listdir decodes such a name with surrogate escapes, which JSON cannot carry.
                shown = os.fsencode(name).decode("utf-8", "backslashreplace")
                raise Failure("validation_failed", "corpus/%s: the file name is not UTF-8" % shown, {"reason": "corpus", "file": shown})
            path = os.path.join(directory, name)
            info = os.lstat(path)
            if stat.S_ISDIR(info.st_mode):
                continue
            if not stat.S_ISREG(info.st_mode):
                raise Failure("validation_failed", "corpus/%s is not a regular file" % name, {"reason": "corpus", "file": name})
            if info.st_size > MAX_INPUT_BYTES:
                raise Failure("validation_failed", "corpus/%s is larger than 1 MiB" % name, {"reason": "corpus", "file": name})
            with open(path, "rb") as file:
                files.append((name, path, file.read()))
        if not files:
            raise Failure("validation_failed", "the corpus is empty", {"reason": "corpus"})
        return files


def environment(extra=None):
    """The environment of the builds: what toolchains need, nothing else."""
    env = {}
    for name in ("PATH", "HOME", "LANG", "LC_ALL", "TZ", "TMPDIR") + TOOLCHAIN_VARIABLES:
        if os.environ.get(name):
            env[name] = os.environ[name]
    env.update(extra or {})
    return env


def program(variable, name):
    chosen = os.environ.get(variable) or shutil.which(name)
    if not chosen:
        raise Failure("tool_failed", "%s is not installed (set %s or put it on PATH)" % (name, variable), {"reason": "missing_program", "program": name})
    return chosen


def copy_tree(source, destination):
    """Copy the regular files and directories of source, leaving out build output, links and
    special files."""

    def ignore(directory, names):
        skipped = []
        for name in names:
            info = os.lstat(os.path.join(directory, name))
            if name in ("target", ".git") or not (stat.S_ISREG(info.st_mode) or stat.S_ISDIR(info.st_mode)):
                skipped.append(name)
        return skipped

    shutil.copytree(source, destination, symlinks=True, ignore=ignore)


def tail(data, limit=BUILD_LOG_BYTES):
    text, _ = text_of(data[-limit:])
    return text if len(data) <= limit else "[...]" + text


def case_timeout():
    try:
        return max(int(os.environ.get("PORT_CASE_TIMEOUT_MS", "10000")), 1) / 1000.0
    except ValueError:
        return 10.0


def run_corpus(call, binary, cases):
    """Run binary on each (name, path) with an empty environment; returns {name: (code, stdout,
    stderr, reason)}."""
    results = {}
    scratch = tempfile.mkdtemp(prefix="port-run-")
    try:
        for name, path in cases:
            results[name] = run(call, [binary, path], scratch, {}, case_timeout())
    finally:
        shutil.rmtree(scratch, ignore_errors=True)
    return results


def capture_go(call, request, workspace):
    args = request["args"]
    manifest = workspace.manifest
    if args.get("package") != manifest["package"]:
        raise Failure("validation_failed", "the workspace holds the package %s" % manifest["package"], {"stage": "input", "path": "/package"})
    go = program("PORT_GO", "go")
    corpus = workspace.corpus()
    scratch = tempfile.mkdtemp(prefix="port-go-")
    try:
        module = os.path.join(scratch, "module")
        copy_tree(manifest["go_module"], module)
        binary = os.path.join(scratch, "go-command" + EXE)
        env = environment({"GOTOOLCHAIN": "local", "GOPROXY": "off", "GOFLAGS": "-mod=mod", "CGO_ENABLED": "0"})
        code, _, stderr, reason = run(call, [go, "build", "-o", binary, manifest["go_command"]], module, env, 600)
        if code != 0:
            raise Failure(
                "tool_failed",
                "the Go implementation does not build",
                {"reason": "go_build", "status": code, "killed": reason, "log": tail(stderr)},
            )
        outputs = run_corpus(call, binary, [(name, path) for name, path, _ in corpus])
    finally:
        shutil.rmtree(scratch, ignore_errors=True)
    cases = []
    for name, _, content in corpus:
        code, stdout, stderr, reason = outputs[name]
        if code is None:
            raise Failure(
                "tool_failed",
                "the Go implementation did not finish on corpus/%s (%s)" % (name, reason),
                {"reason": "go_run", "file": name, "killed": reason, "log": tail(stderr)},
            )
        text, encoding = text_of(stdout)
        cases.append({"name": name, "bytes": len(content), "digest": digest(content), "exit_code": code, "stdout": text, "encoding": encoding})
    baseline = {"package": manifest["package"], "digest": digest(canonical(cases)), "cases": cases}
    ref = put_baseline(call, baseline)
    if ref is not None:
        baseline["ref"] = ref
    return baseline, None


def put_baseline(call, baseline):
    """Puts the baseline as a json artifact of the call and returns its reference; None without
    the worker capability artifacts, or when the runtime refuses the put as too large (the
    baseline then travels inline)."""
    if call.requests is None:
        return None
    content = canonical(baseline).decode("ascii")
    if len(content) > MAX_BASELINE_BYTES:
        return None
    try:
        result = call.requests.ask(call, "put_artifact", {"kind": "json", "content": content, "media_type": "application/json"})
    except Refused as refused:
        if refused.code == "validation_failed" and refused.data.get("reason") in ("too_large", "too_many"):
            say("the baseline stays inline: %s" % refused)
            return None
        raise Failure("tool_failed", "the runtime refused the baseline artifact: %s" % refused, {"reason": "artifact", "code": refused.code})
    ref = result.get("ref")
    if not isinstance(ref, str) or not ref:
        raise Failure("internal", "the runtime's reply to put_artifact has no ref")
    return ref


def read_baseline(call, ref):
    """The baseline capture_go put as the artifact ref, parsed; at most MAX_BASELINE_BYTES."""
    bad = Failure("validation_failed", "the baseline reference does not name a readable baseline", {"stage": "input", "path": "/baseline_ref"})
    if call.requests is None:
        raise Failure(
            "validation_failed",
            "baseline_ref needs the worker capability artifacts, which the runtime did not negotiate; pass the baseline",
            {"stage": "input", "path": "/baseline_ref"},
        )
    content, offset = bytearray(), 0
    while True:
        try:
            result = call.requests.ask(call, "artifact", {"ref": ref, "offset": offset, "limit": READ_BYTES})
        except Refused as refused:
            if refused.code == "not_found":
                raise bad
            raise Failure("tool_failed", "the runtime refused to read the baseline: %s" % refused, {"reason": "artifact", "code": refused.code})
        artifact = result.get("artifact") if isinstance(result.get("artifact"), dict) else {}
        size = artifact.get("bytes")
        if artifact.get("kind") != "json" or not isinstance(size, int):
            raise bad
        if size > MAX_BASELINE_BYTES:
            raise Failure(
                "validation_failed",
                "the baseline artifact has %d bytes, more than the %d a baseline may have" % (size, MAX_BASELINE_BYTES),
                {"stage": "input", "path": "/baseline_ref", "reason": "too_large", "limit": MAX_BASELINE_BYTES, "size": size},
            )
        text = result.get("content")
        if not isinstance(text, str):
            raise bad
        try:
            chunk = base64.b64decode(text.encode("ascii"), validate=True) if result.get("encoding") == "base64" else text.encode("utf-8")
        except ValueError:
            raise bad
        content += chunk
        if len(content) > MAX_BASELINE_BYTES:
            raise bad
        if result.get("eof") is True:
            break
        following = result.get("next")
        if not isinstance(following, int) or following <= offset:
            raise bad
        offset = following
    try:
        return json.loads(content.decode("utf-8"))
    except (UnicodeDecodeError, ValueError):
        raise bad


def first_difference(expected, actual):
    for index, (a, b) in enumerate(zip(expected, actual)):
        if a != b:
            return index
    if len(expected) != len(actual):
        return min(len(expected), len(actual))
    return None


def check_baseline(baseline, package):
    """The baseline argument of parity, checked: a capture of this package, every case well
    formed and named once, with the digest capture_go gave it. Returns it with each case's
    expected output decoded (under "output")."""
    bad = Failure("validation_failed", "the baseline is not a capture of this package", {"stage": "input", "path": "/baseline"})
    if not isinstance(baseline, dict) or baseline.get("package") != package or not isinstance(baseline.get("cases"), list):
        raise bad
    if baseline.get("digest") != digest(canonical(baseline["cases"])):
        raise bad
    cases, names = [], set()
    for case in baseline["cases"]:
        if not (
            isinstance(case, dict)
            and isinstance(case.get("name"), str)
            and case["name"] not in names
            and isinstance(case.get("digest"), str)
            and isinstance(case.get("exit_code"), int)
            and not isinstance(case.get("exit_code"), bool)
            and isinstance(case.get("stdout"), str)
            and case.get("encoding") in ("utf-8", "base64")
        ):
            raise bad
        try:
            output = bytes_of(case["stdout"], case["encoding"])
        except ValueError:
            raise bad
        names.add(case["name"])
        cases.append(dict(case, output=output))
    return {"package": package, "digest": baseline["digest"], "cases": cases}


def parity(call, request, workspace):
    args = request["args"]
    manifest = workspace.manifest
    if args.get("package") != manifest["package"]:
        raise Failure("validation_failed", "the workspace holds the package %s" % manifest["package"], {"stage": "input", "path": "/package"})
    if ("baseline" in args) == ("baseline_ref" in args):
        raise Failure("validation_failed", "give the baseline or baseline_ref, not both", {"stage": "input", "path": "/baseline"})
    if "baseline_ref" in args:
        if not isinstance(args["baseline_ref"], str):
            raise Failure("validation_failed", "baseline_ref is not a reference", {"stage": "input", "path": "/baseline_ref"})
        baseline = check_baseline(read_baseline(call, args["baseline_ref"]), manifest["package"])
    else:
        baseline = check_baseline(args.get("baseline"), manifest["package"])
    current = {name: (path, content) for name, path, content in workspace.corpus()}
    expected = {}
    for case in baseline["cases"]:
        name = case["name"]
        if name not in current or digest(current[name][1]) != case["digest"]:
            raise Failure(
                "validation_failed",
                "corpus/%s is not the input the baseline was captured from" % name,
                {"stage": "input", "path": "/baseline", "file": name, "reason": "corpus_changed"},
            )
        expected[name] = (case["exit_code"], case["output"], current[name])
    cargo = program("PORT_CARGO", "cargo")
    scratch = tempfile.mkdtemp(prefix="port-rust-")
    try:
        crate = os.path.join(scratch, "crate")
        copy_tree(manifest["rust_crate"], crate)
        env = environment({"CARGO_TARGET_DIR": os.path.join(scratch, "target"), "CARGO_TERM_COLOR": "never"})
        build = [cargo, "build", "--offline", "--locked", "--quiet", "--bin", manifest["rust_bin"]]
        code, _, stderr, reason = run(call, build, crate, env, 600)
        if code != 0:
            log = tail(stderr)
            mismatch = {"kind": "build", "status": code, "killed": reason, "log": log}
            summary = "the Rust crate does not build"
            value = {
                "passed": False,
                "compared": 0,
                "matched": 0,
                "mismatched": sorted(expected),
                "smallest_mismatch": mismatch,
                "baseline": baseline["digest"],
            }
            evidence = {"name": "parity", "passed": False, "summary": summary, "data": {"compared": 0, "build": mismatch}}
            return value, [evidence]
        binary = os.path.join(scratch, "target", "debug", manifest["rust_bin"] + EXE)
        actual = run_corpus(call, binary, [(name, expected[name][2][0]) for name in sorted(expected)])
    finally:
        shutil.rmtree(scratch, ignore_errors=True)
    mismatches = []
    for name in sorted(expected):
        want_code, want_stdout, (_, content) = expected[name]
        code, stdout, stderr, reason = actual[name]
        if code == want_code and stdout == want_stdout:
            continue
        input_text, input_encoding = excerpt(content)
        want_text, want_encoding = excerpt(want_stdout)
        got_text, got_encoding = excerpt(stdout)
        mismatch = {
            "kind": "output",
            "case": name,
            "bytes": len(content),
            "input": input_text,
            "input_encoding": input_encoding,
            "expected": {"exit_code": want_code, "stdout": want_text, "encoding": want_encoding},
            "actual": {"exit_code": code, "stdout": got_text, "encoding": got_encoding, "stderr": tail(stderr, 2000), "killed": reason},
            "offset": first_difference(want_stdout, stdout),
        }
        # Each excerpt is the first EXCERPT_BYTES bytes; the full sizes say what was left out.
        if len(content) > EXCERPT_BYTES:
            mismatch["input_truncated"] = True
        for side, data in (("expected", want_stdout), ("actual", stdout)):
            if len(data) > EXCERPT_BYTES:
                mismatch[side]["truncated"] = True
                mismatch[side]["stdout_bytes"] = len(data)
        mismatches.append(mismatch)
    compared = len(expected)
    matched = compared - len(mismatches)
    smallest = min(mismatches, key=lambda item: (item["bytes"], item["case"])) if mismatches else None
    if smallest is None:
        summary = "%d of %d outputs match" % (matched, compared)
    elif smallest["offset"] is None:
        summary = "%d of %d outputs match; smallest mismatch: %s (exit status %s, expected %d)" % (
            matched,
            compared,
            smallest["case"],
            smallest["actual"]["exit_code"],
            smallest["expected"]["exit_code"],
        )
    else:
        summary = "%d of %d outputs match; smallest mismatch: %s (byte %d differs)" % (matched, compared, smallest["case"], smallest["offset"])
    value = {
        "passed": not mismatches,
        "compared": compared,
        "matched": matched,
        "mismatched": [item["case"] for item in mismatches],
        "smallest_mismatch": smallest,
        "baseline": baseline["digest"],
    }
    data = {"compared": compared, "matched": matched, "mismatched": value["mismatched"], "baseline": baseline["digest"]}
    return value, [{"name": "parity", "passed": not mismatches, "summary": summary, "data": data}]


HANDLERS = {"tool:capture_go": capture_go, "tool:parity": parity}


class Records:
    """Results per effect, workspace revision and arguments: in PORT_CACHE when it is set, else in
    memory. A record is only an answer already given for the same content; nothing depends on it."""

    def __init__(self):
        self.directory = os.environ.get("PORT_CACHE") or None
        self.memory = {}
        self.lock = threading.Lock()
        if self.directory:
            os.makedirs(self.directory, exist_ok=True)

    @staticmethod
    def key(request, revision):
        effect = request.get("effect")
        if not effect or not revision:
            return None
        material = canonical([request["run"], effect, revision, request["capability"], request["args"]])
        return hashlib.sha256(material).hexdigest()

    def get(self, key):
        if key is None:
            return None
        with self.lock:
            if key in self.memory:
                return self.memory[key]
        if not self.directory:
            return None
        try:
            with open(os.path.join(self.directory, key + ".json"), "rb") as file:
                return json.loads(file.read().decode("utf-8"))
        except (OSError, ValueError):
            return None

    def put(self, key, record):
        if key is None:
            return
        with self.lock:
            self.memory[key] = record
        if not self.directory:
            return
        fd, temporary = tempfile.mkstemp(dir=self.directory, suffix=".tmp")
        with os.fdopen(fd, "wb") as file:
            file.write(canonical(record))
        os.replace(temporary, os.path.join(self.directory, key + ".json"))


class Worker:
    def __init__(self):
        self.output = Output()
        self.records = Records()
        self.requests = Requests(self.output)
        # Whether the runtime negotiated the worker capability artifacts in its hello.
        self.artifacts = False
        self.calls = {}
        self.lock = threading.Lock()
        self.threads = []

    def hello(self, request):
        protocol = request.get("protocol")
        low, high = (protocol.get("min"), protocol.get("max")) if isinstance(protocol, dict) else (None, None)
        speaks = all(isinstance(bound, int) and not isinstance(bound, bool) for bound in (low, high)) and low <= 1 <= high
        if not speaks:
            self.output.reply(
                request["id"],
                error={
                    "code": "unsupported_version",
                    "message": "this worker speaks protocol version 1 only",
                    "data": {"supported": {"min": 1, "max": 1}},
                },
            )
            return
        offered = request.get("capabilities")
        self.artifacts = isinstance(offered, list) and ARTIFACTS in offered
        capabilities = BASE_CAPABILITIES + ([ARTIFACTS] if self.artifacts else [])
        result = {"protocol": 1, "worker": WORKER, "capabilities": capabilities, "provides": {"tools": TOOLS}}
        self.output.send({"v": 1, "id": request["id"], "result": result})

    def invoke(self, request):
        handler = HANDLERS.get(request.get("capability"))
        if handler is None:
            self.output.reply(
                request["id"],
                error={
                    "code": "unsupported_capability",
                    "message": "this worker does not provide %s" % request.get("capability"),
                    "data": {"capability": request.get("capability")},
                },
            )
            return
        deadline_ms = request.get("deadline_ms")
        if not isinstance(request.get("args"), dict) or not isinstance(deadline_ms, int) or isinstance(deadline_ms, bool):
            self.output.reply(request["id"], error={"code": "invalid_message", "message": "invoke needs args and deadline_ms", "data": {"path": "/args"}})
            return
        call = Call(request["id"], deadline_ms, self.requests if self.artifacts else None)
        with self.lock:
            self.calls[call.id] = call
        thread = threading.Thread(target=self.serve, args=(call, handler, request), daemon=True)
        self.threads = [running for running in self.threads if running.is_alive()]
        self.threads.append(thread)
        thread.start()

    def serve(self, call, handler, request):
        try:
            workspace = Workspace(request)
            key = Records.key(request, workspace.revision)
            record = self.records.get(key)
            if record is not None:
                say("%s %s: answered from the record of effect %s" % (request["capability"], call.id, request["effect"]))
                value, evidence = record["value"], record.get("evidence")
            else:
                value, evidence = handler(call, request, workspace)
                self.records.put(key, {"value": value, "evidence": evidence})
            call.check()
            self.output.reply(call.id, value=value, evidence=evidence)
        except Cancelled:
            say("%s cancelled" % call.id)
        except Failure as failure:
            if not call.cancelled.is_set():
                self.output.reply(call.id, error=failure.error())
        except Exception as error:  # A bug of this worker: report it, keep serving.
            say("%s failed: %r" % (call.id, error))
            if not call.cancelled.is_set():
                self.output.reply(call.id, error={"code": "internal", "message": "the parity worker failed: %s" % type(error).__name__})
        finally:
            with self.lock:
                self.calls.pop(call.id, None)

    def cancel(self, request):
        with self.lock:
            call = self.calls.get(request["id"])
        if call is not None:
            call.cancel()

    def handle(self, line):
        try:
            request = json.loads(line.decode("utf-8"))
        except (UnicodeDecodeError, ValueError) as error:
            say("a line that is not JSON: %s" % error)
            return
        if not isinstance(request, dict) or not isinstance(request.get("id"), str):
            say("a message without a string id")
            return
        op = request.get("op")
        version = request.get("v")
        if version != 1 or isinstance(version, bool):
            if op != "cancel":
                self.output.reply(
                    request["id"],
                    error={
                        "code": "unsupported_version",
                        "message": "this worker speaks protocol version 1 only",
                        "data": {"received": version, "supported": {"min": 1, "max": 1}},
                    },
                )
            return
        if op is None and ("result" in request or "error" in request) and self.requests.answer(request):
            return
        if op == "hello":
            self.hello(request)
        elif op == "invoke":
            self.invoke(request)
        elif op == "cancel":
            self.cancel(request)
        elif op == "decide" or (op is None and "event" in request):
            self.output.reply(
                request["id"],
                error={"code": "unsupported_capability", "message": "this worker provides no controller", "data": {"capability": "controller"}},
            )
        elif op is None:
            self.output.reply(request["id"], error={"code": "invalid_message", "message": "a request needs op", "data": {"path": "/op"}})
        else:
            self.output.reply(request["id"], error={"code": "unsupported_op", "message": "unknown op", "data": {"op": op}})

    def serve_forever(self):
        for line in sys.stdin.buffer:
            line = line.rstrip(b"\n")
            if line:
                self.handle(line)
        # End of input: stop what still runs and leave.
        self.requests.end()
        with self.lock:
            calls = list(self.calls.values())
        for call in calls:
            call.cancel()
        for thread in self.threads:
            thread.join(timeout=5)


if __name__ == "__main__":
    Worker().serve_forever()
