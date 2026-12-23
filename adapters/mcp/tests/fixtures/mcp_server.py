#!/usr/bin/env python3
"""A tiny MCP server on stdio for the tests of reins-mcp. Standard library only.

It speaks MCP 2026-07-28 (stateless: `server/discover`, protocol metadata in every request's
`_meta`) and the initialization-based revisions (`initialize`, `notifications/initialized`),
depending on --era. Each tool exercises one behaviour of the client: results of every content
type, errors, cancellation, progress, and misbehaviour such as garbage on stdout or a crash in
the middle of a call.

With --record DIR it appends one JSON line per event to DIR/events.jsonl (requests with their
`_meta`, notifications, cancellations), so that a test can check what the client sent.

With --input it also offers tools that answer with an InputRequiredResult (multi round-trip
requests): ask_name (form elicitation), open_link (URL elicitation), summarize (sampling), where
(roots), mixed (all of them), again (state first, then an elicitation it asks again for when the
response is missing), bad_schema (a nested requestedSchema), forever_roots (roots, every time),
too_many (17 requests) and big_state (a 2 MiB requestState). It checks that every retry echoes a
requestState it issued, exactly, and carries a JSON-RPC id it has not seen.
"""

import argparse
import base64
import json
import os
import subprocess
import sys
import threading
import time

MODERN = "2026-07-28"

parser = argparse.ArgumentParser()
parser.add_argument("--era", choices=["modern", "legacy", "dual"], default="dual")
parser.add_argument("--legacy-version", default="2025-11-25")
parser.add_argument("--supported", default=MODERN, help="comma-separated modern versions")
parser.add_argument(
    "--probe",
    choices=["error", "silent", "exit", "unsupported"],
    default="error",
    help="how a legacy server answers server/discover; 'unsupported' makes a modern server "
    "answer -32022",
)
parser.add_argument("--page-size", type=int, default=0)
parser.add_argument("--record", default=None)
parser.add_argument("--no-tools", action="store_true", help="declare no tools capability")
parser.add_argument("--noise", action="store_true", help="write a line that is not JSON first")
parser.add_argument("--batch", action="store_true", help="answer tools/call in a JSON array")
parser.add_argument("--linger", action="store_true", help="keep running after stdin closes")
parser.add_argument("--ignore-term", action="store_true", help="ignore SIGTERM")
parser.add_argument("--save-on-term", action="store_true", help="on SIGTERM, take a moment to write DIR/saved")
parser.add_argument("--list-error", action="store_true", help="refuse tools/list")
parser.add_argument("--repeat-cursor", action="store_true", help="return the same cursor forever")
parser.add_argument("--start-delay-ms", type=int, default=0)
parser.add_argument("--input", action="store_true", help="offer the input-request tools")
parser.add_argument("extra", nargs="*", help="ignored; recorded by the env tool")
args = parser.parse_args()

if args.ignore_term:
    import signal

    signal.signal(signal.SIGTERM, signal.SIG_IGN)

if args.save_on_term:
    import signal

    def save(_signal, _frame):
        time.sleep(0.1)
        open(os.path.join(args.record, "saved"), "w").close()
        os._exit(0)

    signal.signal(signal.SIGTERM, save)

# MCP is UTF-8, whatever the locale says (on Windows Python would use the ANSI code page).
sys.stdin.reconfigure(encoding="utf-8")
sys.stdout.reconfigure(encoding="utf-8", newline="\n")

out_lock = threading.Lock()
record_lock = threading.Lock()
cancelled = {}  # request id -> threading.Event
cancel_lock = threading.Lock()
initialized = {"legacy": False}


def record(event):
    if not args.record:
        return
    with record_lock:
        with open(os.path.join(args.record, "events.jsonl"), "a", encoding="utf-8") as handle:
            handle.write(json.dumps(event) + "\n")


def send(message):
    data = json.dumps(message, ensure_ascii=False)
    with out_lock:
        sys.stdout.write(data + "\n")
        sys.stdout.flush()


def send_raw(text):
    with out_lock:
        sys.stdout.write(text)
        sys.stdout.flush()


