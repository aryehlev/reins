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
* `tool:parent_environment` with whether `/proc/<parent>/environ` (the runtime's environment)
  could be read and, if so, the *names* of the variables in it (never their values);
* `model:echo` with its arguments and options.

A `cancel` notification is logged and not answered.
"""

import json
import os
import sys
import time

WORKER_LOG = os.environ["WORKER_LOG"]
MARKER = WORKER_LOG + ".flaky"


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
PROVIDES = {"tools": TOOLS, "models": [{"name": "echo"}]}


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
        try:
            with open("/proc/%d/environ" % os.getppid(), "rb") as file:
                entries = file.read().split(b"\0")
        except OSError as error:
            return value(request, {"readable": False, "error": error.strerror or str(error)})
        names = sorted({entry.split(b"=", 1)[0].decode("utf-8", "replace") for entry in entries if entry})
        return value(request, {"readable": True, "names": names})
    if name == "progress":
        send({"v": 1, "id": request["id"], "delta": {"step": 1}})
        send({"v": 1, "id": request["id"], "delta": {"step": 2}})
        return value(request, {"steps": 2})
    send({"v": 1, "id": request["id"], "error": {"code": "not_found", "message": "no such tool"}})
    return None


def main():
    for line in sys.stdin:
        message = json.loads(line)
        log(message)
        op = message.get("op")
        if op == "hello":
            result = {
                "protocol": 1,
                "worker": {"name": "runtime-test-worker", "version": "0.0.1"},
                "capabilities": [],
                "provides": PROVIDES,
            }
            send({"v": 1, "id": message["id"], "result": result})
        elif op == "invoke":
            invoke(message)


if __name__ == "__main__":
    main()
