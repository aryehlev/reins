# Reins compatibility suite

This directory holds the language-neutral compatibility suite of the Reins protocol, version 1
([`protocol/README.md`](../protocol/README.md)). A scenario is a JSON file that says what a host does
and what it must observe. Each binding has a runner that interprets the same files through that
binding's public API, and each runner writes a results file. [`MATRIX.md`](MATRIX.md) is generated
from those results files and shows, for each package, its transports and which capabilities, host
operations and served extensions it has shown to work.

| Path | What it holds |
|---|---|
| `scenarios/*.json` | The scenarios. The file's stem is the scenario's `name`. |
| `schema/scenario.schema.json` | JSON Schema (draft 2020-12) of a scenario file. The Rust runner validates every file against it before it runs anything; a runner without a JSON Schema validator at hand (the Go runner, which uses the standard library and the public `reins` package only) checks `format` and `name` and relies on that. |
| `schema/result.schema.json` | JSON Schema of a runner's results file. |
| `results/<runner>.json` | The latest results of each runner, as committed. |
| `tools/matrix.py` | Regenerates `MATRIX.md` from `scenarios/` and `results/`. Uses the Python standard library only. |
| `MATRIX.md` | Generated. Do not edit it by hand. |

The runners live with the code they test:

| Runner | Where | What it drives |
|---|---|---|
| `rust` | [`runtime/tests/conformance/`](../runtime/tests/conformance) (`cargo test -p reins-runtime --test conformance`) | The `reins-runtime` binary that cargo builds for the test, through a host written on `reins_protocol::codec` and the embedded protocol schemas. |
| `go` | [`bindings/go/conformance/`](../bindings/go/conformance) (`go test ./conformance`) | The Go binding, `github.com/aryehlev/reins/bindings/go`. It uses only that package's public API and the standard library. |
| `python` | [`bindings/python/tests/test_conformance.py`](../bindings/python/tests/test_conformance.py), with `conformance_runner.py` and `conformance_patterns.py` (`python3 -m pytest tests/test_conformance.py`) | The Python binding, `reins` (`reins.aio`). It uses only the package's public API; it validates the scenario files with `jsonschema` when that is installed (it is not a dependency of the binding), and otherwise checks `format` and `name`. |
| `typescript` | [`bindings/typescript/test/conformance.test.ts`](../bindings/typescript/test/conformance.test.ts), with `conformance-runner.ts` and `conformance-patterns.ts` (`node --test test/conformance.test.ts`) | The TypeScript binding, `reins`. It uses only the package's public API and Node's standard library, and checks `format` and `name` (the binding's validator covers the protocol's schemas only). |