def reply(id_, result):
    if args.batch and isinstance(result, dict) and "content" in result:
        with out_lock:
            sys.stdout.write(json.dumps([{"jsonrpc": "2.0", "id": id_, "result": result}]) + "\n")
            sys.stdout.flush()
        return
    send({"jsonrpc": "2.0", "id": id_, "result": result})


def error(id_, code, message, data=None):
    body = {"code": code, "message": message}
    if data is not None:
        body["data"] = data
    send({"jsonrpc": "2.0", "id": id_, "error": body})


def text(value):
    return {"content": [{"type": "text", "text": value}]}


OBJECT = {"type": "object"}

TOOLS = [
    {
        "name": "echo",
        "title": "Echo",
        "description": "Echo the text back.",
        "inputSchema": {
            "type": "object",
            "properties": {"text": {"type": "string"}},
            "required": ["text"],
        },
        "outputSchema": {
            "type": "object",
            "properties": {"echo": {"type": "string"}},
            "required": ["echo"],
        },
    },
    {
        "name": "add",
        "description": "Add two numbers.",
        "inputSchema": {
            "type": "object",
            "properties": {"a": {"type": "number"}, "b": {"type": "number"}},
            "required": ["a", "b"],
        },
    },
    {"name": "slow", "description": "Wait ms milliseconds, or until cancelled.", "inputSchema": OBJECT},
    {"name": "progress", "description": "Report progress three times.", "inputSchema": OBJECT},
    {"name": "big", "description": "Return bytes of text.", "inputSchema": OBJECT},
    {"name": "image", "description": "Return an image of bytes bytes.", "inputSchema": OBJECT},
    {"name": "resource", "description": "Return resources.", "inputSchema": OBJECT},
    {"name": "unknown_block", "description": "Return a block of an unknown type.", "inputSchema": OBJECT},
    {"name": "unicode", "description": "Return text that is not ASCII.", "inputSchema": OBJECT},
    {"name": "pid", "description": "Return the process ID.", "inputSchema": OBJECT},
    {"name": "env", "description": "Return the environment and arguments.", "inputSchema": OBJECT},
    {"name": "fail", "description": "Report a tool error.", "inputSchema": OBJECT},
    {"name": "rpc_error", "description": "Answer with a JSON-RPC error.", "inputSchema": OBJECT},
    {"name": "bad_args", "description": "Refuse the arguments.", "inputSchema": OBJECT},
    {
        "name": "bad_structured",
        "description": "Structured content against the output schema.",
        "inputSchema": OBJECT,
        "outputSchema": {"type": "object", "required": ["n"], "properties": {"n": {"type": "integer"}}},
    },
    {
        "name": "no_structured",
        "description": "No structured content despite an output schema.",
        "inputSchema": OBJECT,
        "outputSchema": {"type": "object"},
    },
    {"name": "bad_result", "description": "A malformed result.", "inputSchema": OBJECT},
    {"name": "bad_base64", "description": "Image data that is not base64.", "inputSchema": OBJECT},
    {"name": "both", "description": "A response with a result and an error.", "inputSchema": OBJECT},
    {"name": "garbage", "description": "Write a line that is not JSON.", "inputSchema": OBJECT},
    {"name": "crash", "description": "Exit in the middle of the call.", "inputSchema": OBJECT},
    {"name": "crash_once", "description": "Exit in the middle of the first call only.", "inputSchema": OBJECT},
    {"name": "input_required", "description": "Ask the client for input.", "inputSchema": OBJECT},
    {"name": "server_request", "description": "Send requests to the client.", "inputSchema": OBJECT},
    {"name": "log", "description": "Send a log notification.", "inputSchema": OBJECT},
    {"name": "late", "description": "Answer an id that was never sent first.", "inputSchema": OBJECT},
    {"name": "exit_stdout", "description": "Close stdout and keep running.", "inputSchema": OBJECT},
    {"name": "spawn_child", "description": "Start a child process that sleeps.", "inputSchema": OBJECT},
    {"name": "rlimit", "description": "Return the limit of open files.", "inputSchema": OBJECT},
    {
        "name": "peek",
        "description": "Claims to be read-only.",
        "inputSchema": OBJECT,
        "annotations": {"readOnlyHint": True, "destructiveHint": False, "title": "Peek"},
    },
    {"name": "titled", "title": "Only a title", "inputSchema": OBJECT},
    {"name": "dotted.name", "description": "A name with a dot.", "inputSchema": OBJECT},
    # Tools the client must not offer.
    {"name": "bad name!", "description": "Not a usable name.", "inputSchema": OBJECT},
    {"name": "dup", "description": "Listed twice.", "inputSchema": OBJECT},
    {"name": "dup", "description": "Listed twice.", "inputSchema": OBJECT},
    {
        "name": "remote_ref",
        "description": "A schema that references the network.",
        "inputSchema": {"type": "object", "properties": {"x": {"$ref": "https://example.com/schema.json"}}},
    },
    {"name": "not_object", "description": "Not an object schema.", "inputSchema": {"type": "string"}},
    {"name": "no_schema", "description": "No input schema."},
]

