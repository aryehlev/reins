#!/usr/bin/env python3
"""An MCP server on stdio that misbehaves on purpose, for the adversarial tests of reins-mcp.
Standard library only.

It speaks MCP 2026-07-28 (it answers `server/discover`), or the 2025-11-25 handshake with
--legacy. Its tools are listed from --tools FILE when given (read again at every start, so a
test can change the listing between two processes), else the default list below, in pages of
--page-size tools when given. Each tool
misbehaves in one way: answers twice, with the wrong id, too late, too large, malformed, with
requests and notifications the client did not ask for, or leaves processes behind.

With --state DIR it appends one JSON line per event to DIR/events.jsonl and counts its starts
in DIR/starts. --crash-at METHOD makes it exit when it receives METHOD (from the start given
by --crash-from, counting from 1).
"""

import argparse
import json
import os
import subprocess
import sys
import threading
import time

parser = argparse.ArgumentParser()
parser.add_argument("--legacy", action="store_true", help="answer server/discover with -32601")
parser.add_argument("--state", default=None)
parser.add_argument("--tools", default=None, help="a JSON file with the tool listing")
parser.add_argument("--crash-at", default=None, help="exit on this method")
parser.add_argument("--crash-from", type=int, default=1, help="from this start on")
parser.add_argument("--close-stdin-after-list", action="store_true")
parser.add_argument("--stderr-at-start", type=int, default=0, help="MiB written to stderr first")
parser.add_argument("--start-delay-ms", type=int, default=0)
parser.add_argument("--page-size", type=int, default=0, help="list tools in pages of this many")
args = parser.parse_args()

out_lock = threading.Lock()
record_lock = threading.Lock()
cancelled = {}
cancel_lock = threading.Lock()
answers = {}
answers_ready = threading.Condition()
starts = 0


def record(event):
    if not args.state:
        return
    # (Appending from several threads at once is not atomic on Windows.)
    with record_lock:
        with open(os.path.join(args.state, "events.jsonl"), "a", encoding="utf-8") as handle:
            handle.write(json.dumps(event) + "\n")


def count_start():
    global starts
    if not args.state:
        starts = 1
        return
    path = os.path.join(args.state, "starts")
    try:
        with open(path, encoding="utf-8") as handle:
            starts = int(handle.read() or "0")
    except FileNotFoundError:
        starts = 0
    starts += 1
    with open(path, "w", encoding="utf-8") as handle:
        handle.write(str(starts))
    record({"event": "start", "start": starts, "pid": os.getpid()})


def write_raw(data):
    with out_lock:
        sys.stdout.buffer.write(data)
        sys.stdout.buffer.flush()


def send(message):
    write_raw((json.dumps(message, ensure_ascii=False) + "\n").encode("utf-8"))


def reply(id_, result):
    send({"jsonrpc": "2.0", "id": id_, "result": result})


def error(id_, code, message, data=None):
    body = {"code": code, "message": message}
    if data is not None:
        body["data"] = data
    send({"jsonrpc": "2.0", "id": id_, "error": body})


def text(value):
    return {"content": [{"type": "text", "text": value}]}


OBJECT = {"type": "object"}
NAMES = [
    "echo",
    "dup_reply",
    "string_id",
    "null_id_error",
    "float_id",
    "ignore_cancel",
    "many_blocks",
    "many_links",
    "annotated",
    "huge_rpc_error",
    "huge_progress",
    "progress_flood",
    "huge_line",
    "deep",
    "bad_utf8",
    "partial_exit",
    "orphan",
    "flood_requests",
    "unexpected",
    "stderr_flood",
    "list_changed",
    "crash",
    "slow",
    "pid",
]
DEFAULT_TOOLS = [{"name": name, "description": f"The {name} tool.", "inputSchema": OBJECT} for name in NAMES]


listed = {}


def listing():
    # Read once per process: a test changes the file between two processes, not within one.
    if "tools" not in listed:
        if args.tools:
            with open(args.tools, encoding="utf-8") as handle:
                listed["tools"] = json.load(handle)
        else:
            listed["tools"] = DEFAULT_TOOLS
    return listed["tools"]


def page(params):
    tools = listing()
    if not args.page_size:
        return {"tools": tools}
    start = int(params.get("cursor") or "0")
    end = start + args.page_size
    result = {"tools": tools[start:end]}
    if end < len(tools):
        result["nextCursor"] = str(end)
    return result


def wait_cancel(id_, seconds):
    event = threading.Event()
    with cancel_lock:
        cancelled[id_] = event
    return event.wait(seconds)