To add a runner for another binding, see [Writing a runner](#writing-a-runner).

## Running

From the repository root:

```sh
# Rust runner. It builds reins-runtime and runs every scenario (about 4 s).
REINS_CONFORMANCE_RESULTS=$PWD/conformance/results cargo test -p reins-runtime --test conformance

# Go runner. It runs `cargo build -p reins-runtime` itself unless REINS_RUNTIME names a binary.
(cd bindings/go && REINS_RUNTIME=$PWD/../../target/debug/reins-runtime \
  REINS_CONFORMANCE_RESULTS=$PWD/../../conformance/results go test ./conformance -count=1)

# Python runner. Like the binding's other tests, it builds reins-runtime unless REINS_RUNTIME is set.
(cd bindings/python && REINS_CONFORMANCE_RESULTS=$PWD/../../conformance/results \
  python3 -m pytest -q tests/test_conformance.py)

# TypeScript runner (after `npm ci` in bindings/typescript); it finds the runtime the same way.
(cd bindings/typescript && REINS_CONFORMANCE_RESULTS=$PWD/../../conformance/results \
  node --test test/conformance.test.ts)

# Regenerate MATRIX.md, or check that it is up to date (exit status 1 when it is not).
python3 conformance/tools/matrix.py
python3 conformance/tools/matrix.py --check
```

Every runner understands the same environment variables:

| Variable | Meaning |
|---|---|
| `REINS_CONFORMANCE_RESULTS=dir` | Write `dir/<runner>.json` after the run. |
| `REINS_CONFORMANCE_ONLY=a,b` | Run only the scenarios whose names contain one of these substrings. A filtered run writes no results file, so a partial run never replaces a full one. |
| `REINS_RUNTIME=path` | The `reins-runtime` binary to use. The Rust runner always uses the binary cargo built for the test. |

A runner prints one line for each scenario (its verdict and duration, and the reason when it did
not pass). The test fails when a scenario is `failed` or `unexpected_pass`.

## Scenario files

Here is a complete scenario, a shortened `scenarios/resolve-deny.json`: the host denies a deferred tool
call, and the tool is never invoked.

```json
{
  "$schema": "../schema/scenario.schema.json",
  "format": 1,
  "name": "resolve-deny",
  "category": "resolution",
  "title": "A deferred tool call that the host denies never runs",
  "spec": ["8.7", "10.4", "6.2"],
  "capabilities": ["tool", "finish"],
  "transport": "runtime",
  "host": {
    "controllers": {
      "act": {
        "decisions": [
          {"action": {"type": "tool", "name": "note", "args": {"text": "ship it"}}},
          {
            "expect": {"event": {"type": "tool", "name": "note", "error": {"code": "denied", "data": {"source": "host"}}}},
            "action": {"type": "finish", "output": {"$from": "/event/error/code"}}
          }
        ]
      }
    },
    "tools": {
      "note": {"description": "Record a note.", "input_schema": {"type": "object"}, "effects": [],
               "idempotent": true, "replies": [{"value": {"noted": true}}]}
    }
  },
  "steps": [
    {"op": "start", "run": "act", "task": {"input": {}},
     "config": {"version": 1, "controller": {"kind": "host", "name": "act"}, "tools": ["note"], "policy": {"default": "defer"}}},
    {"op": "await", "run": "act", "status": "awaiting_approval", "save": {"request": "/pending/0/id"}},
    {"op": "resolve", "run": "act", "request": {"$var": "request"}, "response": {"decision": "deny"}},
    {"op": "await", "run": "act", "status": "completed", "expect": {"output": "denied"}},
    {"op": "calls", "kind": "tool", "name": "note", "expect": {"invoked": 0}}
  ]
}
```

### Top-level members

| Member | Required | Meaning |
|---|---|---|
| `format` | yes | `1`, the version of this format. |
| `name` | yes | The file's stem: `^[a-z0-9][a-z0-9-]{0,79}$`. |
| `category` | yes | One of `results`, `signals`, `resolution`, `cancellation`, `recovery`, `permissions`, `host-extensions`, `malformed`, `unknown-types`, `payloads`, `version`. MATRIX.md groups scenarios by category. |
| `title` | yes | One line for people and for the matrix. |
| `description` | no | Longer prose. |
| `spec` | yes | Sections of `protocol/README.md` that the scenario exercises, for example `"8.7"`. |
| `capabilities` | yes | Protocol capabilities that the scenario exercises, for the capability matrix. A scenario that exercises none has `[]`. |
| `transport` | yes | `runtime`, `raw` or `fake`. See [Transports](#transports). |
| `runtime` | no | `{"args": [...]}`: the arguments of `reins-runtime`. Absent means no arguments, which gives an in-memory store. |
| `files` | no | Files to create in the scenario directory before the runtime starts: a relative path mapped to UTF-8 content. Parent directories are created. Paths with `..` are not allowed. |
| `host` | no | What the host offers and serves. See [The host](#the-host). Not allowed with `raw`. |
| `connect` | no | `{"error": pattern}`: connecting must fail with an error object that matches the pattern. The steps then run without a connection. Not allowed with `raw`. |
| `fake` | with `fake` | The fake runtime's transcript. See [The fake runtime](#the-fake-runtime). |
| `steps` | yes | The steps, run in order. |
| `optional` | no | `{"reason": "..."}`: a binding that cannot express the scenario may report it as `unsupported` instead of `failed`. |
| `expected_failure` | no | `{"reason": "...", "runners": ["go"]}`: a known defect makes the scenario fail for these runners, or for every runner when `runners` is absent. See [Verdicts](#verdicts). |

### The scenario directory and `{tmp}`

A runner gives each scenario a fresh, empty scratch directory. It uses the canonical path of that
directory, with symbolic links resolved (on macOS `/tmp` is a link, and the runtime reports
canonical paths). Before anything else, the runner replaces every `{tmp}` in every string value of
the scenario with that path. Member names are not changed. Then it writes `files`, and it starts
every runtime process with the scenario directory as its working directory. When the scenario
ends, the runner stops every process it started and removes the directory.

### Transports

| `transport` | The runner | MATRIX.md transport |
|---|---|---|
| `runtime` | Connects the binding to a real `reins-runtime` process, started with `runtime.args`. The binding starts the process and speaks JSON Lines over its standard input and output. The steps are host operations made through the binding. | `pipes` |
| `fake` | Attaches the binding to a fake runtime over in-process streams (two pipes) and has the fake play `fake`. This tests what the binding itself does with replies and notifications that a correct runtime would not produce on demand: unknown event types, a hello reply that chooses an unsupported version, malformed lines. | `attach` |
| `raw` | Starts `reins-runtime` with `runtime.args` and writes and reads lines on its standard input and output itself, without the binding. The steps are [raw steps](#raw-steps). This tests the runtime's handling of malformed input, which a binding never sends. | `raw` |

A runner must support all three. A binding that has no way to attach to caller-provided streams
cannot express `fake` scenarios. That is a failure, not a skip, unless the scenario is `optional`.

For `runtime` and `fake`, connecting includes the hello exchange (protocol section 3). The host's
hello offers `protocol {"min": 1, "max": 1}`, the host's `capabilities`, and a `provides` list of
the controllers, tools (with their specification), models and policies in `host`. A hello reply
whose `protocol` is not 1 must fail the connection with `unsupported_version`. Connecting fails
when the scenario has `connect` and connecting succeeded, when connecting failed and the scenario
has no `connect`, and when the error does not match `connect.error`.

### Templates

Before a value is used, objects with exactly one member named `$var`, `$repeat` or `$from` are
replaced:

| Template | Replaced by |
|---|---|
| `{"$var": "name"}` | The value that an earlier step saved under `name`. A name that no step saved is a failure. |
| `{"$repeat": ["text", n]}` | The string `text` repeated `n` times (n >= 0). Large payloads are written this way. |
| `{"$from": "/json/pointer"}` | The value at that JSON Pointer in the request being answered. This is allowed only in host replies (`action`, `emit`, `value`, `progress`) and in the fake runtime's `send` items. A pointer that resolves to nothing is a failure. |

Every member of a step is expanded before the step runs, including `expect` and `error`, so a
pattern can contain `$var`. `$from` in a step is a failure. Matchers (below) are not templates and
are left alone.

### Patterns

`expect`, `error`, `match`, `recv`, `when`, `connect.error` and `event` are patterns. A pattern
matches an actual JSON value as follows:

* An object matches an object that has every listed member with a matching value. Other members
  are ignored, except inside `$exact`.
* An array matches an array of the same length whose items match element by element.
* Numbers match by value (`1` matches `1.0`). Other scalars match only an equal value.
* An object with exactly one member whose name starts with `$` is a matcher:

| Matcher | Matches |
|---|---|
| `{"$any": true}` | Any value. The member must be present. |
| `{"$absent": true}` | The member is absent. Note that `null` is a value, not absence. |
| `{"$type": "string"}` | A value of that JSON type: `null`, `boolean`, `number`, `integer`, `string`, `array`, `object`. |
| `{"$contains": pattern}` | An array with at least one item that matches `pattern`. |
| `{"$exact": pattern}` | `pattern` in strict mode: objects inside it, at any depth, must not have members that the pattern does not list. Matchers keep working inside it, and `$contains` passes strictness on to its item pattern. |
| `{"$len": n}` | A string of `n` Unicode code points, an array of `n` items, or an object of `n` members. |
| `{"$prefix": "text"}` | A string that starts with `text`. |

Any other `$` name is an error in the scenario, and so is a template that reaches a matcher
unexpanded. A runner should report a mismatch with the JSON Pointer of the first difference.

### Steps

Members that most steps share:

| Member | Meaning |
|---|---|
| `op` | The step. |
| `note` | A comment for people. Ignored. |
| `expect` | The step must succeed, and its outcome must match this pattern. |
| `error` | The step must fail with a protocol error object (`{code, message, retryable?, data?}`, protocol section 4.1) that matches this pattern. |
| `save` | `{"name": "/json/pointer"}`: after a successful step, store the value at that pointer in the outcome as variable `name`. A pointer that resolves to nothing is a failure. `""` saves the whole outcome. |
| `types` | (`events`, `subscribe`) The exact list of `type`s of the outcome's durable events (`ephemeral` not `true`), in order. |
| `timeout_ms` | (waiting steps) How long to wait before failing. The default is 10000. |

A step without `error` must succeed. A protocol error fails it, and the error is reported. A step
with `error` must fail with a protocol error. An error that is not a protocol error (a broken
connection, a timeout of the runner, a binding that cannot express the step) always fails the
scenario. After every step, any problem the host recorded (see [The host](#the-host)) fails the
scenario.

#### Binding steps (`runtime` and `fake`)

These go through the binding's public API. The outcome is the operation's `result` in its wire form
(protocol section 8), re-serialized as JSON, so a pattern names wire members such as `next`, `done`
and `pending`. A binding that drops a member when it is empty (for example `effects: []`) fails a
pattern that requires it, so scenarios check such members in places where the wire format requires
them.

| `op` | Members | The runner does | Outcome |
|---|---|---|---|
| `hello` | | Nothing: it reports the connection's handshake. | The runtime's hello reply, plus `negotiated`: the negotiated capability list (protocol section 3.3). The order is not significant, so check it with `$contains` or `$len`. |
| `start` | `run`, `task`, `config` | `start` with this run ID, task and configuration. | The `start` result. |
| `events` | `run`, `after`, `limit?`, `wait_ms?`, `types?` | One `events` call. | `{events, next, done}`. |
| `subscribe` | `run`, `after`, `count?`, `types?`, `timeout_ms?` | `subscribe`, then collects events until the subscription ends (`end` notification) or until `count` durable events have arrived. In the second case it closes the subscription (`unsubscribe`). Fails when neither happens within the timeout. | `{events, ephemeral, ended}`: durable events, ephemeral events, and whether the runtime ended the subscription. |
| `signal` | `run`, `input` | `signal`. | The `signal` result. |
| `resolve` | `run`, `request`, `response` | `resolve`. `response` is the wire form: `{"decision": "allow"\|"deny", "reason"?, "identity"?}` for an approval, or `{"value": ..., "identity"?}` for an input request. The runner maps it onto the binding's own types. | The `resolve` result. |
| `cancel` | `run`, `reason?` | `cancel`. | The `cancel` result. |
| `resume` | `run`, `retry_ms?` | `resume`. With `retry_ms`, it repeats the call every 50 ms or so, for at most that long, while it fails with `conflict` and `data.reason` `run_owned` (a lease of the killed process has not lapsed yet). | The `resume` result. |
| `result` | `run`, `wait_ms?` | One `result` call. | The `result` result. |
| `artifact` | `run`, `ref`, `offset?`, `limit?` | One `artifact` call. | The chunk: `{artifact, offset, next, eof, encoding, content}`. |
| `read_artifact` | `run`, `ref` | Reads the whole artifact with the binding's own reader when it has one (that reader must check the content against the descriptor). Otherwise it reads chunks from offset 0 until `eof` and checks the content itself: each chunk's `offset` is the requested one, `next` equals the number of bytes read so far, the total equals `artifact.bytes`, and its SHA-256 equals `artifact.digest`. A failed check fails the step. | `{artifact, size, text, json?}`: the descriptor, the byte count, the content as a string (`null` when it is not UTF-8), and the content parsed as JSON when it parses. |
| `await` | `run`, `status` or `event`, `timeout_ms?` | With `status`: calls `result` with `wait_ms` of at most 1000 until the run has that status. It fails at once when the run reaches a different final status (`completed`, `failed`, `cancelled`). With `event`: reads `events` from cursor 0 (`wait_ms` at most 1000) until a durable event matches the pattern. It fails when the page says `done` first. | With `status`: the `result` result. With `event`: the first matching event. |
| `calls` | `kind`, `name`, `expect`, `timeout_ms?` | Waits until what the host's handler `kind` (`controller`, `tool`, `model`, `policy`) `name` has seen matches `expect`. | `{invoked, cancelled, requests}`. See [Records](#records). |
| `restart` | `mode` | `kill`: kills the runtime process at once, as a crash would. `close`: closes its standard input and waits for it to exit. Then it connects a new runtime process with the same arguments, the same scenario directory and the same host. See [Restarting the runtime](#restarting-the-runtime). | None. |
| `files` | `expect` | Reads every path named in `expect`, relative to the scenario directory. | An object that maps each path to its content as text, or to `null` when the file does not exist. `expect` is the only member, and it must match. |
| `transcript` | `timeout_ms?` | (`fake` only) Waits until the fake runtime has played its whole transcript. Fails with the fake's own failure when it has one. | None. |

#### Raw steps

A `raw` scenario starts one `reins-runtime` process and has the runner write and read its lines
directly. The runner keeps a buffer of the messages the runtime wrote that no `receive` has taken
yet.

| `op` | Members | The runner does |
|---|---|---|
| `send` | exactly one of `line` (a string, written as UTF-8), `message` (a JSON value, serialized compactly) or `base64` (bytes, for invalid UTF-8); `newline?` | Writes those bytes to the runtime's standard input, then a line feed (0x0A) unless `newline` is `false`. It adds nothing else: no carriage return, no re-encoding, and no re-serialization of `line`. A `message` may use `$var` and `$repeat` (a 16 MiB line is written this way). |
| `receive` | `match?`, `expect?`, `save?`, `timeout_ms?` | Takes the first message from the buffer that matches `match` (any message when `match` is absent). Otherwise it reads new lines until one matches, buffering the others, for at most `timeout_ms`. The taken message must match `expect`. Each line the runtime writes must be a JSON object. A line that is not one fails the step. Receive steps never have `error`. |
| `close_input` | | Closes the runtime's standard input. |
| `closed` | `exit_code?`, `timeout_ms?` | Reads until the runtime closes its output and waits for it to exit. The exit code must equal `exit_code` when that is given. Then every message the runtime wrote must have been taken by a `receive`: a left-over message fails the step. This is how a scenario says "and nothing else". |
| `restart` | | Closes the runtime's input, waits for the process to exit, and starts a new one with the same arguments. |

The two halves of a malformed-message check are a `send` of a bad line, then either a `receive` of
the error reply (`match` on its `id`), or, for a connection fault (protocol section 2.7), a
`closed`. In the second case the runtime stops reading and exits 0, and no reply may be left over.

#### The fake runtime

In a `fake` scenario, the binding is attached to streams whose other end plays `fake`, in order:

| Item | The fake runtime does |
|---|---|
| `{"recv": pattern}` | Takes the first message from the binding that matches the pattern. That is either an earlier message that no `recv` took, or the next ones read from the binding, which are kept when they do not match. Each line from the binding must be JSON. The binding's requests and the steps' requests may interleave in any order, and the buffer makes the transcript independent of that order. |
| `{"send": template}` | Writes the message, serialized compactly, and a line feed. `$from` reads the message that the last `recv` took, typically `{"$from": "/id"}` to reply to it. |
| `{"send_line": "text"}` | Writes the text as it is, plus a line feed. Use it for lines that are not JSON or not valid messages. |
| `note` | A comment, allowed on any item. |

The handshake is part of the transcript: its first items are normally
`{"recv": {"op": "hello"}}` and a `send` of the hello reply. When an item fails (the binding closed
the connection first, or sent a line that is not JSON), the fake records the failure and closes its
output. The binding's pending calls then fail at once, and the failure is added to the failing
step's report. After the transcript, the fake keeps reading and discards input until the binding
closes the connection. `transcript` waits for the end of the transcript, and a scenario that
depends on the fake having seen something ends with it.

### The host

`host` describes the host that the runner's binding presents on the connection (protocol sections
8.2 and 8.12). A runner serves it with the binding's own mechanism for host-served controllers,
tools, models and policies.

| Member | Meaning |
|---|---|
| `capabilities` | The capabilities offered in hello. Absent means all twelve of version 1: `model`, `tool`, `finish`, `fail`, `input`, `checkpoint`, `signal`, `emit`, `children`, `verify`, `workspaces`, `budget`. |
| `controllers` | Name to `{decisions: [...]}`. |
| `tools` | Name to a tool specification (`description`, `input_schema`, `output_schema?`, `effects`, `idempotent`, `isolation?`, protocol section 5.2) plus `replies`. |
| `models` | Name to `{replies: [...]}`. |
| `policies` | Name to `{rules: [...]}`. |

**Controllers.** A decide request for controller `c` is answered from `c.decisions`. The request's
`state.step` (0 when the state has no `step`) selects decision `n`, and the reply's `state` is
`{"step": n + 1}` plus the decision's `state` members, which are not expanded. So a controller is a
script indexed by its own state, and it survives a restart of the runtime because the runtime
journals the state. A decision:

* `expect` (pattern): the request must match it. Otherwise the runner records a problem and replies
  with an `internal` error.
* `action` (template): the reply's `action` (protocol section 6.4). `$from` reads the request.
* `emit` (template): the reply's `emit` member (capability `emit`).
* `error` (error object): reply with this error instead of a decision. The runtime then fails the
  run with `controller_failed`.

A request whose step has no decision is a problem, and it gets an `internal` error. When a request
names no `controller` and the host serves exactly one controller, that controller answers.

**Tools and models.** The n-th invocation of a handler (n counted from 0 over the whole scenario,
across restarts) gets `replies[n]`, and once the list is exhausted every further invocation gets the
last item. A reply:

* `progress` (templates): sent first, in order, as stream items (`{"v": 1, "id": ..., "delta": ...}`).
* Then exactly one of these:
  * `value` (template) with optional `evidence`: the success reply. `$from` reads the invocation.
  * `error` (error object): the error reply, as given.
  * `block: true`: never answer on its own. Wait until the runtime sends a `cancel` notification
    for the invocation, then count a cancellation (`calls` `cancelled`) and reply with error
    `cancelled`. If no cancel arrives within the invocation's `deadline_ms` (at most 60 s), reply
    with `deadline_exceeded`.

**Policies.** The first rule whose `when` pattern matches the policy query (the invocation's `args`,
a PolicyQuery, protocol section 8.12) decides: the reply is `{decision, reason?, deadline_ms?}`
copied from the rule. A rule without `when` matches every query. A query that no rule matches gets
`{"decision": "deny", "reason": "no rule of the scenario's policy matches"}`.

**Requests.** What `$from`, `expect` and `calls.requests` see is this view of a request:

| Handler | View |
|---|---|
| controller | The decide request without `v` and `op`: `id`, `run`, `controller`, `state`, `event`, `budget`, and so on. |
| tool | `{"args": ..., "workspace": ...}`. `workspace` is present when the invocation carries a workspace handle. |
| model | `{"args": ...}`. |
| policy | The query, which is the invocation's `args`. |

<a id="records"></a>**Records.** For each handler the runner keeps `{invoked, cancelled, requests}`:
the number of invocations, the number of those that ended by cancellation (`block` replies only),
and the views of the requests in arrival order. Records persist across `restart`, so `calls` sees
both processes. A decide request is recorded before it is checked.

**Problems.** Anything a correct runtime never does is a problem that fails the scenario after the
current step: a decide request for a controller the host does not serve, one that `expect` refuses,
or one with no decision for its step; an invoke of a capability the host does not serve (it still
gets an `unsupported_capability` error reply); and, where the runner can see the wire, a line that
does not validate against the protocol's message schemas. A binding that answers such requests
itself should still let the runner see them, through a fallback handler or an error hook. If it
cannot, the scenario's own checks (`calls`, `types`) still catch the behaviour.

### Restarting the runtime

Recovery scenarios restart the runtime in the middle of a run (protocol section 9):

1. `restart` with `mode` `kill` sends SIGKILL to the runtime process, as a crash would, and waits
   for it to be reaped. With `close`, the runner closes the runtime's standard input and waits for
   the process to exit (the Rust runner also requires status 0). Either way, every call the binding still has in flight fails,
   and every served invocation in flight is abandoned.
2. The runner connects again exactly as at the start: same binary, same `runtime.args` (which name
   the SQLite store and the state directory under `{tmp}`), same working directory, same host
   (capabilities, `provides`, handlers). The new connection's handshake is not a step.
3. Saved variables and records are kept, and so are reply counters. The next step talks to the new
   process.

After a `kill`, the run may still be leased to the dead process. `resume` with `retry_ms` covers
the time until the lease lapses (the scenarios start the runtime with a short `--lease-ms`). A
binding that can only stop the runtime gracefully cannot express `kill`, which is a failure.

### Verdicts

Each scenario gets one outcome:

| Outcome | When |
|---|---|
| `passed` | Every step passed, and the host recorded no problem. |
| `failed` | Something did not hold, or the binding cannot express the scenario and it is not `optional`. |
| `unsupported` | The binding cannot express the scenario, and the scenario is `optional`. The runner must name what it cannot express in `detail`. |
| `expected_failure` | The scenario's `expected_failure` names this runner (or names no runners), and it failed. The run counts as successful. |
| `unexpected_pass` | The same, but it passed. The marker is stale. This fails the run, so the marker is removed when the defect is fixed. |

"Cannot express" means that the binding's public API has no way to do what a step or the host
needs. It does not mean that the runner has not been written yet. The Rust and Go runners express
every step, so neither reports `unsupported`.

## Results files

A runner writes `results/<runner>.json` (format: `schema/result.schema.json`):

```json
{
  "format": 1,
  "runner": "go",
  "package": "github.com/aryehlev/reins/bindings/go",
  "version": "0.1.0",
  "language": "Go 1.24.7",
  "transports": ["pipes", "attach", "raw"],
  "scenarios": [{"name": "cancel-model-call", "outcome": "passed"}]
}
```

`runner` is the runner's short name: lower case, equal to the file's stem, and the name that
`expected_failure.runners` uses. `transports` lists the transports the package offers: `pipes`,
`attach`, `raw`, and later `http` (protocol section 11). `scenarios` holds one entry for each
scenario run, sorted by name, with a `detail` string for anything that did not pass. A results
file must come from an unfiltered run.

## The matrix

`tools/matrix.py` reads every scenario and results file and writes `MATRIX.md` with these
sections: packages and their transports; a table for each category (scenarios by runner); the
capability, host-operation and served-extension coverage of each package (for each item, how many of
the scenarios that exercise it passed, and the other outcomes); known defects (`expected_failure`); optional scenarios;
and the details of everything that did not pass. The output depends only on its inputs. A
scenario without a result for a runner shows as "not run". The script exits 2 on a malformed
scenario or results file, and with `--check` it exits 1 when `MATRIX.md` is stale.

## Writing a runner

A runner for another binding is a test in that binding's own test suite that:

1. Finds `conformance/` relative to itself and loads every `scenarios/*.json`, sorted by name. It
   checks that `format` is 1 and that `name` equals the file stem, and validates each file against
   `schema/scenario.schema.json` when the language has a JSON Schema validator the binding's tests
   already use (Python's `jsonschema`, for example). A file that does not validate fails the whole
   run.
2. Honours `REINS_CONFORMANCE_ONLY`, `REINS_CONFORMANCE_RESULTS` and `REINS_RUNTIME`.
3. For each scenario (in parallel if it wants to, since scenarios are independent): creates the
   scenario directory, substitutes `{tmp}`, writes `files`, connects according to `transport`,
   serves `host`, runs the steps with the semantics above, then stops what it started (by process
   handle, never by name) and removes the directory.
4. Uses only the binding's public API for `runtime` and `fake` scenarios. Raw scenarios need only
   a subprocess with pipes.
5. Maps the binding's own types back to wire JSON for outcomes, and the step's wire JSON onto the
   binding's types for inputs. A member the binding cannot represent is a failure with a clear
   message ("the binding cannot express ...").
6. Writes `results/<runner>.json` and fails the test on any `failed` or `unexpected_pass`.
7. Adds its name to `RUNNER_ORDER` in `tools/matrix.py` if it should not sort after the others.

The four existing runners are reference implementations. They are 1,300 to 2,400 lines each, and most
of that is the host and the fake runtime. When a runner and a scenario disagree, check the scenario
against `protocol/README.md` first. A scenario encodes the specification, not any implementation.

## Adding a scenario

Name it `<category>-<what>`. Give it a `spec` list and an honest `capabilities` list, validate it
against the schema, and run it with every runner. It must be deterministic: no network, no
credentials, no terminal, and no timing it does not control. Waits go through `await`, `calls` and
`subscribe`, which wait for a condition, never for a fixed time. Where a runtime behaviour is racy
by design (for example the `cancel` notification the runtime may send for an in-flight decide when
the connection faults), leave that part out rather than checking it. If a scenario exposes a defect,
keep it, add `expected_failure` with the reason (and `runners` when only some bindings are
affected), and regenerate the matrix.

### Why the Rust runner is in `runtime/tests`

The Rust runner is an integration test of the `reins-runtime` crate (`runtime/tests/conformance/`)
rather than a crate of its own under `conformance/runner-rust` for these reasons:

* `cargo test -p reins-runtime --test conformance` builds the binary under test and hands the
  runner its path (`CARGO_BIN_EXE_reins-runtime`). The runner can never test a stale binary, and it
  needs no build step of its own.
* It runs wherever the runtime's tests run, and it is covered by the crate's `clippy` and `fmt`
  checks without a new workspace member.
* Its host side reuses `reins_protocol::codec` and the embedded schemas through the runtime's
  existing dev-dependencies. Every line the runtime writes is classified and validated as a strict
  host must (protocol section 2.7). This is the "through the runtime binary" option of the brief.
  It exercises the process boundary, which `serve()` in-process would skip.