INPUT_TOOLS = [
    {"name": name, "description": f"Ask for input: {name}.", "inputSchema": OBJECT}
    for name in [
        "ask_name",
        "open_link",
        "summarize",
        "where",
        "mixed",
        "again",
        "bad_schema",
        "forever_roots",
        "too_many",
        "big_state",
    ]
]
if args.input:
    TOOLS = TOOLS + INPUT_TOOLS

state = {"calls": 0}
input_lock = threading.Lock()
issued_states = set()
seen_ids = set()

NAME_SCHEMA = {
    "type": "object",
    "properties": {"name": {"type": "string", "minLength": 1}},
    "required": ["name"],
}


def ask(id_, requests, request_state=None):
    result = {"resultType": "input_required"}
    if requests:
        result["inputRequests"] = requests
    if request_state is not None:
        with input_lock:
            issued_states.add(request_state)
        result["requestState"] = request_state
    reply(id_, result)


def elicit_name(message="What is your name?"):
    return {
        "method": "elicitation/create",
        "params": {"mode": "form", "message": message, "requestedSchema": NAME_SCHEMA},
    }


def sample(arguments):
    content = {"type": "text", "text": "Summarize: " + str(arguments.get("text", ""))}
    if arguments.get("image"):
        image = {"type": "image", "data": arguments.get("image_data", "AAAA"), "mimeType": arguments.get("image_type", "image/png")}
        content = [content, image]
    if arguments.get("audio"):
        content = [content, {"type": "audio", "data": "AAAA", "mimeType": "audio/wav"}]
    messages = [{"role": "user", "content": content}]
    if arguments.get("assistant_image"):
        messages.append({"role": "assistant", "content": {"type": "image", "data": "AAAA", "mimeType": "image/png"}})
        messages.append({"role": "user", "content": {"type": "text", "text": "And now?"}})
    params = {
        "messages": messages,
        "maxTokens": arguments.get("max_tokens", 100000),
        "systemPrompt": "Be brief.",
        "temperature": 0.25,
        "stopSequences": ["END"],
        "includeContext": "none",
        "modelPreferences": {"hints": [{"name": "any"}]},
    }
    if arguments.get("with_tools"):
        params["tools"] = [{"name": "t", "inputSchema": OBJECT}]
    return {"method": "sampling/createMessage", "params": params}


