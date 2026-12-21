#!/usr/bin/env python3
"""A tool and model worker for the runtime's tests. Standard library only.

    python3 -I tool_worker.py

It appends every message it reads to the file named by the variable WORKER_LOG, one JSON
object per line with its process ID, and answers (protocol sections 3 and 7):

* `tool:environment` with the worker's environment variables;
* `tool:pid` with its process ID;
* `tool:crash` (declared not idempotent) by exiting without an answer;
* `tool:flaky` (declared idempotent) by exiting without an answer 50 ms after the request the
  first time, which a marker file next to WORKER_LOG records, and by answering afterwards;
* `tool:die` (declared idempotent) by exiting without an answer, every time;
* `tool:hang` never;
* `tool:garbage` with a line that is not JSON;
* `tool:progress` with two deltas and then the value;
* `tool:parent_environment` with whether `/proc/<parent>/environ` could be read and, if so, the
  *names* of the variables in it (never their values); when the parent is the runtime's
  launcher (`--launch` in its command line), also `launcher: true` and the same for the
  runtime, the launcher's parent, under `runtime`;
* `model:echo` with its arguments and options;
* `decide` of the controller `flaky` by exiting without an answer 50 ms after the request the
  first time, which a second marker file records, and afterwards by finishing with the request's
  `deadline_ms` (null when it has none) as the output.

The worker lists the capabilities in the variable WORKER_CAPABILITIES, separated by commas (none
when it is not set). A `cancel` notification is logged and not answered.

When that list names the worker capability `policies` (revision 1.4), the worker also provides
the policies `review` and `silent`:

* `policy:review` allows the tool `pid`, defers `environment` to an approval, and denies every
  other tool;
* `policy:silent` never answers.
"""

import json
import os
import socket
import sys
import time

WORKER_LOG = os.environ["WORKER_LOG"]
MARKER = WORKER_LOG + ".flaky"
CONTROLLER_MARKER = WORKER_LOG + ".flaky-controller"
CAPABILITIES = [name for name in os.environ.get("WORKER_CAPABILITIES", "").split(",") if name]


def environment_of(pid):
    """Whether /proc/<pid>/environ could be read and, if so, the names in it (never values)."""
    try:
        with open("/proc/%d/environ" % pid, "rb") as file:
            entries = file.read().split(b"\0")
    except OSError as error:
        return {"readable": False, "error": error.strerror or str(error)}
    names = sorted({entry.split(b"=", 1)[0].decode("utf-8", "replace") for entry in entries if entry})
    return {"readable": True, "names": names}


def command_line_of(pid):
    try:
        with open("/proc/%d/cmdline" % pid, "rb") as file:
            return file.read().split(b"\0")
    except OSError:
        return []


def parent_of(pid):
    with open("/proc/%d/stat" % pid, "rb") as file:
        return int(file.read().rsplit(b")", 1)[1].split()[1])


def tool(name, idempotent=True):
    return {
        "name": name,
        "description": "A tool of the test worker.",
        "input_schema": {"type": "object"},
        "effects": [],
        "idempotent": idempotent,
    }


TOOLS = [
    tool("environment"),
    tool("pid"),
    tool("crash", idempotent=False),
    tool("flaky"),
    tool("die"),
    tool("hang"),
    tool("garbage"),
    tool("progress"),
    tool("parent_environment"),
]
# Containment (revision 1.4): with WORKER_SANDBOX set, the tool `where` answers whether the
# worker runs in the sandbox (its network namespace is not WORKER_OUTSIDE_NET) and its process
# ID; with `declare` the worker also declares the tool `boxed` (isolation sandbox), which answers
# the same; with `differ` it does, and outside the sandbox it declares a tool `outside` too (a
# worker whose hello changes in the sandbox). Each start is logged with where it runs. Both tools
# also try what their arguments ask: `write` (paths: append a line to each, answered under
# `written` with true or the error) and `connect` (paths of Unix sockets: connect to each,
# answered under `connected` the same way).
SANDBOX = os.environ.get("WORKER_SANDBOX")


def sandboxed():
    outside = os.environ.get("WORKER_OUTSIDE_NET")
    return outside is not None and os.readlink("/proc/self/ns/net") != outside


if SANDBOX is not None:
    TOOLS.append(tool("where"))
    if SANDBOX in ("declare", "differ"):
        TOOLS.append(dict(tool("boxed"), isolation="sandbox"))
    if SANDBOX == "differ" and not sandboxed():
        TOOLS.append(tool("outside"))
