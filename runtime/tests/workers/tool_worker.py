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

With the variable WORKER_GATE set to a port of 127.0.0.1, each process of the worker connects to
it when it reads `hello`, answers once it read a byte from it, and keeps the connection until it
ends, so that a test knows when a process starts and when it is gone.

With the variable WORKER_HOLD set, the worker never answers a `decide` and also provides the
controllers `hold` and `hold_signal` (revision 1.4). When its capabilities name `provide`, or
when WORKER_HOLD is `always` (a worker that breaks the schema), `hold_signal` declares the
capability `signal` as its own (protocol section 3.2).

When that list names the worker capability `policies` (revision 1.4), the worker also provides
the policies `review` and `silent`:

* `policy:review` allows the tool `pid`, defers `environment` to an approval, and denies every
  other tool;
* `policy:silent` never answers.

When it names `provide` (revision 1.4, section 7.9), the worker also provides the context
builder `ctx`, which puts the message "Context from the test worker." before the model action's
messages and reports one item, and the observer `watch`, which answers every batch with `{}`
(the batches are in the log).

When it names `artifacts` (revision 1.4, section 7.10), the worker also provides, each sending
the runtime the requests `artifact` and `put_artifact` and answering with their replies:

* the tool `save`, which puts `args.content` (kind `args.kind`, default `text`) naming its own
  call, then reads the artifact back: `{"put": reply, "read": reply}`;
* the tool `peek`, which reads `args.ref` (with `run`, `offset`, `limit` when given; with
  `args.reversed`, the reverse of that string, which is then not in its arguments) naming its
  own call, or `args.invoke` when given: `{"read": reply}`;
* the tool `flood`, which puts an artifact of 8 KiB, then writes `args.count` `artifact`
  requests for it (each padded with an `x_pad` member of `args.pad` bytes) without reading its
  input, its output in non-blocking mode; when no byte could be written for a second it logs
  `{"flood_blocked": <bytes written>}`, and when none could be for `args.stall_ms` (the runtime
  stopped reading it) it notes how many bytes it had written and then reads the replies while it
  writes the rest: `{"count", "bytes", "stalled_after", "results", "errors"}`;
* the model `look`, which reads `args.ref` naming its own call and answers a chat reply whose
  text is the JSON of the reply;
* the controller `reader`, which saves an artifact with the tool `save`, then in its next
  decision reads the artifact named in the tool's value and `input.x` and tries a put, each
  naming the decide request, has the tool `peek` read the artifact by `reversed`, and finishes
  with `{"ref", "read", "x", "put", "hidden"}`: the replies.