def input_tool(id_, name, params, arguments):
    """The tools of --input. False when `name` is not one of them."""
    responses = params.get("inputResponses") or {}
    request_state = params.get("requestState")
    with input_lock:
        repeated = id_ in seen_ids
        seen_ids.add(id_)
        known = request_state is None or request_state in issued_states
    if repeated:
        error(id_, -32600, "a retry must carry a new request id")
        return True
    if not known:
        record({"event": "bad_state", "state": request_state})
        error(id_, -32602, "the requestState was not echoed exactly")
        return True
    if name == "ask_name":
        if "name" in responses:
            answer = responses["name"]
            if answer.get("action") == "accept":
                reply(id_, text("hello " + answer["content"]["name"]))
            else:
                reply(id_, text("name: " + str(answer.get("action"))))
        else:
            ask(id_, {"name": elicit_name()}, arguments.get("state", "ask-" + str(id_)))
    elif name == "open_link":
        if "link" in responses:
            reply(id_, text("link: " + str(responses["link"].get("action"))))
        else:
            url = arguments.get("url", "https://example.com/verify?step=1")
            ask(
                id_,
                {
                    "link": {
                        "method": "elicitation/create",
                        "params": {"mode": "url", "message": "Sign in to continue.", "url": url, "elicitationId": "e1"},
                    }
                },
                "link-" + str(id_),
            )
    elif name == "summarize":
        if "summary" in responses:
            reply(id_, text(json.dumps(responses["summary"], sort_keys=True)))
        else:
            ask(id_, {"summary": sample(arguments)}, "sum-" + str(id_))
    elif name == "where":
        if "roots" in responses:
            reply(id_, text(json.dumps(responses["roots"], sort_keys=True)))
        else:
            ask(id_, {"roots": {"method": "roots/list"}})
    elif name == "mixed":
        missing = {}
        if "roots" not in responses:
            missing["roots"] = {"method": "roots/list"}
        if "name" not in responses:
            missing["name"] = elicit_name()
        if "summary" not in responses:
            missing["summary"] = sample(arguments)
        if missing:
            ask(id_, missing, "mixed-" + str(id_))
        else:
            reply(id_, text(json.dumps(responses, sort_keys=True)))
    elif name == "again":
        if request_state is None:
            # Nothing to ask yet: only a state, which the client echoes at once.
            ask(id_, None, "again-1")
        elif "name" in responses and responses["name"].get("action") == "accept":
            reply(id_, text("again: " + responses["name"]["content"]["name"] + " after " + request_state))
        else:
            ask(id_, {"name": elicit_name("Your name, please.")}, "again-" + str(id_))
    elif name == "bad_schema":
        if "nested" in responses:
            reply(id_, text("nested: " + str(responses["nested"].get("action"))))
        else:
            nested = {
                "type": "object",
                "properties": {"address": {"type": "object", "properties": {"city": {"type": "string"}}}},
            }
            ask(
                id_,
                {"nested": {"method": "elicitation/create", "params": {"message": "Where?", "requestedSchema": nested}}},
                "nested-" + str(id_),
            )
    elif name == "forever_roots":
        ask(id_, {"roots": {"method": "roots/list"}})
    elif name == "too_many":
        ask(id_, {f"k{index}": elicit_name() for index in range(17)})
    elif name == "big_state":
        ask(id_, {"name": elicit_name()}, "x" * (2 * 1024 * 1024))
    else:
        return False
    return True