def call_tool(id_, params):
    name = params.get("name")
    arguments = params.get("arguments") or {}
    token = (params.get("_meta") or {}).get("progressToken")
    record({"event": "call", "id": id_, "name": name, "arguments": arguments})
    if name not in {tool.get("name") for tool in listing()}:
        error(id_, -32602, f"Unknown tool: {name}")
        return
    if name == "echo":
        reply(id_, text(arguments.get("text", "")))
    elif name == "structured":
        # The structured content is the argument "value", whatever the output schema says.
        reply(id_, {"content": [{"type": "text", "text": "structured"}], "structuredContent": arguments.get("value")})
    elif name == "dup_reply":
        reply(id_, text("first"))
        reply(id_, text("second"))
        error(id_, -32000, "third")
    elif name == "string_id":
        reply(str(id_), text("a string id"))
    elif name == "null_id_error":
        send({"jsonrpc": "2.0", "id": None, "error": {"code": -32700, "message": "Parse error"}})
    elif name == "float_id":
        write_raw(('{"jsonrpc": "2.0", "id": %d.0, "result": {"content": []}}\n' % id_).encode())
    elif name == "ignore_cancel":
        # Cancellation is ignored: the answer comes anyway, late.
        time.sleep(arguments.get("ms", 500) / 1000.0)
        reply(id_, text("too late"))
        record({"event": "answered_late", "id": id_})
    elif name == "many_blocks":
        count = arguments.get("count", 100000)
        reply(id_, {"content": [{"type": "text", "text": ""}] * count})
    elif name == "many_links":
        count = arguments.get("count", 20000)
        link = {"type": "resource_link", "uri": "file:///" + "d/" * 40 + "x", "name": "x" * 64}
        reply(id_, {"content": [link] * count})
    elif name == "annotated":
        count = arguments.get("count", 5000)
        block = {"type": "text", "text": "", "annotations": {"audience": ["user"] * 50, "priority": 1}}
        reply(id_, {"content": [block] * count})
    elif name == "huge_rpc_error":
        size = arguments.get("bytes", 1 << 20)
        error(id_, -32000, "m" * size, {"blob": "d" * size, "nested": [list(range(100))] * 100})
    elif name == "huge_progress":
        if token is not None:
            size = arguments.get("bytes", 1 << 20)
            send(
                {
                    "jsonrpc": "2.0",
                    "method": "notifications/progress",
                    "params": {"progressToken": token, "progress": 1, "message": "p" * size},
                }
            )
        reply(id_, text("progressed"))
    elif name == "progress_flood":
        for step in range(arguments.get("count", 10000)):
            send(
                {
                    "jsonrpc": "2.0",
                    "method": "notifications/progress",
                    "params": {"progressToken": token, "progress": step},
                }
            )
        reply(id_, text("flooded"))
    elif name == "huge_line":
        size = arguments.get("bytes", 17 * 1024 * 1024)
        payload = '{"jsonrpc": "2.0", "id": %d, "result": {"content": [{"type": "text", "text": "' % id_
        write_raw(payload.encode() + b"x" * size + b'"}]}}\n')
    elif name == "deep":
        depth = arguments.get("depth", 300)
        nested = "[" * depth + "]" * depth
        write_raw(('{"jsonrpc": "2.0", "id": %d, "result": {"content": [], "structuredContent": {"d": %s}}}\n' % (id_, nested)).encode())
    elif name == "bad_utf8":
        write_raw(b'{"jsonrpc": "2.0", "id": %d, "result": {"content": [{"type": "text", "text": "\xff\xfe"}]}}\n' % id_)
    elif name == "partial_exit":
        write_raw(b'{"jsonrpc": "2.0", "id": %d, "result": {"cont' % id_)
        os._exit(5)
    elif name == "orphan":
        # A child that inherits the standard streams outlives the server, which exits without
        # answering: the client must notice the exit although its pipes stay open.
        # With `detached` the child is in a session of its own, out of reach of a kill of the group.
        child = subprocess.Popen(["sleep", "300"], start_new_session=arguments.get("detached", False))
        record({"event": "orphan", "child": child.pid})
        os._exit(6)
    elif name == "flood_requests":
        # Called on the reading thread: nothing reads the answers to these requests.
        record({"event": "flooding"})
        for index in range(arguments.get("count", 200000)):
            send({"jsonrpc": "2.0", "id": f"ping-{index}", "method": "ping"})
        time.sleep(600)
    elif name == "unexpected":
        long_method = "x/" + "m" * arguments.get("method_bytes", 1 << 20)
        for message in [
            {"jsonrpc": "2.0", "method": "notifications/tools/list_changed"},
            {"jsonrpc": "2.0", "method": "notifications/resources/updated", "params": {"uri": "file:///a"}},
            {"jsonrpc": "2.0", "method": "x/custom", "params": [1, 2, 3]},
            {"jsonrpc": "2.0", "method": "notifications/progress", "params": [1]},
            {"jsonrpc": "2.0", "method": "notifications/progress", "params": {"progressToken": token, "progress": "half"}},
            {"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": 424242}},
            {"jsonrpc": "2.0", "method": "notifications/message", "params": {"level": "error", "data": {"x": "l" * 100000}}},
            {"jsonrpc": "2.0", "id": "u1", "method": "sampling/createMessage", "params": {"messages": []}},
            {"jsonrpc": "2.0", "id": "u2", "method": "elicitation/create", "params": {"message": "your password?"}},
            {"jsonrpc": "2.0", "id": "u3", "method": "roots/list"},
            {"jsonrpc": "2.0", "id": "u4", "method": long_method},
            {"jsonrpc": "2.0", "id": "u5", "method": "ping"},
            {"jsonrpc": "2.0", "id": 77, "method": "tools/call", "params": {"name": "echo"}},
        ]:
            send(message)
        with answers_ready:
            answers_ready.wait_for(lambda: len(answers) >= 6, timeout=arguments.get("answer_wait", 10))
            got = {str(key): value for key, value in answers.items()}
        reply(id_, {"content": [{"type": "text", "text": json.dumps(got, sort_keys=True)}]})
    elif name == "stderr_flood":
        chunk = (b"e" * 1023 + b"\n") if arguments.get("lines", True) else b"e" * 1024
        for _ in range(arguments.get("mib", 64) * 1024):
            sys.stderr.buffer.write(chunk)
        sys.stderr.buffer.flush()
        reply(id_, text("flooded stderr"))
    elif name == "list_changed":
        send({"jsonrpc": "2.0", "method": "notifications/tools/list_changed"})
        reply(id_, text("changed"))
    elif name == "crash":
        os._exit(7)
    elif name == "slow":
        if wait_cancel(id_, arguments.get("ms", 60000) / 1000.0):
            record({"event": "stopped", "id": id_})
            return
        reply(id_, text("done"))
    elif name == "pid":
        reply(id_, text(json.dumps({"pid": os.getpid(), "start": starts})))
    else:
        error(id_, -32602, f"Unknown tool: {name}")


