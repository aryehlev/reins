#!/usr/bin/env python3
"""A tiny MCP server over Streamable HTTP for the tests of reins-mcp. Standard library only.

It listens on 127.0.0.1 with a port the system picks and writes the port to --port-file. A second
listener, the trap, writes its port to --trap-port-file: the `redirect` tool sends the client
there, and the trap records every request it receives (whether it carried Authorization), so a
test can check that the client never followed.

--mode modern (default) speaks MCP 2026-07-28: `server/discover`, `tools/list`, `tools/call`, with
the standard headers checked against the body (MCP-Protocol-Version, Mcp-Method, Mcp-Name and the
Mcp-Param-* headers of the x-mcp-header parameters); a mismatch is answered with HTTP 400 and
-32020, so header bugs fail the tests. --mode legacy speaks the initialization-based Streamable
HTTP of 2025-11-25 with an Mcp-Session-Id; --mode sse2024 is the HTTP+SSE transport of
2024-11-05, which answers POST to its URL with 405.

Everything it receives is recorded in --record DIR/events.jsonl, with Authorization replaced by
"present" or "absent". With --token-file the bearer token must match or the answer is 401.
"""

import argparse
import base64
import json
import os
import socketserver
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

MODERN = "2026-07-28"
LEGACY = "2025-11-25"

parser = argparse.ArgumentParser()
parser.add_argument("--port-file", required=True)
parser.add_argument("--trap-port-file", default=None)
parser.add_argument("--record", required=True)
parser.add_argument("--mode", choices=["modern", "legacy", "sse2024"], default="modern")
parser.add_argument("--token-file", default=None)
parser.add_argument("--no-discover", action="store_true", help="answer server/discover with 404 and -32601")
parser.add_argument("--expire-after", type=int, default=0, help="legacy: forget the session after N calls")
parser.add_argument("--bad-session", action="store_true", help="legacy: set a session ID that is not visible ASCII")
parser.add_argument("--answer-hold-ms", type=int, default=0, help="hold each answer of the client this long")
args = parser.parse_args()

TOKEN = None
if args.token_file:
    with open(args.token_file, encoding="utf-8") as handle:
        TOKEN = handle.read().strip()

lock = threading.Lock()
state = {"active": 0, "peak": 0, "session": None, "sessions": 0, "calls": 0, "answering": 0}


def record(event, name="events.jsonl"):
    with lock:
        with open(os.path.join(args.record, name), "a", encoding="utf-8") as handle:
            handle.write(json.dumps(event) + "\n")


def decode(value):
    if value is not None and value.startswith("=?base64?") and value.endswith("?=") and len(value) >= 11:
        return base64.b64decode(value[len("=?base64?") : -2]).decode("utf-8")
    return value


OBJECT = {"type": "object"}

