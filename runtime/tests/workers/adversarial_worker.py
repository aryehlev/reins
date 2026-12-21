#!/usr/bin/env python3
"""A worker that misbehaves, for the runtime's adversarial tests. Standard library only.

    python3 -I adversarial_worker.py

It appends every message it reads to the file named by WORKER_LOG, one JSON object per line
with its process ID, and answers `hello` with the tools below. Each tool misbehaves in one way:

* `stderr` writes bytes that are not UTF-8, a 1 MiB line and 4 MiB of short lines to standard
  error, then answers `{"ok": true}`;
* `deltas` (not idempotent) streams 20 000 deltas, then answers;
* `huge` writes a line longer than the 16 MiB limit without a line feed;
* `noise` writes lines a worker may not send (a `cancel` notification, a request), then
  answers;
* `stall` (not idempotent) never answers and ignores `cancel`;
* `spawn` starts a process that sleeps for 300 s and answers with its process ID; with
  `{"inherit": true}` the process keeps the worker's standard output open, and with
  `{"setsid": true}` it runs in a session (and process group) of its own;
* `exit` (not idempotent) exits at once without an answer;
* `pid` answers with the worker's process ID;
* `surrogate` answers with a value whose string holds an unpaired surrogate escape, which
  Python's `json.dumps` writes for a string decoded with `surrogateescape`.

With WORKER_IGNORE_EOF set, the worker keeps running after its input ends.
"""

import json
import os
import subprocess
import sys
import time

WORKER_LOG = os.environ["WORKER_LOG"]


def tool(name, idempotent=True):
    return {
        "name": name,
        "description": "A tool of the adversarial worker.",
        "input_schema": {"type": "object"},
        "effects": [],
        "idempotent": idempotent,
    }


TOOLS = [
    tool("stderr"),
    tool("deltas", idempotent=False),
    tool("huge"),
    tool("noise"),
    tool("stall", idempotent=False),
    tool("spawn"),
    tool("exit", idempotent=False),
    tool("pid"),
    tool("surrogate"),
]


def log(message):
    with open(WORKER_LOG, "a", encoding="utf-8") as file:
        file.write(json.dumps({"pid": os.getpid(), "message": message}) + "\n")


def send(message):
    sys.stdout.write(json.dumps(message) + "\n")
    sys.stdout.flush()


def value(request, result):
    send({"v": 1, "id": request["id"], "value": result})


def invoke(request):
    name = request["capability"].split(":", 1)[1]
    if name == "stderr":
        err = sys.stderr.buffer
        err.write(b"not UTF-8: \xff\xfe\xc3\n")
        err.write(b"x" * (1 << 20) + b"\n")
        for index in range(1 << 16):
            err.write(b"line %06d of the flood on standard error\n" % index)
        err.write(b"the last line has no line feed")
        err.flush()
        return value(request, {"ok": True})
    if name == "deltas":
        for index in range(20000):
            sys.stdout.write(json.dumps({"v": 1, "id": request["id"], "delta": {"n": index}}) + "\n")
        sys.stdout.flush()
        return value(request, {"deltas": 20000})
    if name == "huge":
        sys.stdout.write("{" + " " * (17 << 20))
        sys.stdout.flush()
        return None
    if name == "noise":
        send({"v": 1, "op": "cancel", "id": "nothing-to-cancel"})
        send({"v": 1, "id": "w-req", "op": "hello", "params": {}})
        return value(request, {"ok": True})
    if name == "stall":
        return None
    if name == "spawn":
        inherit = request.get("args", {}).get("inherit", False)
        child = subprocess.Popen(
            [sys.executable, "-I", "-c", "import time; time.sleep(300)"],
            stdin=subprocess.DEVNULL,
            stdout=None if inherit else subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            start_new_session=request.get("args", {}).get("setsid", False),
        )
        return value(request, {"pid": child.pid})
    if name == "exit":
        os._exit(3)
    if name == "pid":
        return value(request, {"pid": os.getpid()})
    if name == "surrogate":
        return value(request, {"name": b"caf\xe9".decode("utf-8", "surrogateescape")})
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
                "worker": {"name": "adversarial-worker", "version": "0.0.1"},
                "capabilities": [],
                "provides": {"tools": TOOLS},
            }
            send({"v": 1, "id": message["id"], "result": result})
        elif op == "invoke":
            invoke(message)
    if os.environ.get("WORKER_IGNORE_EOF"):
        while True:
            time.sleep(60)


if __name__ == "__main__":
    main()