"""

import json
import os
import socket
import sys
import threading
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
if "provide" in CAPABILITIES:
    PROVIDES["context_builders"] = [{"name": "ctx"}]
    PROVIDES["observers"] = [{"name": "watch"}]
# WORKER_ASK_ANYWAY: the artifact tools without the capability (a worker that breaks the rule).
if "artifacts" in CAPABILITIES or os.environ.get("WORKER_ASK_ANYWAY"):
    TOOLS += [tool("save"), tool("peek"), tool("flood")]
    PROVIDES["models"].append({"name": "look"})
    PROVIDES["controllers"].append({"name": "reader"})
GATE = os.environ.get("WORKER_GATE")
HOLD = os.environ.get("WORKER_HOLD")
if HOLD is not None:
    signalling = {"name": "hold_signal"}
    if "provide" in CAPABILITIES or HOLD == "always":
        signalling["capabilities"] = ["signal"]
    PROVIDES["controllers"] += [{"name": "hold"}, signalling]


def log(message):
    with open(WORKER_LOG, "a", encoding="utf-8") as file:
        file.write(json.dumps({"pid": os.getpid(), "message": message}) + "\n")


def send(message):
    sys.stdout.write(json.dumps(message) + "\n")
    sys.stdout.flush()


def value(request, result):
    send({"v": 1, "id": request["id"], "value": result})


# Messages read while waiting for the reply to one of the worker's own requests.
PENDING = []
ASKED = [0]


def ask(op, params):
    """Send the runtime the request `op` and wait for its reply (an object with `result` or
    `error`); what else arrives meanwhile is handled afterwards."""
    ASKED[0] += 1
    rid = "w%d" % ASKED[0]
    send({"v": 1, "id": rid, "op": op, "params": params})
    while True:
        line = sys.stdin.readline()
        if not line:
            sys.exit(0)
        message = json.loads(line)
        if message.get("id") == rid and "op" not in message:
            return message
        PENDING.append(message)


def chat(text):
    return {"text": text, "tool_calls": [], "stop": "end", "usage": {"input_tokens": 1, "output_tokens": 1}}


def invoke(request):
    capability = request["capability"]
    if capability == "context:ctx":
        assembled = dict(request["args"]["args"])
        first = {"role": "user", "content": "Context from the test worker."}
        assembled["messages"] = [first] + list(assembled.get("messages", []))
        items = [{"source": "worker", "ref": "tool_worker", "bytes": 29, "tokens": 5, "selected": True}]
        return value(request, {"args": assembled, "items": items, "tokens": 5})
    if capability == "observer:watch":
        return value(request, {})
    if capability == "model:look":
        answer = ask("artifact", {"invoke": request["id"], "ref": request["args"].get("ref", "none")})
        return value(request, chat(json.dumps(answer, sort_keys=True)))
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
    if name == "save":
        args = request.get("args") or {}
        put = {"invoke": request["id"], "kind": args.get("kind", "text"), "content": args.get("content", "")}
        for member in ("encoding", "media_type"):
            if member in args:
                put[member] = args[member]
        answer = {"put": ask("put_artifact", put)}
        if "result" in answer["put"]:
            reference = answer["put"]["result"]["ref"]
            answer["read"] = ask("artifact", {"invoke": request["id"], "ref": reference})
        return value(request, answer)
    if name == "flood":
        return flood(request)
    if name == "peek":
        args = request.get("args") or {}
        params = {"invoke": args.get("invoke", request["id"])}
        for member in ("ref", "run", "offset", "limit"):
            if member in args:
                params[member] = args[member]
        if "reversed" in args:
            params["ref"] = args["reversed"][::-1]
        return value(request, {"read": ask("artifact", params)})
    if name == "progress":
        send({"v": 1, "id": request["id"], "delta": {"step": 1}})
        send({"v": 1, "id": request["id"], "delta": {"step": 2}})
        return value(request, {"steps": 2})
    send({"v": 1, "id": request["id"], "error": {"code": "not_found", "message": "no such tool"}})
    return None


def flood(request):
    """The tool `flood` (see the module's documentation)."""
    args = request.get("args") or {}
    count = int(args.get("count", 100))
    pad = "p" * int(args.get("pad", 0))
    stall = float(args.get("stall_ms", 2000)) / 1000.0
    put = ask("put_artifact", {"invoke": request["id"], "kind": "text", "content": "a" * 8192})
    reference = put["result"]["ref"]
    ids = ["f%d" % index for index in range(count)]
    data = "".join(
        json.dumps(
            {
                "v": 1,
                "id": rid,
                "op": "artifact",
                "params": {"invoke": request["id"], "ref": reference, "limit": 8192},
                "x_pad": pad,
            }
        )
        + "\n"
        for rid in ids
    ).encode()
    sys.stdout.flush()
    fd = sys.stdout.fileno()
    written = 0
    stalled_after = None
    blocked_since = None
    noted = False
    os.set_blocking(fd, False)
    try:
        while written < len(data):
            try:
                written += os.write(fd, data[written:])
                blocked_since = None
            except BlockingIOError:
                now = time.monotonic()
                if blocked_since is None:
                    blocked_since = now
                elif now - blocked_since >= stall:
                    stalled_after = written
                    break
                elif now - blocked_since >= 1.0 and not noted:
                    log({"flood_blocked": written})
                    noted = True
                time.sleep(0.01)
    finally:
        os.set_blocking(fd, True)
    wanted = set(ids)
    replies = {}

    def collect():
        while len(replies) < count:
            line = sys.stdin.readline()
            if not line:
                return
            message = json.loads(line)
            if message.get("id") in wanted and "op" not in message:
                replies[message["id"]] = message
            else:
                PENDING.append(message)

    collector = threading.Thread(target=collect)
    collector.start()
    while written < len(data):
        written += os.write(fd, data[written:])
    collector.join()
    errors = {}
    for message in replies.values():
        if "error" in message:
            code = message["error"].get("code", "?")
            errors[code] = errors.get(code, 0) + 1
    answer = {
        "count": count,
        "bytes": len(data),
        "stalled_after": stalled_after,
        "results": sum(1 for message in replies.values() if "result" in message),
        "errors": errors,
    }
    return value(request, answer)


def reader(request):
    """The controller `reader` (see the module's documentation)."""
    state = request.get("state") or {}
    step = state.get("step", 0)
    if step == 0:
        action = {"type": "tool", "name": "save", "args": {"content": "hello artifacts"}}
        state = {"step": 1}
    elif step == 1:
        reference = request["event"]["value"]["put"]["result"]["ref"]
        state = {
            "step": 2,
            "ref": reference,
            "read": ask("artifact", {"invoke": request["id"], "ref": reference}),
            "x": ask("artifact", {"invoke": request["id"], "ref": request["input"]["x"]}),
            "put": ask("put_artifact", {"invoke": request["id"], "kind": "text", "content": "no"}),
        }
        action = {"type": "tool", "name": "peek", "args": {"reversed": reference[::-1]}}
    else:
        output = {key: state[key] for key in ("ref", "read", "x", "put")}
        output["hidden"] = request["event"]["value"]["read"]
        action = {"type": "finish", "output": output}
    send({"v": 1, "id": request["id"], "state": state, "action": action})


def decide(request):
    if request.get("controller") == "reader":
        return reader(request)
    if HOLD is not None:
        return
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
    gate = None
    while True:
        if PENDING:
            message = PENDING.pop(0)
        else:
            line = sys.stdin.readline()
            if not line:
                break
            message = json.loads(line)
        log(message)
        op = message.get("op")
        if op == "hello":
            if GATE is not None:
                gate = socket.create_connection(("127.0.0.1", int(GATE)))
                gate.recv(1)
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