TOOLS = [
    {
        "name": "echo",
        "description": "Echo the text back as JSON.",
        "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}, "required": ["text"]},
    },
    {"name": "echo_sse", "description": "Echo the text back on an SSE stream.", "inputSchema": OBJECT},
    {"name": "progress", "description": "Report progress three times on a stream.", "inputSchema": OBJECT},
    {
        "name": "region",
        "description": "Mirror parameters into headers.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "region": {"type": "string", "x-mcp-header": "Region"},
                "count": {"type": "integer", "x-mcp-header": "Count"},
                "flag": {"type": "boolean", "x-mcp-header": "Flag"},
                "note": {"type": "string"},
            },
        },
    },
    {"name": "slow", "description": "Wait ms milliseconds on a stream.", "inputSchema": OBJECT},
    {"name": "big", "description": "Answer with a JSON body of about bytes bytes.", "inputSchema": OBJECT},
    {"name": "big_unsized", "description": "Answer with a JSON body of about bytes bytes, without a length.", "inputSchema": OBJECT},
    {"name": "big_event", "description": "Answer with an SSE event of about bytes bytes.", "inputSchema": OBJECT},
    {"name": "endless", "description": "A stream that never ends.", "inputSchema": OBJECT},
    {"name": "server_request", "description": "Send a request on the response stream.", "inputSchema": OBJECT},
    {"name": "early_close", "description": "Close the stream before the response.", "inputSchema": OBJECT},
    {"name": "html", "description": "Answer with text/html.", "inputSchema": OBJECT},
    {"name": "redirect", "description": "Answer with a redirect to the trap.", "inputSchema": OBJECT},
    {"name": "unauthorized", "description": "Answer with 401.", "inputSchema": OBJECT},
    {"name": "fail_500", "description": "Answer with 500.", "inputSchema": OBJECT},
    {"name": "ask_name", "description": "Ask for a name (input required).", "inputSchema": OBJECT},
    # Tools whose x-mcp-header annotations break the rules: the client must not offer them.
    {
        "name": "items_header",
        "description": "An annotation under items.",
        "inputSchema": {
            "type": "object",
            "properties": {"list": {"type": "array", "items": {"type": "string", "x-mcp-header": "Item"}}},
        },
    },
    {
        "name": "number_header",
        "description": "An annotation on a number.",
        "inputSchema": {"type": "object", "properties": {"n": {"type": "number", "x-mcp-header": "N"}}},
    },
    {
        "name": "dup_header",
        "description": "Two annotations that differ in case only.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "a": {"type": "string", "x-mcp-header": "Same"},
                "b": {"type": "string", "x-mcp-header": "same"},
            },
        },
    },
    {
        "name": "bad_token_header",
        "description": "An annotation that is not a header name.",
        "inputSchema": {"type": "object", "properties": {"a": {"type": "string", "x-mcp-header": "Bad Name"}}},
    },
]

HEADER_PARAMS = {"region": [("Region", "region", "string"), ("Count", "count", "integer"), ("Flag", "flag", "boolean")]}


