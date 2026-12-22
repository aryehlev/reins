# Reins compatibility suite

This directory holds the language-neutral compatibility suite of the Reins protocol, version 1
([`protocol/README.md`](../protocol/README.md)). A scenario is a JSON file that says what a host does
and what it must observe. Each binding has a runner that interprets the same files through that
binding's public API, and each runner writes a results file. [`MATRIX.md`](MATRIX.md) is generated
from those results files and shows, for each package, its transports and which capabilities, host
operations, served extensions and worker SDKs it has shown to work. Every runner plays every scenario
twice: over the scenario's own transport and over the HTTP transport of protocol section 11 (see
[The HTTP transport](#the-http-transport)), unless the scenario declares that it cannot be played
over one of them.

| Path | What it holds |
|---|---|
| `scenarios/*.json` | The scenarios. The file's stem is the scenario's `name`. |
| `schema/scenario.schema.json` | JSON Schema (draft 2020-12) of a scenario file. The Rust runner validates every file against it before it runs anything; a runner without a JSON Schema validator at hand (the Go runner, which uses the standard library and the public `reins` package only) checks `format` and `name` and relies on that. |
| `schema/result.schema.json` | JSON Schema of a runner's results file. Each result carries the digest of the scenario file it is for. |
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
# Rust runner. It builds reins-runtime and runs every scenario over its own transport and over
# HTTP, and the mutation check (about 20 s once built).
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

# Regenerate MATRIX.md, or check that it is up to date (exit status 1 when it is not, or when a
# result is stale: its scenario file changed after the run).
python3 conformance/tools/matrix.py
python3 conformance/tools/matrix.py --check
```

Every runner understands the same environment variables:

| Variable | Meaning |
|---|---|
| `REINS_CONFORMANCE_RESULTS=dir` | Write `dir/<runner>.json` after the run. |
| `REINS_CONFORMANCE_ONLY=a,b` | Run only the scenarios whose names contain one of these substrings. A filtered run writes no results file, so a partial run never replaces a full one. |
| `REINS_RUNTIME=path` | The `reins-runtime` binary to use. Without it, the Rust runner uses the binary cargo built for the test, and the other runners build one (or use `target/debug/reins-runtime`). |

A runner prints one line for each scenario and transport (its verdict and duration, and the reason
when it did not pass or is not applicable). The test fails when a scenario is `failed` or
`unexpected_pass` over either transport.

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
| `category` | yes | One of `results`, `signals`, `resolution`, `cancellation`, `recovery`, `permissions`, `host-extensions`, `workers`, `children` (child runs), `malformed`, `unknown-types`, `payloads`, `version`, `http` (the HTTP transport itself). MATRIX.md groups scenarios by category. |
| `title` | yes | One line for people and for the matrix. |
| `description` | no | Longer prose. |
| `spec` | yes | Sections of `protocol/README.md` that the scenario exercises, for example `"8.7"`. |
| `capabilities` | yes | Protocol capabilities that the scenario exercises, for the capability matrix. A scenario that exercises none has `[]`. |
| `transport` | yes | `runtime`, `raw` or `fake`. See [Transports](#transports). |
| `runtime` | no | `{"args": [...], "http_lease_ms"?: n}`: the arguments of `reins-runtime`, and the lease of a remote worker over HTTP. Without `args` the runtime has no arguments, which gives an in-memory store. Without `http_lease_ms` a lease has the runtime's default, 30000 ms; for when to set it, see [Leases](#leases). |
| `files` | no | Files to create in the scenario directory before the runtime starts: a relative path mapped to UTF-8 content. Parent directories are created. Paths with `..` are not allowed. |
| `host` | no | What the host offers and serves. See [The host](#the-host). Not allowed with `raw`. |
| `connect` | no | `{"error": pattern}`: connecting must fail with an error object that matches the pattern. The steps then run without a connection. Not allowed with `raw`. |
| `fake` | with `fake` | The fake runtime's transcript. See [The fake runtime](#the-fake-runtime). |
| `steps` | yes | The steps, run in order. |
| `optional` | no | `{"reason": "..."}`: a binding that cannot express the scenario may report it as `unsupported` instead of `failed`. |
| `expected_failure` | no | `{"reason": "...", "runners": ["go"]}`: a known defect makes the scenario fail for these runners, or for every runner when `runners` is absent. See [Verdicts](#verdicts). |
| `worker_packages` | no | The worker SDKs whose workers the scenario runs (`config.workers`, started by the runtime, or `remote_workers`): some of `python` (`reins.worker`), `typescript` (`reins/worker`) and `go` (the package `worker` of `bindings/go`). MATRIX.md counts the scenario for those SDKs. See [Worker scenarios](#worker-scenarios). |
| `not_applicable` | no | `{"http": "why"}` or `{"pipes": "why"}`: the one transport the scenario cannot be played over, with the reason (at least 10 characters). `pipes` stands for the scenario's own transport. Required with `http` for transports `raw` and `fake`; required with `pipes` with `remote_workers`. See [The HTTP transport](#the-http-transport). |
| `remote_workers` | no | Over HTTP only: worker processes that the runner starts and that connect to the runtime's endpoint as remote workers (protocol section 11.6). See [Remote workers](#remote-workers). Only with transport `runtime` and `not_applicable.pipes`. |

### The scenario directory and placeholders

A runner gives each scenario a fresh, empty scratch directory. It uses the canonical path of that
directory, with symbolic links resolved (on macOS `/tmp` is a link, and the runtime reports
canonical paths). Before anything else, the runner replaces these placeholders in every string
value of the scenario (member names are not changed):

| Placeholder | Replaced by |
|---|---|
| `{tmp}` | The scenario directory. |
| `{repo}` | The root of the repository, canonical: worker scenarios name the workers' source files with it. |
| `{python}` | The absolute path of a Python 3.10 or later interpreter: the one running the runner (Python runner), or `python3` on `PATH`. |
| `{node}` | The absolute path of a Node.js 22.18 or later (it runs `.ts` files): the one running the runner (TypeScript runner), or `node` on `PATH`. |
| `{gobin}` | A directory holding the Go test workers, built once per runner process with `go -C {repo}/bindings/go build -o <dir>/ ./worker/internal/testworkers/...`, the first time a scenario names `{gobin}`. `go` is the toolchain running the runner (Go runner) or `go` on `PATH`; without one the scenario fails and says so. The directory holds `controller`, `texttool`, `remote`, `policies` and, since protocol revision 1.4, `extensions` (with `.exe` on Windows). |

A runner looks for an interpreter only when the scenario names its placeholder; when there is none,
the scenario fails and says which interpreter it needs. Then the runner writes `files`, and it
starts every runtime process with the scenario directory as its working directory. When the
scenario ends, the runner stops every process it started and removes the directory.

### Transports

| `transport` | The runner | MATRIX.md transport |
|---|---|---|
| `runtime` | Connects the binding to a real `reins-runtime` process, started with `runtime.args`. The binding starts the process and speaks JSON Lines over its standard input and output. The steps are host operations made through the binding. | `pipes` |
| `fake` | Attaches the binding to a fake runtime over in-process streams (two pipes) and has the fake play `fake`. This tests what the binding itself does with replies and notifications that a correct runtime would not produce on demand: unknown event types, a hello reply that chooses an unsupported version, malformed lines (see [Malformed lines from the runtime](#malformed-lines-from-the-runtime)). | `attach` |
| `raw` | Starts `reins-runtime` with `runtime.args` and writes and reads lines on its standard input and output itself, without the binding. The steps are [raw steps](#raw-steps). This tests the runtime's handling of malformed input, which a binding never sends. It tests the runtime, not the runner's package: MATRIX.md marks these results † and counts them apart from the package's. | none (runtime only) |

A runner must support all three. A binding that has no way to attach to caller-provided streams
cannot express `fake` scenarios. That is a failure, not a skip, unless the scenario is `optional`.

For `runtime` and `fake`, connecting includes the hello exchange (protocol section 3). The host's
hello offers `protocol {"min": 1, "max": 1}`, the host's `capabilities`, and a `provides` list of
the controllers, tools (with their specification), models and policies in `host`, except those
`host.deferred` names. A hello reply whose `protocol` is not 1 must fail the connection with
`unsupported_version`. Connecting fails when the scenario has `connect` and connecting succeeded,
when connecting failed and the scenario has no `connect`, and when the error does not match
`connect.error`.

<a id="connecting"></a>**The provide that follows hello** (protocol sections 3.2 and 8.15, revision
1.4). `hello` cannot carry a controller's `capabilities`, a model's `features`, context builders or
observers. When the host offers the host capability `provide` and the runtime's hello reply lists
it, connecting goes on with one `provide` request, before the first step, whose `provides` holds
every controller of `host` that has `capabilities` (`{name, capabilities}`), every model that has
`features` (`{name, features}`), and every context builder and observer (`{name}`), except those
`host.deferred` names; it is not sent when there are none. This is what the bindings' own connect
does for a host whose served items need it. Without `provide` on both sides nothing more is sent:
controllers and models are served as `hello` provided them, without those members, and the host
serves no context builder and no observer. The handshake's `provide` is not a step, and a
`restart` repeats it.

### The HTTP transport

Each scenario is played a second time over the HTTP transport of protocol section 11, through the
binding's HTTP option (`reins.ConnectHTTP` in Go, `Client.connect_http` in Python,
`Client.connectHTTP` in TypeScript; the Rust runner's own bridge, see
[below](#why-the-rust-runner-is-in-runtimetests)). MATRIX.md shows the two outcomes side by side.

A scenario that cannot be played over HTTP says why in `not_applicable.http`, and the schema
requires it where HTTP has nothing to offer: transports `raw` and `fake` (there is no HTTP form of
the runner's own lines or of a fake runtime attached to the binding's streams). A scenario whose
`config.policy` is of kind `host` declares it too, because over HTTP the runtime refuses that kind
(protocol section 11.4); its HTTP counterpart, if any, is a scenario of its own that names the policy
as kind `worker` (`permissions-worker-policy-cancelled` for `permissions-host-policy-cancelled`).
Before revision 1.4 a host that served policies could not be played over HTTP at all. A scenario that
exists only over HTTP says why in `not_applicable.pipes`. A runner reports such a pair as
`not_applicable` with the scenario's reason in `detail`, and never skips a pair silently.

Over HTTP, the runner:

1. Writes `settings.json` and one token file for each principal (mode 0600) under `{tmp}/.http`.
   The tokens are random strings generated for the run (`test-token-` and 56 hex digits), written
   nowhere else, and never printed. The settings are `http.principals` (below), `heartbeat_ms` 1000
   and, only when the scenario has `runtime.http_lease_ms`, `lease_ms` with that value (see
   [Leases](#leases)).
2. Starts `reins-runtime` in the scenario directory with `runtime.args` and `--settings
   {tmp}/.http/settings.json --http 127.0.0.1:0 --http-address-file {tmp}/.http/address`, and
   reads the endpoint's address once that file holds a whole line. Then it starts the scenario's
   `remote_workers`.
3. Connects the host with the token of `conformance-host`. The host's controllers, tools and
   models are served as the remote worker `conformance-host`: the announcement (`POST
   /v1/workers/conformance-host/hello`) offers what the pipe hello's `provides` would, and the
   host's handlers run on leased requests (protocol section 11.6). The `hello` step reports the
   announcement's `HostHelloResult`. A `start` whose `config.controller` is a controller of kind
   `host` that the host serves goes out with `{"kind": "worker", "worker": "conformance-host"}`
   instead, and with `config.workers.conformance-host` `{"kind": "remote"}`; the bindings' HTTP
   options do this themselves, as they would for an application. When the host serves policies,
   the remote worker serves them too (protocol section 11.6, revision 1.4): it lists the worker
   capability `policies` in its first announcement, without `provides.policies`, and once the
   response lists `policies` it announces again with them. A policy query reaches it as a leased
   `invoke` of `policy:<name>`. A `start` names such a policy as
   `{"kind": "worker", "worker": "conformance-host", "name": ...}` itself; the runner does not
   rewrite a policy of kind `host`. In the same way (revision 1.4), when the host has what
   [the provide that follows hello](#connecting) would send, the remote worker lists the worker
   capability `provide` in its first announcement, and once the response lists `provide` it
   announces again with the controllers' `capabilities`, the models' `features` and the context
   builders and observers. It lists the worker capability `artifacts` when a tool of the host has
   `puts`, and a put is then the lease step `artifact_put`. The `deferred` items are left out of
   the announcements until a `provide` step names them; a `provide` step announces again with the
   provides changed (the binding's update of a remote worker), and its outcome is the
   `ProvideResult` of what the worker now announces.
4. Plays the steps. Host operations are the requests of section 11.4, subscriptions are event
   streams (section 11.5) that reconnect with `Last-Event-ID` and deliver each durable event once,
   and errors come back as the same protocol error objects as over pipes. An answer that is not one
   of section 11.3 (a status outside its table, a status that is not that of the error code it
   carries, a body that is not JSON or not an `ErrorBody`) is a transport failure and fails the
   scenario.
5. Stops the remote workers by process ID, closes the connections, and stops the runtime with
   SIGTERM. It must exit with status 0.

The principals of the endpoint:

| Principal | Settings | Used by |
|---|---|---|
| `conformance-host` | `host`, `workers: ["conformance-host"]`, `act_for_others`, `process_workers` | The host: every step without `principal`, and the remote worker that serves the host's handlers. |
| `conformance-restricted` | `workers: ["conformance-nobody"]` | Steps with `"principal": "restricted"`: a principal that may serve a worker but not call host operations. |
| `conformance-limited` | `host` | Steps with `"principal": "limited"`: a host principal without `act_for_others`. |
| `conformance-tenant` | `host`, `runs: "own"` | Steps with `"principal": "tenant"`: a host principal that reaches only the runs it started (protocol section 11.2, revision 1.4). |
| `conformance-workers` | `workers`: the names of `remote_workers` | The scenario's remote workers. Present only when the scenario has some. |
| none | | Steps with `"principal": "unknown"`: a fresh token that no principal has. |

`restart` over HTTP stops the runtime (`kill`: SIGKILL; `close`: SIGTERM, which must end it with
status 0) and starts it again with the same arguments on the same address, so a recovery scenario
continues on the same SQLite file. The connections stay: what was in flight fails, event streams
reconnect, and the host's remote worker announces itself again when a lease answers `conflict`
with `data.reason` `hello_required`.

The scenarios of category `http` check the transport itself:

* `http-auth`: an unknown token, a principal without host rights and an identity a principal may
  not name each fail with their protocol error (`principal` steps), and the run is unaffected.
* `http-status-codes`: errors reach the host with their codes and data. Over HTTP each travels with
  the status of section 11.1, which the binding checks; over pipes the same steps give the same
  errors.
* `http-subscribe-resume`: an event stream opened before the runtime is killed and started again on
  the same SQLite file delivers every durable event once and in order, then ends (`subscribe` with
  `background`, then `collect`).
* `http-start-denied-settings`: a `start` by `conformance-limited`, which may not start process
  workers, that names one is refused with `denied`, `data.source` `settings`, `data.reason`
  `process_workers_not_allowed` and `data.path` the worker's entry, and creates nothing (protocol
  sections 4.3 and 8.3, revision 1.4).
* `http-run-scope`: for `conformance-tenant`, every host operation on a run the host started fails
  with `not_found` and `data.run`, as for a run that does not exist, a `resolve` with another
  identity included (the run is not found before the identity is checked); a `start` with that run's
  ID answers `conflict` (`run_exists`); the tenant's own run works, and the host reaches it too
  (protocol section 11.2, revision 1.4).

`workers-remote-tools` and `workers-remote-go` (category `workers`) run tools served by remote
workers of other languages, and `workers-remote-durable-lease` a lease that survives a restart; see
[Remote workers](#remote-workers) and [Restarting the runtime](#restarting-the-runtime).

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
| `principal` | (binding steps that call the runtime) Over HTTP: send the step with the token of another principal, `unknown`, `restricted`, `limited` or `tenant` (see [The HTTP transport](#the-http-transport)). Only in scenarios with `not_applicable.pipes`. |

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
| `subscribe` | `run`, `after`, `count?`, `background?`, `types?`, `timeout_ms?` | `subscribe`, then collects events until the subscription ends (`end` notification) or until `count` durable events have arrived. In the second case it closes the subscription (`unsubscribe`). Fails when neither happens within the timeout. When the binding ends the subscription with a protocol error (a notification that does not validate), the step fails with that error. With `background` (a name), it only subscribes: the subscription keeps collecting under that name, across later steps, until a `collect` step reads it. | `{events, ephemeral, ended}`: durable events, ephemeral events, and whether the runtime ended the subscription. With `background`, `{}`. |
| `collect` | `subscription`, `count?`, `types?`, `timeout_ms?` | Reads the subscription that a `subscribe` step with `background` opened under that name, as `subscribe` would: until it ends or holds `count` durable events (then it closes it). | `{events, ephemeral, ended}` of everything it delivered since it was opened. |
| `signal` | `run`, `input` | `signal`. | The `signal` result. |
| `resolve` | `run`, `request`, `response` | `resolve`. `response` is the wire form: `{"decision": "allow"\|"deny", "reason"?, "identity"?}` for an approval, or `{"value": ..., "identity"?}` for an input request. The runner maps it onto the binding's own types. | The `resolve` result. |
| `cancel` | `run`, `reason?` | `cancel`. | The `cancel` result. |
| `resume` | `run`, `retry_ms?` | `resume`. With `retry_ms`, it repeats the call every 50 ms or so, for at most that long, while it fails with `conflict` and `data.reason` `run_owned` (a lease of the killed process has not lapsed yet). | The `resume` result. |
| `result` | `run`, `wait_ms?` | One `result` call. | The `result` result. |
| `artifact` | `run`, `ref`, `offset?`, `limit?` | One `artifact` call. | The chunk: `{artifact, offset, next, eof, encoding, content}`. |
| `read_artifact` | `run`, `ref` | Reads the whole artifact with the binding's own reader when it has one (that reader must check the content against the descriptor). Otherwise it reads chunks from offset 0 until `eof` and checks the content itself: each chunk's `offset` is the requested one, `next` equals the number of bytes read so far, the total equals `artifact.bytes`, and its SHA-256 equals `artifact.digest`. A failed check fails the step. | `{artifact, size, text, json?}`: the descriptor, the byte count, the content as a string (`null` when it is not UTF-8), and the content parsed as JSON when it parses. |
| `await` | `run`, `status` or `event`, `timeout_ms?` | With `status`: calls `result` with `wait_ms` of at most 1000 until the run has that status. It fails at once when the run reaches a different final status (`completed`, `failed`, `cancelled`). With `event`: reads `events` from cursor 0 (`wait_ms` at most 1000) until a durable event matches the pattern. It fails when the page says `done` first. | With `status`: the `result` result. With `event`: the first matching event. |
| `calls` | `kind`, `name`, `expect`, `timeout_ms?` | Waits until what the host's handler `kind` (`controller`, `tool`, `model`, `policy`, and since revision 1.4 `context_builder` and `observer`) `name` has seen matches `expect`. | `{invoked, cancelled, requests}`, for an observer also `events`. See [Records](#records). |
| `provide` | `provides?`, `withdraw?` (at least one) | `provide` through the binding's API (protocol section 8.15, revision 1.4). `provides` names items of `host` per kind (`controllers`, `tools`, `models`, `policies`, `context_builders`, `observers`); the runner sends each as `hello` and [the provide that follows it](#connecting) would (a tool with its specification, a controller with its `capabilities`, a model with its `features`) and serves it from then on. `withdraw` names what to withdraw per kind; names the host does not serve are sent too. Over HTTP the host's remote worker announces again with the provides changed (see [The HTTP transport](#the-http-transport)). | The `ProvideResult`: `{provides}` with all six kinds, each sorted. |
| `restart` | `mode` | `kill`: kills the runtime process at once, as a crash would. `close`: closes its standard input and waits for it to exit. Then it connects a new runtime process with the same arguments, the same scenario directory and the same host. See [Restarting the runtime](#restarting-the-runtime). | None. |
| `release` | `hold` | Lets every reply of a host-served tool or model that waits on `hold` go, and every later one at once (see [The host](#the-host)). | None. |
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

#### Malformed lines from the runtime

The `malformed-runtime-*` scenarios have the fake write what a correct runtime never writes, and
check what every binding does with it (protocol section 2.7, read from the host's side):

| Scenario | The fake writes | Every binding |
|---|---|---|
| `malformed-runtime-not-json` | a line that is not JSON | treats it as a fault of the connection: the call in flight fails with `invalid_message`, the binding closes the connection, and later calls fail with `invalid_message` too. |
| `malformed-runtime-not-object` | a JSON array | the same. |
| `malformed-runtime-no-id` | a reply whose `id` is not a string | the same: a reply that cannot be matched to a request is a fault. |
| `malformed-runtime-oversized-line` | a reply of more than 16 MiB | the same: the line is over the limit of section 2.1. |
| `malformed-runtime-replies` | replies and a notification that fail validation, on one connection | fails only the request concerned, and keeps the connection: a reply without `v` fails with `invalid_message` and `data.path` `/v` (a missing member); a reply framed with `v` 2 fails with `unsupported_version` and `data` `{"received": 2, "supported": {"min": 1, "max": 1}}`; a reply with an `id` that no request has is discarded, and the real reply still answers; a reply with both `result` and `error` fails with `invalid_message`; an `event` notification whose `event` is not an object ends the subscription with `invalid_message`, and the binding sends `unsubscribe`. |

### The host

`host` describes the host that the runner's binding presents on the connection (protocol sections
8.2 and 8.12). A runner serves it with the binding's own mechanism for host-served controllers,
tools, models and policies.

| Member | Meaning |
|---|---|
| `capabilities` | The capabilities offered in hello. Absent means all of version 1 up to `deadline`: `model`, `tool`, `finish`, `fail`, `input`, `checkpoint`, `signal`, `emit`, `children`, `verify`, `workspaces`, `budget` and, since protocol revision 1.4, `deadline`. `run_info` and the host capabilities `provide` and `artifacts` (revision 1.4) are offered only when listed. |
| `controllers` | Name to `{capabilities?, decisions: [...]}`. `capabilities` (revision 1.4) is what the controller declares (`ProvidedController.capabilities`, protocol section 3.2); it travels in [the provide that follows hello](#connecting). |
| `tools` | Name to a tool specification (`description`, `input_schema`, `output_schema?`, `effects`, `idempotent`, `isolation?`, protocol section 5.2) plus `puts?` (revision 1.4) and `replies`. |
| `models` | Name to `{features?, replies: [...]}`. `features` (revision 1.4) are the chat features the model declares (`structured`, `image`, `document`, protocol section 7.7); they travel like a controller's `capabilities`. |
| `policies` | Name to `{rules: [...]}`. |
| `context_builders` | (revision 1.4) Name to `{replies: [...]}`: a context builder (protocol section 7.9), invoked as `context:<name>`, provided in the provide that follows hello. |
| `observers` | (revision 1.4) Name to `{replies?: [...]}`: an observer (protocol section 7.9), invoked as `observer:<name>` with batches of events, provided in the provide that follows hello. Without `replies` it answers every batch with `{}`. |
| `deferred` | (revision 1.4) Names of items above, per kind (`controllers`, `tools`, `models`, `policies`, `context_builders`, `observers`), that the host does not provide when it connects: neither `hello` nor the provide that follows it names them, until a [`provide` step](#binding-steps-runtime-and-fake) does. |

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

**Child runs** (category `children`; protocol sections 6.4 and 10.11, revision 1.4). A child run's
decide requests reach the same host as its parent's, with `controller` set to the controller its
child specification names (else the parent's) and with a `state` of its own, so a child's controller
starts at decision 0 and its records name the child's run ID. Over HTTP they are leased to the
host's remote worker, like the parent's. A step's `run` is not a template, so steps name child runs
by the IDs that the reference runtime derives, `<parent>/<revision>/<key>` (the child `a` of the
`spawn` that run `fan` decided at revision 0 is `fan/0/a`). Runners need no new step for children.

**Tools, models, context builders and observers.** The n-th invocation of a handler (n counted
from 0 over the whole scenario, across restarts) gets `replies[n]`, and once the list is exhausted
every further invocation gets the last item. A context builder's `value` is a `ContextValue`, and an
observer's value is ignored by the runtime (protocol section 7.9). A reply:

* `progress` (templates): sent first, in order, as stream items (`{"v": 1, "id": ..., "delta": ...}`).
* Then exactly one of these:
  * `value` (template) with optional `evidence`: the success reply. `$from` reads the invocation.
  * `error` (error object): the error reply, as given.
  * `block: true`: never answer on its own. Wait until the runtime sends a `cancel` notification
    for the invocation, then count a cancellation (`calls` `cancelled`) and reply with error
    `cancelled`. If no cancel arrives within the invocation's `deadline_ms` (at most 60 s), reply
    with `deadline_exceeded`.
* `hold` (a name), with `value` or `error`: after the progress items, wait until a `release` step
  names this hold (at once when one already has), then reply. Meanwhile a `cancel` ends the
  invocation as with `block`. Over HTTP the invocation is a lease of the host's remote worker,
  which keeps it alive while it waits, across a `restart` too (see below).

**Puts** (revision 1.4). A tool with `puts` creates those artifacts on every invocation, in order,
after the progress items and before it replies or waits on a `hold`: each item is the `params` of a
`put_artifact` without `invoke` (`kind` `json`, `text`, `log` or `binary`, `content`, `encoding?`,
`media_type?`; protocol sections 7.10 and 8.16). On the pipe the binding sends the host operation
`put_artifact` naming the invocation (host capability `artifacts`); over HTTP the host's remote
worker sends the lease step `artifact_put`. The view of the invocation gains `puts`, the
`ArtifactRef`s in order, which a reply's `value` reads with `$from` (`{"$from": "/puts/0/ref"}`), and
the recorded view has them too. A put that fails is a problem, and the handler replies with its
error.

**Policies.** The first rule whose `when` pattern matches the policy query (the invocation's `args`,
a PolicyQuery, protocol section 8.12) decides: the reply is `{decision, reason?, deadline_ms?}`
copied from the rule. A rule without `when` matches every query. A query that no rule matches gets
`{"decision": "deny", "reason": "no rule of the scenario's policy matches"}`. A rule with
`block: true` instead of `decision` never answers: like a `block` reply of a tool, it waits until
the runtime cancels the query (a `cancel` notification, or over HTTP a refused renewal of its lease),
counts a cancellation and replies with error `cancelled`, or replies `deadline_exceeded` at the
query's `deadline_ms` (at most 60 s). `permissions-host-policy-cancelled` and
`permissions-worker-policy-cancelled` use it (protocol section 7.8, revision 1.4).

**Requests.** What `$from`, `expect` and `calls.requests` see is this view of a request:

| Handler | View |
|---|---|
| controller | The decide request without `v` and `op`: `id`, `run`, `controller`, `state`, `event`, `budget`, and so on. |
| tool | `{"args": ..., "workspace": ..., "puts": ...}`. `workspace` is present when the invocation carries a workspace handle, `puts` when the tool has `puts`. |
| model | `{"args": ...}`. |
| policy | The query, which is the invocation's `args`. |
| context builder | `{"args": ..., "options": ..., "workspace": ...}` (revision 1.4): `args` is the `ContextArgs` (`role`, `args`, `max_tokens?`, `max_bytes?`), `options` the invocation's `options` and `workspace` its workspace handle, each present when the invocation carries it. |
| observer | The batch, which is the invocation's `args`: `{"events": [...], "dropped"?: n}` (revision 1.4). |

<a id="records"></a>**Records.** For each handler the runner keeps `{invoked, cancelled, requests}`:
the number of invocations, the number of those that ended by cancellation (`block` replies and `block`
policy rules only), and the views of the requests in arrival order. For an observer it also keeps
`events`: the events of all its batches, in the order they arrived, so that a pattern need not know
how the runtime cut them into batches. Records persist across `restart`, so `calls` sees both
processes. A decide request is recorded before it is checked.

<a id="leases"></a>**Leases.** Over HTTP a handler can be called twice for one request. When a lease
expires without a reply, the runtime offers a `decide`, a model call or a call of an idempotent tool
again with the same `id` (protocol section 11.6), and `invoked` counts both calls. A runner that
stands still for longer than the lease, as on a loaded machine, would fail a scenario that way. So no
runner sets a lease of its own: every lease has the runtime's default, 30000 ms, and a call too many
is a fault.

A scenario sets a shorter lease, `runtime.http_lease_ms`, only when it waits for one:

* A handler learns of a cancellation when it renews its lease, after half of it: `cancel-model-call`,
  `cancel-tool-call` and `permissions-worker-policy-cancelled`.
* The runtime learns that a worker is gone when the lease expires: `workers-remote-tools`.

The schema allows no less than 10000 ms, the least that the protocol recommends. With it these
scenarios take 5 or 10 seconds over HTTP, and a runner may stand still for 5 seconds at any time. The
runners start them first, so that they do not hold up the end of the suite.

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
   and every served invocation in flight is abandoned. Over HTTP the runner stops and starts the
   runtime behind the same address instead, and the connections stay (see
   [The HTTP transport](#the-http-transport)). There the host's remote worker lists the worker
   capability `durable_leases` (protocol section 11.6, revision 1.4) and keeps it: a leased tool or
   model invocation that is still running (a `hold` reply) is not abandoned; the worker keeps
   renewing its lease and sending its steps again, with a growing delay, until they are answered or
   the lease would have expired, so the runtime restores the lease and takes the reply
   (`workers-remote-durable-lease`).
2. The runner connects again exactly as at the start: same binary, same `runtime.args` (which name
   the SQLite store and the state directory under `{tmp}`), same working directory, same host
   (capabilities, `provides`, handlers) and, when both sides list `provide`, the same
   [provide that follows hello](#connecting), still without `deferred` items, even those that a
   `provide` step added before the restart. The new connection's handshake is not a step.
3. Saved variables and records are kept, and so are reply counters. The next step talks to the new
   process.

After a `kill`, the run may still be leased to the dead process. `resume` with `retry_ms` covers
the time until the lease lapses (the scenarios start the runtime with a short `--lease-ms`).
`recovery-kill-takeover` is the exception: it keeps the runtime's default lease (60 s) and gives
`resume` 3 s, so it passes only when the new process takes the runs over at once because the
operating system guarantees that the killed one ended (protocol section 10.3, revision 1.4). A
binding that can only stop the runtime gracefully cannot express `kill`, which is a failure.

### Worker scenarios

Scenarios of category `workers` check that workers written with the worker SDKs serve a host
written in another language. The run's `config.workers` names worker processes that the runtime
starts and stops itself (protocol section 8.12):

* `workers-tool-workers`: the host's own controller calls `text.upper`, served by a TypeScript tool
  worker (`{node} {repo}/bindings/typescript/test/workers/text-tool-worker.ts`), then `text.stats`,
  served by a Python tool worker (`{python} {repo}/bindings/python/tests/workers/text_tool_worker.py`,
  with `env` `PYTHONPATH` `{repo}/bindings/python/src`).
* `workers-controller-worker`: a TypeScript controller worker drives a run whose tools are the
  Python tool worker and the built-in `workspace.read` and `workspace.write`, in a local workspace
  under `{tmp}`.

* `workers-go-workers`: a Go controller worker (`{gobin}/controller`, a `reins.Script` named
  `go-words` served with the package `worker` of `bindings/go`) reads a file with the built-in
  `workspace.read`, upper-cases it with `text.upper` from the TypeScript tool worker, counts its
  words with `text.words` from the Go tool worker (`{gobin}/texttool`), emits `x_go.counted` and
  finishes. Its workers are processes the runtime starts, so it is played over pipes only.

`workers-tool-workers` has a second run, and `workers-remote-tools` a last one, that call
`text.crash`: a tool of the Python test worker that is not idempotent and whose worker exits with
status 3 during the call. The runtime reconciles the interrupted effect at once (protocol section
10.3, revision 1.4): `effect.reconciled` with outcome `unknown` comes before `tool.failed` with
`unknown_outcome`. A runner does not treat a worker that exited on its own as a failure.

Every runner plays them through its own binding, so each worker SDK is checked with a Rust, Go,
Python and TypeScript host. `worker_packages` names the SDKs a scenario runs, and MATRIX.md has a
"Worker packages" table of them. The Go test workers live in
`bindings/go/worker/internal/testworkers/{controller,texttool,remote,extensions}`: `texttool` serves
`text.words` (`{"text"}` to `{"words", "served_by": "go"}` with the evidence `words`, summary
`<n> words`), `remote` serves the same tool as a remote worker, `controller` serves `go-words`, and
`extensions` is the Go [extensions test worker](#the-extensions-test-worker).
These scenarios need Python 3.10 or later, Node.js 22.18 or later and, for `{gobin}`, a Go toolchain
wherever they run (see [placeholders](#the-scenario-directory-and-placeholders)).

#### The extensions test worker

The worker scenarios of protocol revision 1.4 (`workers-run-info`,
`workers-controller-capabilities`, `workers-context-builder` and `workers-artifacts`) run one test
worker of each worker SDK, the same program for all four, started by the runtime as a process
(`config.workers`, protocol section 8.12) over pipes and over HTTP alike:

| SDK | Command |
|---|---|
| Python | `{python} {repo}/bindings/python/tests/workers/extensions_worker.py`, with `env` `PYTHONPATH` `{repo}/bindings/python/src` |
| TypeScript | `{node} {repo}/bindings/typescript/test/workers/extensions-worker.ts` |
| Go | `{gobin}/extensions`, built from `bindings/go/worker/internal/testworkers/extensions` |

Its hello result offers `model`, `tool`, `finish`, `fail` and `run_info` and the worker
capabilities `provide` and `artifacts` (protocol sections 3.2 and 3.3). Every value it returns and
every output it finishes with has a member `served_by`: `"python"`, `"typescript"` or `"go"`. It
serves:

* Controller `ext.run-info`, which declares no capabilities. At its first decide request it
  finishes with `{"run_info": ..., "served_by": ...}`: the request's `run_info`, or `null` when the
  request has none.
* Controller `ext.signals`, which declares `input` and `signal` in its `provides`: in its hello
  result over a pipe (the result lists `provide`) and in its second announcement over HTTP
  (protocol sections 7.2 and 11.6). At its first decide request it asks for input (`{"type": "input", "prompt": "Steer?"}`).
  At the decide request that carries the input's response it finishes with
  `{"signals": [...], "value": ..., "served_by": ...}`: the `input` of each item of the request's
  `signals`, in order (an empty list without them), and the response's value.
* Controller `ext.plain`, which declares `input` only. It asks for input like `ext.signals` and
  then finishes with `{"value": ..., "served_by": ...}`.
* Tool `ext.capture` (`{"content": string}`, `effects` `[]`, `idempotent` `true`). It puts an
  artifact of kind `json` whose content is `args.content`, media type `application/json`; puts an
  artifact of kind `text` with the content `not for parity` and keeps its reference in memory for
  the run; then tries to put an artifact of kind `diff`, which the runtime refuses, and keeps the
  error's code (`invalid_message`; an SDK that refuses such a put before sending it uses the same
  code). It returns `{"ref": <the json artifact's ref>, "diff_refused": <code>, "served_by": ...}`.
* Tool `ext.parity` (`{"baseline": string}`, `effects` `[]`, `idempotent` `true`). It reads the
  artifact `args.baseline` and parses its content as JSON, then reads the reference that
  `ext.capture` kept for the run and keeps the error's code (`not_found`: no request of this call
  names it, protocol section 7.10). It returns
  `{"baseline": <the parsed content>, "secret": <code>, "served_by": ...}`.
* Context builder `ext.context` (protocol section 7.9). It returns the invocation's `args.args`
  with the message `{"role": "user", "content": "Context from <sdk>."}` before the first message
  (`<sdk>` is the `served_by` value), and `items`
  `[{"source": "worker", "ref": "<sdk>", "bytes": <the message's content length in UTF-8 bytes>, "selected": true}]`.

A reference the worker reads or puts is checked by the runtime, not by the worker: the worker does
not check what it reads, so a runtime that answered a read it must refuse fails the scenario through
the values above.

#### Remote workers

`workers-remote-tools` runs the same tool code as `workers-tool-workers`, served over HTTP instead:
the TypeScript worker SDK's HTTP transport (`serveHTTP`) serves `text.upper` and the Python worker
SDK's (`serve_http`) serves `text.stats`, and the run's `config.workers` names them with entries of
kind `remote`. `workers-remote-go` does the same with the Go worker package's HTTP transport
(`worker.ServeHTTP`, `{gobin}/remote`) serving `text.words`. A scenario's `remote_workers` maps each
worker name to `{"command": [...], "env"?: {...}}` (with the placeholders `{repo}`, `{python}`,
`{node}` and `{gobin}`). Over HTTP, after the runtime is
listening, the runner writes the token of `conformance-workers` to `{tmp}/.http/worker-<name>.token`
and starts each command with these environment variables, plus `env`:

| Variable | Value |
|---|---|
| `REINS_URL` | The endpoint, `http://127.0.0.1:<port>`. |
| `REINS_TOKEN_FILE` | The token file. The token is never in the environment or on a command line. |
| `REINS_WORKER` | The worker's name: the key in `remote_workers`. |

The worker announces itself and prints a line `ready`; a worker that does not within 30 s fails the
scenario, with what it wrote on standard error. After the steps, the runner stops it by process ID;
one that has already exited (as the Python worker does in the last run of `workers-remote-tools`)
is only reaped.

### Verdicts

Each scenario gets one outcome for each transport it is played over:

| Outcome | When |
|---|---|
| `passed` | Every step passed, and the host recorded no problem. |
| `failed` | Something did not hold, or the binding cannot express the scenario and it is not `optional`. |
| `unsupported` | The binding cannot express the scenario, and the scenario is `optional`. The runner must name what it cannot express in `detail`. |
| `expected_failure` | The scenario's `expected_failure` names this runner (or names no runners), and it failed. The run counts as successful. |
| `unexpected_pass` | The same, but it passed. The marker is stale. This fails the run, so the marker is removed when the defect is fixed. |
| `not_applicable` | The scenario declares the transport in `not_applicable`. `detail` is the scenario's reason. |

"Cannot express" means that the binding's public API has no way to do what a step or the host
needs. It does not mean that the runner has not been written yet. All four runners express every
step, so none reports `unsupported`.

## Results files

A runner writes `results/<runner>.json` (format: `schema/result.schema.json`):

```json
{
  "format": 1,
  "runner": "go",
  "package": "github.com/aryehlev/reins/bindings/go",
  "version": "0.1.0",
  "language": "Go 1.24.7",
  "transports": ["pipes", "attach", "raw", "http"],
  "scenarios": [
    {
      "name": "cancel-model-call",
      "transport": "http",
      "digest": "36b6e965f395ac81f88d8e82334c31b11079aadceeb83e9108d15f90ed8a3970",
      "outcome": "passed"
    },
    {
      "name": "cancel-model-call",
      "transport": "pipes",
      "digest": "36b6e965f395ac81f88d8e82334c31b11079aadceeb83e9108d15f90ed8a3970",
      "outcome": "passed"
    }
  ]
}
```

`runner` is the runner's short name: lower case, equal to the file's stem, and the name that
`expected_failure.runners` uses. `transports` lists the transports the package offers: `pipes`,
`attach`, `http` (protocol section 11), and `raw` when the runner plays the `raw` scenarios (with its
own line writer, not the package). `scenarios` holds two entries for each scenario, sorted by name
and then by transport: one for its own transport (`transport` `pipes` for transport `runtime`,
`attach` for `fake`, `raw` for `raw`) and one for `http`, with a `detail` string for anything that
did not pass. A pair the scenario declares not applicable has the outcome `not_applicable` and the
scenario's reason as `detail`. `digest` is the SHA-256 of
the scenario file the runner read, with every CR LF turned into LF (so a checkout with Windows line
endings gives the same digest), in lowercase hex. A results file must come from an unfiltered run.

## The matrix

`tools/matrix.py` reads every scenario and results file and writes `MATRIX.md` with these
sections: packages and their transports; a table for each category (scenarios by runner); the
capability, host-operation, served-extension and worker-SDK coverage of each package (for each item,
how many of the scenarios that exercise it passed, and the other outcomes); known defects
(`expected_failure`); optional scenarios; and the details of everything that did not pass. The
output depends only on its inputs.

* A cell holds the outcome over the scenario's own transport and the outcome over HTTP, as
  `pipes · http`. A transport the scenario declares not applicable shows as `n/a`, and its reason is
  listed under "Not applicable"; the packages table has a column for each transport of the
  packages and counts the `n/a` pairs apart.
* A scenario without a result for a runner shows as "not run".
* A result whose `digest` is not that of the scenario file as it is now is **stale**: the scenario
  changed after the run. It shows as `**STALE**`, never as its outcome, is counted as stale, and is
  listed under "Stale results".
* A scenario of transport `raw` tests the runtime, not the runner's package: its cells are marked †,
  and the packages table counts these scenarios in a column of their own ("runtime only") rather
  than in the package's passed and failed counts. The coverage tables count only `runtime` and
  `fake` scenarios.

The script exits 2 on a malformed scenario or results file (one that lacks what the matrix reads: a
name equal to the stem, a known category and transport, a title, steps with an `op`, known worker
packages, a digest in each result), and with `--check` it exits 1 when `MATRIX.md` is not what the
inputs give or when a result is stale; it never exits 1 for malformed input. The Rust runner's
`files` tests check that: they validate every scenario and results file against its schema (and that
broken variants are rejected), check that every committed results file has one result for each
scenario over its own transport and one over HTTP, `not_applicable` exactly where the scenario
declares it, and that every committed result is for the scenario file as it is now, and run the
generator on a copy of the inputs under several hash seeds and locales, with the
results files rewritten in another order and layout, and compare the output with the committed
`MATRIX.md`. They also change a scenario file of the copy and require `--check` to fail with its
results stale (and the same file with CR LF line endings to leave them current), and fail a `raw`
scenario for one runner and require the package's counts to stay unchanged.

## The mutation check

A suite that passes is worth something only if it fails a runtime that is wrong. Two checks show
that it does.

* **In every test run** (`cargo test -p reins-runtime --test conformance`), `mutants_are_caught`
  runs chosen scenarios against the real runtime with its output passed through a relay that
  breaks one thing, and requires each scenario to fail; the same scenarios must pass through the
  relay when it changes nothing (`runtime/tests/conformance/mutant.rs`):

  | The runtime | Fails |
  |---|---|
  | drops the `end` notification of a subscription | `results-subscribe-end` |
  | mangles text that is not ASCII | `payloads-unicode` |
  | forgets the `signals` of a decide request | `signals-step-boundary` |
  | reports an unsupported version as `internal` | `version-mismatch` |
  | reports a denial as `tool_failed` | `permissions-grants`, `permissions-host-denies-writes`, `permissions-static-denies-writes`, `permissions-static-grants` |
  | loses the first event of a page of the log | `results-events-cursor` |

* **By hand, against a broken build**: change the source, build `reins-runtime`, and run a runner
  with `REINS_RUNTIME` naming that binary. With these source mutants every runner below failed
  the scenarios listed (and passed all the scenarios of the time, 34, against the unchanged build;
  this check was not repeated when the later scenarios were added):

  | Source change | Rust runner | Go runner |
  |---|---|---|
  | `Engine::events` waits for a final run (`\|\| status.is_final()` removed) | `results-events-cursor` (no reply within 30 s) | passes: the binding bounds the wait itself |
  | the grants are not checked before the policy (`core/src/engine/driver.rs`) | `permissions-grants` | `permissions-grants` |
  | decide requests carry no `signals` (`core/src/controller.rs`) | `signals-step-boundary`, `payloads-unicode` | the same |
  | a static `defer` allows (`core/src/policy.rs`) | `cancel-awaiting-approval`, `recovery-kill-awaiting-approval`, `resolve-allow`, `resolve-deny`, `resolve-deny-reason`, `resolve-duplicate-stale`, `resolve-expired` | the same |
  | a subscription never sends `end` (`runtime/src/host.rs`) | `results-subscribe-end`, `host-controller-tool-roundtrip` | the same |

  The first row is why `results-events-cursor` reads a final run with `"wait_ms": 60000`: every
  runner's calls time out after 30 s, so a runtime that waits fails the Rust runner; a binding
  that bounds the wait by its own call timeout gets an answer and passes.

## Writing a runner

A runner for another binding is a test in that binding's own test suite that:

1. Finds `conformance/` relative to itself and loads every `scenarios/*.json`, sorted by name. It
   checks that `format` is 1 and that `name` equals the file stem, and validates each file against
   `schema/scenario.schema.json` when the language has a JSON Schema validator the binding's tests
   already use (Python's `jsonschema`, for example). A file that does not validate fails the whole
   run.
2. Honours `REINS_CONFORMANCE_ONLY`, `REINS_CONFORMANCE_RESULTS` and `REINS_RUNTIME`.
3. For each scenario and each of its two transports (in parallel if it wants to, since plays are
   independent): reports a transport the scenario declares in `not_applicable` as
   `not_applicable`; otherwise creates the scenario directory, substitutes the
   [placeholders](#the-scenario-directory-and-placeholders), writes `files`, connects according to
   `transport` or, for `http`, as [The HTTP transport](#the-http-transport) says, serves `host`,
   runs the steps with the semantics above, then stops what it started (by process handle, never by
   name) and removes the directory.
4. Uses only the binding's public API for `runtime` and `fake` scenarios. Raw scenarios need only
   a subprocess with pipes.
5. Maps the binding's own types back to wire JSON for outcomes, and the step's wire JSON onto the
   binding's types for inputs. A member the binding cannot represent is a failure with a clear
   message ("the binding cannot express ...").
6. Writes `results/<runner>.json`, with one entry for each scenario and transport and the digest
   of each scenario file it read, and fails the test on any `failed` or `unexpected_pass`.
7. Adds its name to `RUNNER_ORDER` in `tools/matrix.py` if it should not sort after the others.

The four existing runners are reference implementations. They are 1,600 to 4,600 lines each, and most
of that is the host, the fake runtime and the HTTP side (the runtime serving the endpoint, its
principals and the remote workers; the Rust runner also has its own HTTP client). When a runner and a scenario disagree, check the scenario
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
  runner its path (`CARGO_BIN_EXE_reins-runtime`). Unless `REINS_RUNTIME` names another binary (to
  run the suite against a deliberately broken build, for example), the runner tests the binary built
  from the current source, and it needs no build step of its own.
* It runs wherever the runtime's tests run, and it is covered by the crate's `clippy` and `fmt`
  checks without a new workspace member.
* Its host side reuses `reins_protocol::codec` and the embedded schemas through the runtime's
  existing dev-dependencies. Every line the runtime writes is classified and validated as a strict
  host must (protocol section 2.7). This is the "through the runtime binary" option of the brief.
  It exercises the process boundary, which `serve()` in-process would skip.
* Over HTTP the same pipe host is used, unchanged: a bridge (`runtime/tests/conformance/http.rs`)
  speaks the pipe protocol to it and HTTP to the endpoint, with a minimal HTTP/1.1 client of its own
  over `std::net`. A host operation becomes its request and the answer a reply line; a
  subscription becomes an event stream whose events become `event` notifications and whose end
  after the run's final event an `end`; the host's hello becomes the announcement of
  `conformance-host`, whose leased requests become request lines (a refused renewal a `cancel`
  notification) and whose replies and deltas go to their leases. So every reply, event and request
  is still validated as on a pipe, and the bridge itself checks the HTTP layer (statuses, bodies,
  event stream ids) as section 11 requires.