PROVIDES = {"tools": TOOLS, "models": [{"name": "echo"}], "controllers": [{"name": "flaky"}]}
if "policies" in CAPABILITIES:
    PROVIDES["policies"] = [{"name": "review"}, {"name": "silent"}]


def log(message):
    with open(WORKER_LOG, "a", encoding="utf-8") as file:
        file.write(json.dumps({"pid": os.getpid(), "message": message}) + "\n")


def send(message):
    sys.stdout.write(json.dumps(message) + "\n")
    sys.stdout.flush()


def value(request, result):
    send({"v": 1, "id": request["id"], "value": result})


def invoke(request):
    capability = request["capability"]
    if capability == "model:echo":
        return value(request, {"args": request["args"], "options": request.get("options")})
    if capability == "policy:silent":
        return None
    if capability == "policy:review":
        tool_name = request["args"]["tool"]
        if tool_name == "pid":
            return value(request, {"decision": "allow", "reason": "review allows pid"})
        if tool_name == "environment":
            return value(request, {"decision": "defer", "reason": "review asks a person"})
        return value(request, {"decision": "deny", "reason": "review denies " + tool_name})
    name = capability.split(":", 1)[1]
    if name == "environment":
        return value(request, dict(os.environ))
    if name == "pid":
        return value(request, {"pid": os.getpid()})
    if name in ("crash", "die"):
        sys.exit(3)
    if name == "flaky":
        if not os.path.exists(MARKER):
            with open(MARKER, "w", encoding="utf-8") as file:
                file.write("crashed once\n")
            time.sleep(0.05)
            sys.exit(3)
        return value(request, {"attempt": 2})
    if name == "hang":
        return None
    if name == "garbage":
        sys.stdout.write("this is not JSON\n")
        sys.stdout.flush()
        return None
    if name == "parent_environment":
        parent = os.getppid()
        answer = environment_of(parent)
        # Started through the runtime's launcher, the worker's parent is the launcher (the
        # runtime's binary with --launch), and the runtime is the launcher's parent.
        if b"--launch" in command_line_of(parent):
            answer["launcher"] = True
            answer["runtime"] = environment_of(parent_of(parent))
        return value(request, answer)
    if name in ("where", "boxed"):
        args = request.get("args") or {}
        answer = {"sandboxed": sandboxed(), "pid": os.getpid(), "written": {}, "connected": {}}
        for path in args.get("write", []):
            try:
                with open(path, "a", encoding="utf-8") as file:
                    file.write("written by %d\n" % os.getpid())
                answer["written"][path] = True
            except OSError as error:
                answer["written"][path] = error.strerror or str(error)
        for path in args.get("connect", []):
            client = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            try:
                client.connect(path)
                answer["connected"][path] = True
            except OSError as error:
                answer["connected"][path] = error.strerror or str(error)
            finally:
                client.close()
        return value(request, answer)
    if name == "progress":
        send({"v": 1, "id": request["id"], "delta": {"step": 1}})
        send({"v": 1, "id": request["id"], "delta": {"step": 2}})
        return value(request, {"steps": 2})
    send({"v": 1, "id": request["id"], "error": {"code": "not_found", "message": "no such tool"}})
    return None


def decide(request):
    if not os.path.exists(CONTROLLER_MARKER):
        with open(CONTROLLER_MARKER, "w", encoding="utf-8") as file:
            file.write("crashed once\n")
        time.sleep(0.05)
        sys.exit(3)
    action = {"type": "finish", "output": {"deadline_ms": request.get("deadline_ms")}}
    send({"v": 1, "id": request["id"], "state": {}, "action": action})


def main():
    if SANDBOX is not None:
        log({"started": True, "sandboxed": sandboxed()})
    for line in sys.stdin:
        message = json.loads(line)
        log(message)
        op = message.get("op")
        if op == "hello":
            result = {
                "protocol": 1,
                "worker": {"name": "runtime-test-worker", "version": "0.0.1"},
                "capabilities": CAPABILITIES,
                "provides": PROVIDES,
            }
            send({"v": 1, "id": message["id"], "result": result})
        elif op == "invoke":
            invoke(message)
        elif op == "decide":
            decide(message)


if __name__ == "__main__":
    main()
