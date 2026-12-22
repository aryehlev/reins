"""A small MCP server to try the examples with: an issue tracker that forgets everything.

It speaks MCP 2026-07-28 on its standard input and output, one JSON message per line, and needs
only the standard library. A real server would use an MCP SDK.
"""

import json
import sys

ISSUES = ["The parser fails on an empty file", "The parser is slow on long lines", "Add a dark theme"]
PROJECT = {"type": "object", "properties": {"project": {"type": "string"}}, "required": ["project"]}


def tool(name, description, argument):
    schema = {"type": "object", "properties": {argument: {"type": "string"}}, "required": [argument]}
    return {"name": name, "description": description, "inputSchema": schema}


TOOLS = [
    tool("search", "Find issues whose title contains the query.", "query"),
    tool("create_issue", "Create an issue. Asks for its project.", "title"),
]


def text(value):
    return {"content": [{"type": "text", "text": value}]}


def call(name, arguments, answers):
    if name == "search":
        return text("\n".join(title for title in ISSUES if arguments["query"] in title))
    answer = answers.get("project")
    if answer is None:
        # Ask the person at the other end; the client calls again with the answer.
        form = {"mode": "form", "message": "Which project?", "requestedSchema": PROJECT}
        request = {"method": "elicitation/create", "params": form}
        return {"resultType": "input_required", "inputRequests": {"project": request}}
    if answer["action"] != "accept":
        return text("not created")
    ISSUES.append(arguments["title"])
    return text(f"created {arguments['title']!r} in {answer['content']['project']}")


def respond(method, params):
    if method == "server/discover":
        return {"supportedVersions": ["2026-07-28"], "capabilities": {"tools": {}}}
    if method == "tools/list":
        return {"tools": TOOLS}
    if method == "tools/call":
        return call(params["name"], params.get("arguments", {}), params.get("inputResponses", {}))
    return None


for line in sys.stdin:
    message = json.loads(line)
    if "id" not in message:
        continue  # a notification
    answer = {"jsonrpc": "2.0", "id": message["id"]}
    result = respond(message["method"], message.get("params", {}))
    if result is None:
        answer["error"] = {"code": -32601, "message": "Method not found"}
    else:
        answer["result"] = result
    print(json.dumps(answer), flush=True)
