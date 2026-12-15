# Controller worker in jq, written against the wire protocol alone.
#
# It reads one JSON object per line on standard input and writes one reply per line on
# standard output (protocol/README.md, sections 2, 6 and 13):
#
#     jq --unbuffered -c -R --arg controller repair -f controller.jq
#
# -R hands the program each line as a string, split on the line feed only, so a line that
# is not a JSON text is ignored instead of ending the worker; -c writes each reply on one
# line; --unbuffered flushes after every reply. --arg controller names the reference
# controller that answers a decide request without a `controller` member; without it the
# default is `repair`. The worker keeps no state between requests.
#
# One limit comes with jq: it replaces a byte sequence that is not valid UTF-8 with U+FFFD
# before the program sees the line, so this worker cannot refuse such a line.

# A member that is absent reads as null, as does a member of something that is not an object.
def get($name): if type == "object" then .[$name] else null end;

def is_number: type == "number";

def number_text: if is_number and . == floor then floor | tostring else tojson end;

def decision($state; $action): {state: $state, action: $action};

def blocked($state; $event):
  {code: "blocked", message: ($event.type + " action failed"), data: {cause: $event.error}} as $error
  | decision($state; {type: "fail", error: $error});

# Each controller returns {state, action}, or null when it has no rule for the event.
def repair($input; $state; $event):
  ($input | get("task")) as $task
  | if $event | has("error") then
      blocked($state; $event)
    elif $event.type == "start" then
      decision({attempt: 1}; {type: "model", name: "coder", args: {task: $task}})
    elif $event.type == "model" then
      ($event.value | get("patch")) as $patch
      | decision($state + {patch: $patch}; {type: "tool", name: "check_patch", args: {patch: $patch}})
    elif $event.type == "tool" then
      $event.value as $report
      | $state.attempt as $attempt
      | ($report | get("failure")) as $failure
      | ($input | get("max_attempts")) as $limit
      | if ($report | get("passed")) == true then
          decision($state; {type: "finish", output: {patch: $state.patch, attempts: $attempt}})
        elif ($attempt | is_number) and ($limit | is_number) and $attempt < $limit then
          decision({attempt: ($attempt + 1)}; {type: "model", name: "coder", args: {task: $task, feedback: $failure}})
        else
          ("check_patch still fails after " + ($attempt | number_text) + " attempts") as $message
          | decision($state; {type: "fail", error: {code: "blocked", message: $message, data: {failure: $failure}}})
        end
    else
      null
    end;

def one_pass($input; $state; $event):
  if $event | has("error") then
    blocked($state; $event)
  elif $event.type == "start" then
    decision({attempt: 1}; {type: "model", name: "coder", args: {task: ($input | get("task"))}})
  elif $event.type == "model" then
    decision($state; {type: "finish", output: $event.value})
  else
    null
  end;

def error($id; $code; $message; $data):
  {code: $code, message: $message} as $body
  | {v: 1, id: $id, error: (if ($data | length) > 0 then $body + {data: $data} else $body end)};

def invalid($id; $message; $path): error($id; "invalid_message"; $message; {path: $path});

def decide($default):
  . as $m
  | if ($m.state | type) != "object" then invalid($m.id; "state is not an object"; "/state")
    elif ($m.event | type) != "object" then invalid($m.id; "event is not an object"; "/event")
    elif ($m.event.type | type) != "string" then invalid($m.id; "the event has no type"; "/event/type")
    elif $m | has("input") | not then invalid($m.id; "the request has no input"; "/input")
    else
      (if $m | has("controller") then $m.controller else $default end) as $name
      | if $name == "repair" then repair($m.input; $m.state; $m.event)
        elif $name == "one-pass" then one_pass($m.input; $m.state; $m.event)
        else "no such controller"
        end
      | if . == "no such controller" then
          error($m.id; "not_found"; "this worker provides no such controller"; {controller: $name})
        elif . == null then
          error($m.id; "internal"; "the controller has no rule for this event"; {})
        else
          {v: 1, id: $m.id, state: .state, action: .action}
        end
    end;

def hello:
  . as $m
  | ($m.protocol | get("min")) as $low
  | ($m.protocol | get("max")) as $high
  | if ($low | is_number) and ($high | is_number) and $low <= 1 and 1 <= $high then
      { protocol: 1,
        worker: {name: "harness-demo-jq", version: "0.1.0"},
        capabilities: ["model", "tool", "finish", "fail"],
        provides: {controllers: [{name: "repair"}, {name: "one-pass"}]} } as $result
      | {v: 1, id: $m.id, result: $result}
    else
      error($m.id; "unsupported_version"; "this worker speaks protocol version 1"; {supported: {min: 1, max: 1}})
    end;

# The reply to one message, or nothing when the message is not answered.
def handle($default):
  . as $m
  | if (($m.v | is_number) and $m.v == 1) | not then
      ((if $m | has("v") then {received: $m.v} else {} end) + {supported: {min: 1, max: 1}}) as $data
      | error($m.id; "unsupported_version"; "this worker speaks protocol version 1"; $data)
    elif $m | has("op") | not then
      if $m | has("event") then decide($default)
      else invalid($m.id; "the message has neither op nor event"; "/op")
      end
    elif $m.op == "decide" then decide($default)
    elif $m.op == "hello" then hello
    elif $m.op == "invoke" then
      (if $m | has("capability") then {capability: $m.capability} else {} end) as $data
      | error($m.id; "unsupported_capability"; "this worker provides no adapters"; $data)
    elif $m.op == "cancel" then empty
    else error($m.id; "unsupported_op"; "this worker does not know the operation"; {op: $m.op})
    end;

def ignore($reason): "controller.jq: line ignored: " + $reason + "\n" | stderr | empty;

# The input of the program is one line, as a string without its line feed.
. as $line
| if (try ($line | test("^[ \t\r\n]*$")) catch false) then empty
  elif ($line | utf8bytelength) >= 16777216 then ignore("it is longer than 16 MiB")
  elif $line | startswith("﻿") then ignore("it starts with a byte order mark")
  else
    (try ($line | fromjson | {message: .}) catch {problem: tostring}) as $parsed
    | $parsed.message as $m
    | if $parsed | has("problem") then ignore("it is not a JSON text (" + $parsed.problem + ")")
      elif ($m | type) != "object" then ignore("it is not a JSON object")
      elif ($m.id | type) != "string" then ignore("the message has no string id")
      elif any($m | .. | numbers; isnan) then ignore("it contains NaN, which is not a JSON value")
      else $m | handle($ARGS.named.controller // "repair")
      end
  end