def text(value):
    return {"content": [{"type": "text", "text": value}]}


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.0"

    def log_message(self, *_):
        pass

    # Answers.

    def send_json(self, status, message, headers=()):
        body = json.dumps(message).encode("utf-8")
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        for name, value in headers:
            self.send_header(name, value)
        self.end_headers()
        self.wfile.write(body)

    def send_empty(self, status, headers=()):
        self.send_response(status)
        self.send_header("Content-Length", "0")
        for name, value in headers:
            self.send_header(name, value)
        self.end_headers()

    def start_stream(self):
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Cache-Control", "no-cache")
        self.end_headers()

    def event(self, message):
        self.wfile.write(b"event: message\ndata: " + json.dumps(message).encode("utf-8") + b"\n\n")
        self.wfile.flush()

    def result(self, id_, result):
        return {"jsonrpc": "2.0", "id": id_, "result": result}

    def rpc_error(self, status, id_, code, message):
        self.send_json(status, {"jsonrpc": "2.0", "id": id_, "error": {"code": code, "message": message}})

    # Requests.

    def authorized(self):
        if TOKEN is None:
            return True
        return self.headers.get("Authorization") == "Bearer " + TOKEN

    def do_GET(self):
        record({"event": "get", "path": self.path})
        if args.mode == "sse2024":
            self.start_stream()
            self.wfile.write(b"event: endpoint\ndata: /messages?session=1\n\n")
            self.wfile.flush()
            return
        self.send_empty(405, [("Allow", "POST, DELETE")])

    def do_DELETE(self):
        record({"event": "delete", "session": self.headers.get("Mcp-Session-Id")})
        with lock:
            if state["session"] == self.headers.get("Mcp-Session-Id"):
                state["session"] = None
        self.send_empty(200)

    def do_POST(self):
        length = int(self.headers.get("Content-Length") or 0)
        raw = self.rfile.read(length)
        authorization = "present" if self.headers.get("Authorization") else "absent"
        if args.mode == "sse2024":
            record({"event": "post", "authorization": authorization})
            self.send_empty(405, [("Allow", "GET")])
            return
        try:
            message = json.loads(raw)
        except ValueError:
            self.rpc_error(400, None, -32700, "Parse error")
            return
        headers = {
            name.lower(): value
            for name, value in self.headers.items()
            if name.lower().startswith("mcp-") or name.lower() in ("accept", "content-type")
        }
        method = message.get("method")
        id_ = message.get("id")
        params = message.get("params") or {}
        if method is None:
            # An answer of the client to a request of the server; "answering" counts the answers
            # being received at once. The count goes down before the response is sent: once the
            # client has the response it may post its next answer, which a count lowered only
            # after the response would see as one more in flight than the client has.
            with lock:
                state["answering"] += 1
                answering = state["answering"]
            record({"event": "answer", "id": id_, "message": message, "headers": headers, "answering": answering})
            try:
                time.sleep(args.answer_hold_ms / 1000.0)
            finally:
                with lock:
                    state["answering"] -= 1
            self.send_empty(202)
            return
        record(
            {
                "event": "request" if id_ is not None else "notification",
                "id": id_,
                "method": method,
                "params": params,
                "headers": headers,
                "authorization": authorization,
            }
        )
        if not self.authorized():
            self.send_empty(401, [("WWW-Authenticate", 'Bearer realm="fixture"')])
            return
        if args.mode == "legacy":
            self.legacy(id_, method, params)
        else:
            self.modern(id_, method, params)

    def mismatch(self, id_, why):
        record({"event": "mismatch", "id": id_, "why": why})
        self.rpc_error(400, id_, -32020, "Header mismatch: " + why)

    def check_headers(self, id_, method, params):
        """Whether the standard headers match the body; answers -32020 when they do not."""
        accept = self.headers.get("Accept") or ""
        if "application/json" not in accept or "text/event-stream" not in accept:
            self.mismatch(id_, "Accept")
            return False
        meta = params.get("_meta") or {}
        version = meta.get("io.modelcontextprotocol/protocolVersion")
        if version is not None and self.headers.get("MCP-Protocol-Version") != version:
            self.mismatch(id_, "MCP-Protocol-Version")
            return False
        if decode(self.headers.get("Mcp-Method")) != method:
            self.mismatch(id_, "Mcp-Method")
            return False
        if method in ("tools/call", "prompts/get") and decode(self.headers.get("Mcp-Name")) != params.get("name"):
            self.mismatch(id_, "Mcp-Name")
            return False
        if method == "tools/call":
            arguments = params.get("arguments") or {}
            for header, member, kind in HEADER_PARAMS.get(params.get("name"), []):
                sent = decode(self.headers.get("Mcp-Param-" + header))
                value = arguments.get(member)
                if value is None:
                    expected = None
                elif kind == "boolean":
                    expected = "true" if value else "false"
                else:
                    expected = str(value)
                if sent != expected:
                    self.mismatch(id_, "Mcp-Param-" + header)
                    return False
        return True

    def modern(self, id_, method, params):
        if not self.check_headers(id_, method, params):
            return
        if id_ is None:
            self.send_empty(202)
            return
        if method == "server/discover":
            if args.no_discover:
                self.rpc_error(404, id_, -32601, "Method not found: server/discover")
                return
            self.send_json(
                200,
                self.result(
                    id_,
                    {
                        "supportedVersions": [MODERN],
                        "capabilities": {"tools": {}},
                        "instructions": "An HTTP fixture.",
                        "_meta": {"io.modelcontextprotocol/serverInfo": {"name": "http-fixture", "version": "1.0.0"}},
                    },
                ),
            )
        elif method == "tools/list":
            self.send_json(200, self.result(id_, {"tools": TOOLS}))
        elif method == "tools/call":
            self.call(id_, params)
        else:
            self.rpc_error(404, id_, -32601, "Method not found: " + str(method))

    def legacy(self, id_, method, params):
        if method == "initialize":
            with lock:
                state["sessions"] += 1
                session = "sess-%d" % state["sessions"]
                state["session"] = session
                state["calls"] = 0
            if args.bad_session:
                session = "bad session"
            self.send_json(
                200,
                self.result(
                    id_,
                    {
                        "protocolVersion": LEGACY,
                        "capabilities": {"tools": {}},
                        "serverInfo": {"name": "http-fixture-legacy", "version": "0.9.0"},
                    },
                ),
                [("Mcp-Session-Id", session)],
            )
            return
        session = self.headers.get("Mcp-Session-Id")
        with lock:
            current = state["session"]
        if session is None:
            self.rpc_error(400, id_, -32000, "Bad Request: No valid session ID provided")
            return
        if session != current:
            record({"event": "expired", "session": session})
            self.send_empty(404)
            return
        if self.headers.get("MCP-Protocol-Version") != LEGACY:
            self.rpc_error(400, id_, -32000, "Bad Request: wrong protocol version")
            return
        if id_ is None:
            self.send_empty(202)
            return
        if method == "tools/list":
            self.send_json(200, self.result(id_, {"tools": TOOLS[:2]}))
        elif method == "tools/call":
            with lock:
                state["calls"] += 1
                if args.expire_after and state["calls"] > args.expire_after:
                    state["session"] = None
                    expired = True
                else:
                    expired = False
            if expired:
                record({"event": "expired", "session": session})
                self.send_empty(404)
                return
            arguments = params.get("arguments") or {}
            # "pings" (default 1, at most 64): how many pings come before the result.
            pings = arguments.get("pings", 1)
            pings = pings if isinstance(pings, int) and 0 <= pings <= 64 else 1
            self.start_stream()
            for k in range(pings):
                suffix = "-%d" % k if k else ""
                self.event({"jsonrpc": "2.0", "id": "ping-%s%s" % (id_, suffix), "method": "ping"})
            self.event(self.result(id_, text(str(arguments.get("text", "")))))
        else:
            self.rpc_error(200, id_, -32601, "Method not found: " + str(method))

    def call(self, id_, params):
        name = params.get("name")
        arguments = params.get("arguments") or {}
        meta = params.get("_meta") or {}
        if name == "echo":
            value = arguments.get("text", "")
            self.send_json(200, self.result(id_, text(value)))
        elif name == "echo_sse":
            self.start_stream()
            self.event({"jsonrpc": "2.0", "method": "notifications/message", "params": {"level": "info", "data": "streaming"}})
            self.event(self.result(id_, text("sse " + str(arguments.get("text", "")))))
        elif name == "progress":
            self.start_stream()
            token = meta.get("progressToken")
            for step in range(1, 4):
                self.event(
                    {
                        "jsonrpc": "2.0",
                        "method": "notifications/progress",
                        "params": {"progressToken": token, "progress": step, "total": 3},
                    }
                )
            self.event(self.result(id_, text("progressed")))
        elif name == "region":
            seen = {
                header: decode(self.headers.get("Mcp-Param-" + header))
                for header, _, _ in HEADER_PARAMS["region"]
            }
            self.send_json(200, self.result(id_, text(json.dumps(seen, sort_keys=True))))
        elif name == "slow":
            self.slow(id_, int(arguments.get("ms", 1000)))
        elif name == "big":
            self.send_json(200, self.result(id_, text("x" * int(arguments.get("bytes", 0)))))
        elif name == "big_unsized":
            # Close-delimited: no Content-Length, so only reading tells the size.
            body = json.dumps(self.result(id_, text("x" * int(arguments.get("bytes", 0))))).encode("utf-8")
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.end_headers()
            self.wfile.write(body)
        elif name == "big_event":
            self.start_stream()
            self.event(self.result(id_, text("x" * int(arguments.get("bytes", 0)))))
        elif name == "endless":
            self.start_stream()
            try:
                while True:
                    self.wfile.write(b": tick\n\n")
                    self.wfile.flush()
                    time.sleep(0.01)
            except OSError:
                record({"event": "disconnect", "id": id_})
        elif name == "server_request":
            self.start_stream()
            self.event({"jsonrpc": "2.0", "id": "s1", "method": "roots/list"})
            self.event(self.result(id_, text("answered")))
        elif name == "early_close":
            self.start_stream()
            self.event({"jsonrpc": "2.0", "method": "notifications/message", "params": {"level": "info", "data": "bye"}})
        elif name == "html":
            body = b"<html><body>not MCP</body></html>"
            self.send_response(200)
            self.send_header("Content-Type", "text/html")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
        elif name == "redirect":
            with open(args.trap_port_file, encoding="utf-8") as handle:
                port = handle.read().strip()
            self.send_empty(302, [("Location", "http://127.0.0.1:%s/mcp" % port)])
        elif name == "unauthorized":
            self.send_empty(401)
        elif name == "fail_500":
            self.send_empty(500)
        elif name == "ask_name":
            responses = params.get("inputResponses") or {}
            if "name" in responses:
                if params.get("requestState") != "http-state":
                    self.rpc_error(400, id_, -32602, "the requestState was not echoed")
                    return
                self.send_json(200, self.result(id_, text("hello " + responses["name"]["content"]["name"])))
            else:
                ask = {
                    "method": "elicitation/create",
                    "params": {
                        "message": "Name?",
                        "requestedSchema": {"type": "object", "properties": {"name": {"type": "string"}}, "required": ["name"]},
                    },
                }
                self.send_json(
                    200,
                    self.result(id_, {"resultType": "input_required", "inputRequests": {"name": ask}, "requestState": "http-state"}),
                )
        else:
            self.rpc_error(200, id_, -32602, "Unknown tool: " + str(name))

    def slow(self, id_, ms):
        with lock:
            state["active"] += 1
            state["peak"] = max(state["peak"], state["active"])
            active = state["active"]
        record({"event": "active", "id": id_, "active": active})
        try:
            try:
                self.start_stream()
                deadline = time.monotonic() + ms / 1000.0
                while time.monotonic() < deadline:
                    self.wfile.write(b": keepalive\n\n")
                    self.wfile.flush()
                    time.sleep(0.05)
            finally:
                # Before the answer: when it is there, the client sends the next call.
                with lock:
                    state["active"] -= 1
            self.event(self.result(id_, text("slept")))
        except OSError:
            record({"event": "disconnect", "id": id_})


class Trap(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.0"

    def log_message(self, *_):
        pass

    def handle_any(self):
        authorization = "present" if self.headers.get("Authorization") else "absent"
        record({"event": "trapped", "method": self.command, "authorization": authorization}, "trap.jsonl")
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", "2")
        self.end_headers()
        self.wfile.write(b"{}")

    do_GET = handle_any
    do_POST = handle_any


class Server(ThreadingHTTPServer):
    def server_bind(self):
        # As HTTPServer does, without its reverse lookup of the host's name, which takes several
        # seconds on some machines (seen on macOS).
        socketserver.TCPServer.server_bind(self)
        self.server_name, self.server_port = self.server_address[:2]


def serve(handler, port_file):
    server = Server(("127.0.0.1", 0), handler)
    server.daemon_threads = True
    temporary = port_file + ".tmp"
    with open(temporary, "w", encoding="utf-8") as handle:
        handle.write(str(server.server_address[1]))
    os.replace(temporary, port_file)
    return server


def main():
    if args.trap_port_file:
        trap = serve(Trap, args.trap_port_file)
        threading.Thread(target=trap.serve_forever, daemon=True).start()
    server = serve(Handler, args.port_file)
    server.serve_forever()


main()
