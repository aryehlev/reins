#!/usr/bin/env python3
"""Controller worker in Python, written against the wire protocol alone.

It reads one JSON object per line on standard input and writes one reply per line on
standard output (protocol/README.md, sections 2, 6 and 13). It imports nothing but the
standard library and nothing from the rest of this example.

    python3 controller.py [repair|one-pass]

The argument names the reference controller that answers a decide request without a
`controller` member; the default is `repair`. The worker keeps no state between requests.
"""

import json
import sys

VERSION = 1
MAX_LINE_BYTES = 16 * 1024 * 1024
WORKER = {"name": "harness-demo-python", "version": "0.1.0"}
CAPABILITIES = ["model", "tool", "finish", "fail"]


class CannotDecide(Exception):
    pass


def get(value, name):
    return value.get(name) if isinstance(value, dict) else None


def is_number(value):
    return isinstance(value, (int, float)) and not isinstance(value, bool)


def number_text(value):
    if is_number(value) and float(value).is_integer():
        return str(int(value))
    return json.dumps(value, ensure_ascii=False)


def blocked(state, event):
    error = {"code": "blocked", "message": event["type"] + " action failed", "data": {"cause": event["error"]}}
    return state, {"type": "fail", "error": error}


def repair(input, state, event):
    if "error" in event:
        return blocked(state, event)
    kind = event["type"]
    task = get(input, "task")
    if kind == "start":
        return {"attempt": 1}, {"type": "model", "name": "coder", "args": {"task": task}}
    if kind == "model":
        patch = get(event.get("value"), "patch")
        return dict(state, patch=patch), {"type": "tool", "name": "check_patch", "args": {"patch": patch}}
    if kind == "tool":
        report = event.get("value")
        attempt = state.get("attempt")
        if get(report, "passed") is True:
            return state, {"type": "finish", "output": {"patch": state.get("patch"), "attempts": attempt}}
        failure = get(report, "failure")
        limit = get(input, "max_attempts")
        if is_number(attempt) and is_number(limit) and attempt < limit:
            args = {"task": task, "feedback": failure}
            return {"attempt": attempt + 1}, {"type": "model", "name": "coder", "args": args}
        message = "check_patch still fails after " + number_text(attempt) + " attempts"
        return state, {"type": "fail", "error": {"code": "blocked", "message": message, "data": {"failure": failure}}}
    raise CannotDecide


def one_pass(input, state, event):
    if "error" in event:
        return blocked(state, event)
    kind = event["type"]
    if kind == "start":
        return {"attempt": 1}, {"type": "model", "name": "coder", "args": {"task": get(input, "task")}}
    if kind == "model":
        return state, {"type": "finish", "output": event.get("value")}
    raise CannotDecide


CONTROLLERS = {"repair": repair, "one-pass": one_pass}


def error(request_id, code, message, data=None):
    body = {"code": code, "message": message}
    if data:
        body["data"] = data
    return {"v": VERSION, "id": request_id, "error": body}


def decide(message, default):
    request_id = message["id"]
    state, event = message.get("state"), message.get("event")
    if not isinstance(state, dict):
        return error(request_id, "invalid_message", "state is not an object", {"path": "/state"})
    if not isinstance(event, dict):
        return error(request_id, "invalid_message", "event is not an object", {"path": "/event"})
    if not isinstance(event.get("type"), str):
        return error(request_id, "invalid_message", "the event has no type", {"path": "/event/type"})
    if "input" not in message:
        return error(request_id, "invalid_message", "the request has no input", {"path": "/input"})
    name = message["controller"] if "controller" in message else default
    controller = CONTROLLERS.get(name) if isinstance(name, str) else None
    if controller is None:
        return error(request_id, "not_found", "this worker provides no such controller", {"controller": name})
    try:
        next_state, action = controller(message["input"], state, event)
    except CannotDecide:
        return error(request_id, "internal", "the controller has no rule for this event")
    return {"v": VERSION, "id": request_id, "state": next_state, "action": action}


def hello(message):
    offered = message.get("protocol")
    low, high = get(offered, "min"), get(offered, "max")
    if not (is_number(low) and is_number(high) and low <= VERSION <= high):
        data = {"supported": {"min": VERSION, "max": VERSION}}
        return error(message["id"], "unsupported_version", "this worker speaks protocol version 1", data)
    provides = {"controllers": [{"name": name} for name in CONTROLLERS]}
    result = {"protocol": VERSION, "worker": WORKER, "capabilities": CAPABILITIES, "provides": provides}
    return {"v": VERSION, "id": message["id"], "result": result}


def handle(message, default):
    """Return the reply to one message, or None when the message is not answered."""
    request_id = message["id"]
    version = message.get("v")
    if not is_number(version) or version != VERSION:
        data = {"received": version} if "v" in message else {}
        data["supported"] = {"min": VERSION, "max": VERSION}
        return error(request_id, "unsupported_version", "this worker speaks protocol version 1", data)
    if "op" not in message:
        if "event" in message:
            return decide(message, default)
        return error(request_id, "invalid_message", "the message has neither op nor event", {"path": "/op"})
    op = message["op"]
    if op == "decide":
        return decide(message, default)
    if op == "hello":
        return hello(message)
    if op == "invoke":
        data = {"capability": message["capability"]} if "capability" in message else None
        return error(request_id, "unsupported_capability", "this worker provides no adapters", data)
    if op == "cancel":
        return None
    return error(request_id, "unsupported_op", "this worker does not know the operation", {"op": op})


def unique_members(pairs):
    members = {}
    for name, value in pairs:
        if name in members:
            raise ValueError("a member name appears twice")
        members[name] = value
    return members


def no_constant(name):
    raise ValueError(name + " is not a JSON value")


def parse(line):
    """Parse one line into a message with a string id, or explain why it is not one."""
    if len(line) > MAX_LINE_BYTES:
        raise ValueError("the line is longer than 16 MiB")
    if line.startswith(b"\xef\xbb\xbf"):
        raise ValueError("the line starts with a byte order mark")
    message = json.loads(line.decode("utf-8"), object_pairs_hook=unique_members, parse_constant=no_constant)
    if not isinstance(message, dict):
        raise ValueError("the line is not a JSON object")
    if not isinstance(message.get("id"), str):
        raise ValueError("the message has no string id")
    # Refuse what cannot be written again: an unpaired surrogate, a number such as 1e999.
    json.dumps(message, ensure_ascii=False, allow_nan=False).encode("utf-8")
    return message


def read_lines(stream):
    """Yield lines split on the line feed byte only, each with its line feed.

    A line longer than the limit is read to its end and yielded cut short, still longer
    than the limit, so that `parse` refuses it without the worker holding all of it.
    """
    while True:
        line = stream.readline(MAX_LINE_BYTES + 1)
        if not line:
            return
        rest = line
        while not rest.endswith(b"\n"):
            rest = stream.readline(65536)
            if not rest:
                break
        yield line


def main():
    default = sys.argv[1] if len(sys.argv) > 1 else "repair"
    for line in read_lines(sys.stdin.buffer):
        if not line.strip(b" \t\r\n"):
            continue
        try:
            message = parse(line)
        except (ValueError, RecursionError) as exc:  # ValueError includes malformed UTF-8 and JSON
            sys.stderr.write("controller.py: line ignored: %s\n" % exc)
            sys.stderr.flush()
            continue
        reply = handle(message, default)
        if reply is not None:
            text = json.dumps(reply, ensure_ascii=False, separators=(",", ":"))
            sys.stdout.buffer.write(text.encode("utf-8") + b"\n")
            sys.stdout.buffer.flush()


if __name__ == "__main__":
    main()