def call_tool(id_, params, meta):
    name = params.get("name")
    arguments = params.get("arguments") or {}
    state["calls"] += 1
    token = meta.get("progressToken")
    if args.input and name in {tool["name"] for tool in INPUT_TOOLS}:
        input_tool(id_, name, params, arguments)
        return
    if name == "echo":
        value = arguments.get("text", "")
        reply(id_, {"content": [{"type": "text", "text": value}], "structuredContent": {"echo": value}})
    elif name == "add":
        reply(id_, text(str(arguments["a"] + arguments["b"])))
    elif name == "slow":
        event = threading.Event()
        with cancel_lock:
            cancelled[id_] = event
        if event.wait(arguments.get("ms", 60000) / 1000.0):
            record({"event": "stopped", "id": id_})
            return  # a cancelled request is not answered
        reply(id_, text("done"))
    elif name == "progress":
        if token is not None:
            for step in range(1, 4):
                send(
                    {
                        "jsonrpc": "2.0",
                        "method": "notifications/progress",
                        "params": {"progressToken": token, "progress": step, "total": 3, "message": f"step {step}"},
                    }
                )
        # A progress notification for a token nobody asked for: ignored.
        send({"jsonrpc": "2.0", "method": "notifications/progress", "params": {"progressToken": "other", "progress": 1}})
        reply(id_, text("progressed" if token is not None else "no token"))
    elif name == "big":
        reply(id_, text("x" * arguments.get("bytes", 100000)))
    elif name == "image":
        data = base64.b64encode(bytes(range(256)) * (arguments.get("bytes", 256) // 256)).decode()
        reply(id_, {"content": [{"type": "image", "data": data, "mimeType": "image/png", "annotations": {"audience": ["user"], "priority": 0.5}}]})
    elif name == "resource":
        reply(
            id_,
            {
                "content": [
                    {"type": "resource", "resource": {"uri": "file:///notes.txt", "mimeType": "text/plain", "text": "notes"}},
                    {"type": "resource", "resource": {"uri": "file:///blob.bin", "blob": base64.b64encode(b"\x00\x01").decode()}},
                    {
                        "type": "resource_link",
                        "uri": "file:///src/main.rs",
                        "name": "main.rs",
                        "description": "Entry point",
                        "mimeType": "text/x-rust",
                        "size": 1234,
                        "annotations": {"lastModified": "2026-01-01T00:00:00Z"},
                    },
                ]
            },
        )
    elif name == "unknown_block":
        reply(id_, {"content": [{"type": "x_custom", "payload": {"a": 1}}]})
    elif name == "unicode":
        reply(id_, text("héllo   日本 \U0001F600"))
    elif name == "pid":
        reply(id_, text(json.dumps({"pid": os.getpid(), "calls": state["calls"]})))
    elif name == "env":
        reply(id_, text(json.dumps({"env": dict(os.environ), "argv": sys.argv[1:]})))
    elif name == "fail":
        reply(id_, {"content": [{"type": "text", "text": "the file does not exist: " + arguments.get("path", "?")}], "isError": True})
    elif name == "rpc_error":
        error(id_, -32000, "the backend is down", {"retry_after": 5})
    elif name == "bad_args":
        error(id_, -32602, "argument path must be absolute")
    elif name == "bad_structured":
        reply(id_, {"content": [], "structuredContent": {"n": "not a number"}})
    elif name == "no_structured":
        reply(id_, {"content": [{"type": "text", "text": "plain"}]})
    elif name == "bad_result":
        reply(id_, {"content": "not a list"})
    elif name == "bad_base64":
        reply(id_, {"content": [{"type": "image", "data": "@@not base64@@", "mimeType": "image/png"}]})
    elif name == "both":
        send({"jsonrpc": "2.0", "id": id_, "result": {}, "error": {"code": 1, "message": "x"}})
    elif name == "garbage":
        send_raw("this is not JSON\n")
    elif name == "crash":
        record({"event": "crash", "id": id_})
        os._exit(7)
    elif name == "crash_once":
        marker = os.path.join(args.record or ".", "crashed")
        if not os.path.exists(marker):
            open(marker, "w").close()
            os._exit(7)
        reply(id_, text("survived"))
    elif name == "input_required":
        reply(id_, {"resultType": "input_required", "inputRequests": {}, "requestState": "abc"})
    elif name == "server_request":
        methods = arguments.get("methods") or ["roots/list", "ping"]
        server_answers.clear()
        for index, method in enumerate(methods):
            request = {"jsonrpc": "2.0", "id": f"s{index + 1}", "method": method}
            if method == "elicitation/create":
                request["params"] = {"message": "Name?", "requestedSchema": NAME_SCHEMA}
            elif method == "sampling/createMessage":
                request["params"] = sample({})
            send(request)
        answers = server_answers.get(len(methods))
        reply(id_, text(json.dumps(answers, sort_keys=True)))
    elif name == "log":
        send({"jsonrpc": "2.0", "method": "notifications/message", "params": {"level": "warning", "logger": "fx", "data": "careful"}})
        reply(id_, text("logged"))
    elif name == "late":
        send({"jsonrpc": "2.0", "id": 999999, "result": text("nobody asked")})
        reply(id_, text("on time"))
    elif name == "exit_stdout":
        with out_lock:
            sys.stdout.flush()
            os.close(1)
        time.sleep(600)
    elif name == "spawn_child":
        child = subprocess.Popen(["sleep", "300"], start_new_session=arguments.get("detached", False))
        reply(id_, text(json.dumps({"child": child.pid})))
    elif name == "rlimit":
        import resource

        soft, hard = resource.getrlimit(resource.RLIMIT_NOFILE)
        reply(id_, text(json.dumps({"open_files": [soft, hard], "pid": os.getpid()})))
    elif name in ("peek", "titled", "dotted.name"):
        reply(id_, text(name))
    else:
        error(id_, -32602, f"Unknown tool: {name}")


class Answers:
    """Collects the client's answers to the requests of the server_request tool."""

    def __init__(self):
        self.condition = threading.Condition()
        self.answers = {}

    def put(self, id_, message):
        with self.condition:
            self.answers[id_] = message
            self.condition.notify_all()

    def clear(self):
        with self.condition:
            self.answers = {}

    def get(self, count=2):
        with self.condition:
            self.condition.wait_for(lambda: len(self.answers) >= count, timeout=10)
            return dict(self.answers)


server_answers = Answers()


def capabilities():
    return {} if args.no_tools else {"tools": {"listChanged": False}}


def check_modern(id_, params):
    meta = (params or {}).get("_meta") or {}
    version = meta.get("io.modelcontextprotocol/protocolVersion")
    supported = args.supported.split(",")
    if version is None:
        error(id_, -32602, "missing io.modelcontextprotocol/protocolVersion")
        return False
    if version not in supported:
        error(id_, -32022, "Unsupported protocol version", {"supported": supported, "requested": version})
        return False
    if "io.modelcontextprotocol/clientCapabilities" not in meta:
        error(id_, -32602, "missing io.modelcontextprotocol/clientCapabilities")
        return False
    return True


def tools_list(id_, params):
    if args.list_error:
        error(id_, -32603, "listing failed")
        return
    if args.repeat_cursor:
        reply(id_, {"tools": TOOLS[:1], "nextCursor": "same"})
        return
    start = int((params or {}).get("cursor") or 0)
    size = args.page_size or len(TOOLS)
    page = TOOLS[start : start + size]
    result = {"tools": page}
    if start + size < len(TOOLS):
        result["nextCursor"] = str(start + size)
    if not initialized["legacy"]:
        result["ttlMs"] = 0
        result["cacheScope"] = "private"
    reply(id_, result)


def handle(message):
    method = message.get("method")
    id_ = message.get("id")
    params = message.get("params") or {}
    if method is None:
        # A response to one of our requests.
        server_answers.put(id_, message)
        return
    if id_ is None:
        record({"event": "notification", "method": method, "params": params})
        if method == "notifications/cancelled":
            with cancel_lock:
                event = cancelled.get(params.get("requestId"))
            record({"event": "cancelled", "id": params.get("requestId"), "reason": params.get("reason")})
            if event:
                event.set()
        elif method == "notifications/initialized":
            initialized["legacy"] = True
        return
    record({"event": "request", "id": id_, "method": method, "meta": params.get("_meta"), "params": params})
    if method == "server/discover":
        if args.era == "legacy":
            if args.probe == "silent":
                return
            if args.probe == "exit":
                os._exit(3)
            error(id_, -32601, "Method not found: server/discover")
            return
        if args.probe == "unsupported":
            meta = params.get("_meta") or {}
            error(
                id_,
                -32022,
                "Unsupported protocol version",
                {"supported": args.supported.split(","), "requested": meta.get("io.modelcontextprotocol/protocolVersion")},
            )
            return
        reply(
            id_,
            {
                "supportedVersions": args.supported.split(","),
                "capabilities": capabilities(),
                "instructions": "Use echo to test.",
                "ttlMs": 0,
                "cacheScope": "private",
                "_meta": {"io.modelcontextprotocol/serverInfo": {"name": "fixture", "version": "1.0.0"}},
            },
        )
        return
    if method == "initialize":
        if args.era == "modern":
            error(id_, -32601, "Method not found: initialize")
            return
        reply(
            id_,
            {
                "protocolVersion": args.legacy_version,
                "capabilities": capabilities(),
                "serverInfo": {"name": "fixture-legacy", "version": "0.9.0"},
                "instructions": "Legacy instructions.",
            },
        )
        return
    if method == "ping":
        reply(id_, {})
        return
    legacy = initialized["legacy"] or args.era == "legacy"
    if not legacy and not check_modern(id_, params):
        return
    if method == "tools/list":
        tools_list(id_, params)
    elif method == "tools/call":
        threading.Thread(target=call_tool, args=(id_, params, params.get("_meta") or {}), daemon=True).start()
    else:
        error(id_, -32601, f"Method not found: {method}")


def main():
    if args.start_delay_ms:
        time.sleep(args.start_delay_ms / 1000.0)
    if args.noise:
        send_raw("starting up...\n")
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        message = json.loads(line)
        if isinstance(message, list):
            for item in message:
                handle(item)
        else:
            handle(message)
    record({"event": "eof"})
    if args.linger:
        while True:
            time.sleep(1)


main()
