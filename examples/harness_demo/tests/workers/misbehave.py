"""A controller worker that breaks the contract in one named way. Used by the tests only.

    python3 misbehave.py MODE

It answers the first decide request the way MODE says. Every answer below is something a
conforming runtime must reject (protocol section 6.5), except `error_reply`, which is a
well-formed refusal, and `good`, which is a correct decision.
"""

import json
import sys
import time


def good(request):
    action = {"type": "model", "name": "coder", "args": {"task": request["input"]["task"]}}
    return {"v": 1, "id": request["id"], "state": {"attempt": 1}, "action": action}


def changed(request, **members):
    reply = good(request)
    reply.update(members)
    return reply


def with_action(request, action):
    return changed(request, action=action)


MODES = {
    "good": good,
    "wrong_id": lambda r: changed(r, id="someone-else/7"),
    "numeric_id": lambda r: changed(r, id=7),
    "version_2": lambda r: changed(r, v=2),
    "no_version": lambda r: {name: value for name, value in good(r).items() if name != "v"},
    "input_action": lambda r: with_action(r, {"type": "input", "prompt": "Which one?"}),
    "unknown_action": lambda r: with_action(r, {"type": "shell", "command": "rm -rf /"}),
    "emit": lambda r: changed(r, emit=[{"name": "note", "data": {"text": "hello"}}]),
    "action_workspace": lambda r: with_action(r, {"type": "tool", "name": "check_patch", "args": {"patch": ""}, "workspace": "ws_9"}),
    "unknown_member": lambda r: changed(r, verdict="fine"),
    "no_state": lambda r: {name: value for name, value in good(r).items() if name != "state"},
    "state_array": lambda r: changed(r, state=[]),
    "no_action": lambda r: {name: value for name, value in good(r).items() if name != "action"},
    "action_without_type": lambda r: with_action(r, {"name": "coder", "args": {}}),
    "args_array": lambda r: with_action(r, {"type": "tool", "name": "check_patch", "args": ["patch"]}),
    "bad_name": lambda r: with_action(r, {"type": "tool", "name": "check patch", "args": {}}),
    "fail_without_error": lambda r: with_action(r, {"type": "fail"}),
    "fail_bad_code": lambda r: with_action(r, {"type": "fail", "error": {"code": "Oops", "message": "no"}}),
    "decision_and_error": lambda r: changed(r, error={"code": "internal", "message": "both"}),
    "error_reply": lambda r: {"v": 1, "id": r["id"], "error": {"code": "internal", "message": "the worker gave up"}},
}


def main():
    mode = sys.argv[1]
    out = sys.stdout.buffer
    for line in sys.stdin.buffer:
        request = json.loads(line)
        if mode == "silent":
            time.sleep(600)
        elif mode == "exit":
            sys.stderr.write("misbehave.py: giving up\n")
            sys.exit(3)
        elif mode == "garbage":
            out.write(b"I am sorry, Dave.\n")
        elif mode == "array":
            out.write(b'["v", 1]\n')
        elif mode == "byte_order_mark":
            out.write(b"\xef\xbb\xbf" + json.dumps(good(request)).encode() + b"\n")
        elif mode == "latin1":
            out.write(json.dumps(changed(request, state={"note": "café"}), ensure_ascii=False).encode("latin-1") + b"\n")
        elif mode == "pretty_printed":
            out.write(json.dumps(good(request), indent=2).encode() + b"\n")
        elif mode == "duplicate_member":
            text = json.dumps(good(request))
            out.write(('{"v":1,' + text[1:]).encode() + b"\n")
        elif mode == "nan":
            out.write(json.dumps(changed(request, state={"score": float("nan")})).encode() + b"\n")
        elif mode == "two_replies":
            out.write((json.dumps(good(request)) + "\n").encode() * 2)
        elif mode == "stale_id":
            # Correct for the first request; every later reply repeats the first request's id.
            reply = good(request)
            reply["id"] = request["id"].rsplit("/", 1)[0] + "/0"
            out.write(json.dumps(reply).encode() + b"\n")
        elif mode == "carriage_return":
            out.write(json.dumps(good(request)).encode() + b"\r\n")
        elif mode == "blank_lines_first":
            out.write(b"\n   \n" + json.dumps(good(request)).encode() + b"\n")
        else:
            out.write(json.dumps(MODES[mode](request)).encode() + b"\n")
        out.flush()


if __name__ == "__main__":
    main()