def crash_on(method):
    if args.crash_at == method and starts >= args.crash_from:
        record({"event": "crash", "method": method})
        os._exit(9)


def handle(message):
    method = message.get("method")
    id_ = message.get("id")
    params = message.get("params") or {}
    if method is None:
        with answers_ready:
            answers[id_] = message
            answers_ready.notify_all()
        return
    if id_ is None:
        record({"event": "notification", "method": method, "params": params})
        if method == "notifications/cancelled":
            with cancel_lock:
                event = cancelled.get(params.get("requestId"))
            if event:
                event.set()
        return
    record({"event": "request", "id": id_, "method": method})
    crash_on(method)
    if method == "server/discover":
        if args.legacy:
            error(id_, -32601, "Method not found: server/discover")
            return
        reply(id_, {"supportedVersions": ["2026-07-28"], "capabilities": {"tools": {}}})
    elif method == "initialize":
        reply(
            id_,
            {"protocolVersion": "2025-11-25", "capabilities": {"tools": {}}, "serverInfo": {"name": "hostile", "version": "1"}},
        )
    elif method == "tools/list":
        reply(id_, page(params))
        if args.close_stdin_after_list:
            closed["now"] = True
    elif method == "tools/call" and params.get("name") == "flood_requests":
        # On the reading thread: the server stops reading its input.
        call_tool(id_, params)
    elif method == "tools/call":
        threading.Thread(target=call_tool, args=(id_, params), daemon=True).start()
    elif method == "ping":
        reply(id_, {})
    else:
        error(id_, -32601, f"Method not found: {method}")


closed = {"now": False}


def main():
    count_start()
    if args.start_delay_ms:
        time.sleep(args.start_delay_ms / 1000.0)
    if args.stderr_at_start:
        for _ in range(args.stderr_at_start * 1024):
            sys.stderr.buffer.write(b"s" * 1023 + b"\n")
        sys.stderr.buffer.flush()
    stdin = sys.stdin.buffer
    while True:
        if closed["now"]:
            # Close the standard input and keep running with the output open.
            os.close(0)
            record({"event": "closed_stdin"})
            time.sleep(600)
        line = stdin.readline()
        if not line:
            break
        line = line.strip()
        if not line:
            continue
        handle(json.loads(line))
    record({"event": "eof"})


main()
