# Reins for Python

`reins` is the Python binding of Reins. It starts a `reins-runtime` process and speaks the Reins protocol
([`protocol/README.md`](https://github.com/aryehlev/reins/blob/main/protocol/README.md), version 1) with it over standard input and output, or connects
to a runtime's HTTP endpoint (section 11, [below](#over-http)). It also serves controllers, tools and models from
a worker process that the runtime starts, or from a remote worker over HTTP (`reins.worker`). Python 3.10
or later, standard library only at run time; `pytest` for the tests.

```sh
PYTHONPATH=bindings/python/src python3 -c "import reins"      # from a source checkout
python3 -m pip install bindings/python                         # or as a package (setuptools backend)
```

| Module | What it holds |
|---|---|
| `reins.aio` | The primary asyncio API: `connect` (starts the runtime), `attach` (any stream pair), `connect_http` (a runtime's HTTP endpoint), `Client` with every host operation, `Subscription` (an async iterator), `find_runtime`, `runtime_args`, `served_capabilities`. |
| `reins` | Typed messages, events and errors; `reins.Client`, a blocking wrapper of `reins.aio` for scripts; served controllers, tools, models and policies; the script controller (`Script`); the composition layer (`Agent`, `Loop`, `ToolSet`, `Run`). |
| `reins.tools` | Names of the runtime's built-in tools, the sets `read_only()` and `editing()`, `host()`, `worker()` and `combine()` for built-in, host and worker tools, and `grants()`. |
| `reins.coding` | The built-in coding loops: `repair()` (`coding.repair`), `review()` (`coding.review`), their options, `require()` for the verification gate, and `repo_context()` (`coding.repo`). |
| `reins.worker` | The worker SDK: `serve(controllers=..., tools=..., models=..., policies=...)` over standard input and output (section 13), `serve_http(...)` as a remote worker of an HTTP endpoint (section 11.6). |
| `reins.events`, `reins.chat`, `reins.script` | Every event class, the canonical chat shapes of model adapters, and the script controller's helpers. |

## Finding the runtime

`reins.aio.connect(runtime)` and `reins.Client(runtime)` start `runtime`; when it is `None`, the path in
`REINS_RUNTIME`; otherwise `reins-runtime` from `PATH` (`reins.aio.find_runtime`, which raises
`FileNotFoundError` or `IsADirectoryError`). Build it from this repository with `cargo build -p reins-runtime`
(the binary is `target/debug/reins-runtime`).

The runtime's process settings are keyword arguments that become its flags (`reins.aio.runtime_args`), followed by
`args`:

| Argument | Flag |
|---|---|
| `store="sqlite:/path/runs.db"` (`reins.sqlite_store(path)`, `reins.memory_store()`) | `--store` |
| `settings=`, `state_dir=`, `recover=True`, `lease_ms=`, `log=True` | `--settings`, `--state-dir`, `--recover`, `--lease-ms`, `--log` |
| `allow_endpoints=["https://llm.internal/v1"]` | `--allow-endpoint URL`, once each |
| `allow_endpoint_keys={"LLM_KEY": "https://llm.internal/v1"}` | `--allow-endpoint-key NAME=URL`, once each pair |
| `allow_key_env=["SOME_KEY"]` | `--allow-key-env NAME`, once each |
| `allow_env_from=["SOME_VAR"]` | `--allow-env-from NAME`, once each |
| `isolation_claims="refuse"` (or `"accept"`, the runtime's default) | `--isolation-claims` |

Model credentials are never part of a configuration, an event or a result. The runtime's adapters read them from
the runtime's environment, which is this process's environment unless `env=` replaces it. The runtime's settings
decide which variable may be sent where: a binding with a `base_url` (`reins.openai(model, base_url)`) needs an
allowed endpoint, or an allowed endpoint key when it names a credential with `api_key_env`; any other
`api_key_env` needs `allow_key_env`; a worker variable copied with `reins.env_from(NAME)` needs `allow_env_from`.
Otherwise `start` fails with `denied` (see [`runtime/README.md`](https://github.com/aryehlev/reins/blob/main/runtime/README.md)). The binding passes
these flags through and does nothing else about credentials.

The runtime is silent on standard error unless `log=True`; `stderr=` (a callable taking text, or a file) receives
what it writes, and the last 8 KiB are quoted, once, in the error that describes an unexpected exit ("exited with
status 2", "was killed by signal 9").

## Host operations

```python
import asyncio
import reins
from reins import aio

async def main() -> None:
    async with await aio.connect(controllers={"mine": mine}, tools=[lint], policies={"gate": gate}) as client:
        snapshot = await client.start(
            reins.Task(goal="Fix the failing test", workspace=reins.disposable("/src/app", reins.Effect.FS_READ)),
            reins.RunConfig(controller=reins.hosted("mine"), tools=["lint"], policy=reins.host_policy("gate"),
                            grants=[reins.Effect.FS_READ]),
        )
        page = await client.events(snapshot.run, 0, limit=100, wait=1.0)
        async with await client.subscribe(snapshot.run, page.next) as events:
            async for event in events:
                if isinstance(event, reins.events.ApprovalRequested):
                    await client.resolve(snapshot.run, event.id, reins.allow(reason="reviewed"))
                elif isinstance(event, reins.events.InputRequested):
                    await client.resolve(snapshot.run, event.id, reins.value("yes"))
        result = await client.wait(snapshot.run, timeout=60)

asyncio.run(main())
```

The synchronous wrapper takes the same arguments and runs the asyncio client on an event loop in a background
thread; every method blocks, and takes `timeout=` (seconds). It refuses (`RuntimeError`) to be created or called
where an event loop is running, its own included (a coroutine handler it serves): a blocking call there would stop
that loop, or never return; use `reins.aio` there. A call after `close()` raises `RuntimeError` too:

```python
with reins.Client(store=reins.sqlite_store("/var/lib/app/runs.db")) as client:
    snapshot = client.start(task, config)
    for event in client.subscribe(snapshot.run):
        print(event.type, event.seq)
    result = client.wait(snapshot.run, timeout=60)
```

| Operation (section) | Method (`reins.aio.Client`; `reins.Client` is the same, blocking) |
|---|---|
| `hello` (3.1) | `connect` / `attach`; `client.hello`, `client.capabilities`, `client.has_capability(name)` |
| `start` (8.3) | `start(task, config, *, run=None)`; `run` is an ID the host chose (`conflict`, `run_exists` the second time) |
| `events` (8.4) | `events(run, after=0, *, limit=None, wait=None)` returns an `EventsPage` (`events`, `next`, `status`, `done`) |
| `subscribe`, `unsubscribe` (8.5) | `subscribe(run, after=0)` returns a `Subscription`: an async iterator (`id`, `cursor`, `dropped`, `ended`, `error`, `close()`, `async with`); `unsubscribe(sub)` |
| `signal` (8.6) | `signal(run, input)` |
| `resolve` (8.7) | `resolve(run, request, reins.allow() / reins.deny() / reins.value(v))`, with `reason=` and `identity=` |
| `cancel` (8.8) | `cancel(run, *, reason=None)`, idempotent: a final run returns its snapshot |
| `resume` (8.9) | `resume(run)`, idempotent; `conflict` with `data.reason` `run_owned` while another process holds the lease |
| `result` (8.10) | `result(run, *, wait=None)`; `wait(run, timeout=None)` waits until the run is final |
| `artifact` (8.11) | `artifact(run, ref, *, offset=None, limit=None)` returns an `ArtifactChunk` whose `data()` decodes it as its `encoding` says (a text artifact whose bytes are not UTF-8 comes as `base64`); `read_artifact(run, ref)` returns all its bytes and the descriptor after checking each chunk spans `offset` to `next` and the whole has the descriptor's `bytes` and `digest` (otherwise `internal`, `data.reason` `artifact_mismatch`) |

**Cancellation.** Cancelling the asyncio task of a call, or reaching a timeout (`asyncio.wait_for`, `asyncio.timeout`,
the `timeout=` of `reins.Client`), abandons the wait: nothing more is sent and the reply, when it comes, is
discarded. Abandoning a wait never cancels a run; only `cancel` does. A subscribe that is abandoned is unsubscribed
as soon as its reply arrives. `wait(run, timeout)` long-polls `result` with waits that end before its deadline;
within 50 ms of the deadline it asks once without a wait, then sleeps until the deadline and raises
`TimeoutError` instead of polling.

**One reader, one writer.** A connection has one task that reads lines and one that writes them; calls, served
handlers and subscriptions only queue lines. Every call may be made from any task of the connection's loop.

**Subscriptions** deliver events in order from a queue that never blocks the connection, and a slow reader holds
bounded memory. An ephemeral event (`model.delta`, `tool.progress`) that arrives while 1024 or more events are
undelivered is dropped and counted in `dropped`. Durable events are queued up to `aio.MAX_QUEUED_EVENTS` (4096)
undelivered durable events or `aio.MAX_QUEUED_BYTES` (32 MiB of lines; always at least one event); the event that
would exceed either is not queued, the subscription is unsubscribed, and once the reader has taken every queued
event the client subscribes again after the last durable event it delivered, so the runtime sends the rest from
its log: no durable event is lost or repeated, and `id` changes. Ephemeral events of that interval are lost and
not counted. The iteration ends when the run ends (`ended` is true) or `close()` is called; when the connection
ends it raises the error that ended it, and a subscribe that fails raises its error.

**Events** are classes of `reins.events` (`RunCompleted`, `ToolFailed`, ... one for each of the 33 types) with the
type, run, seq, timestamp and `is_ephemeral`; an event type this version does not know is an `UnknownEvent`. Every
event keeps the object it was read from in `raw`, unknown members included, and `to_json()` writes it back
unchanged. Messages are dataclasses; the members a message class does not know are kept in its `extra` and written
back (a chat `Message` keeps its whole object in `raw`).

## Applying the change

A completed run that changed a workspace carries one verified diff per workspace (`RunResult.diffs`, protocol
section 5.6): a header with the base and result revisions, one `reins-file:` line per path with the base and result
digests and modes, then the git sections. `verified_diff` (on `reins.aio.Client`, `reins.Client` and an agent's
`Run`) reads it with `read_artifact`, checks it against the reference's size, digest and revisions, and parses it;
`apply_to` writes it to a checkout:

```python
result = await run.wait()
diff = await run.verified_diff(result.diffs[0])
try:
    diff.apply_to("/src/app")
except reins.Error as error:
    if error.code == reins.Code.STALE_REVISION:
        ...  # error.data["paths"]: the paths that are not at the diff's base
```

`reins.VerifiedDiff.parse(text)` (bytes or str) checks steps 1 to 3 of section 5.6 (header, paths, body) without
touching a file system; `check(directory)` also checks the directory (steps 4 to 8: what is at each path, every base,
every result in memory, and that no path goes through a file or link and no link points out of the directory) and writes
nothing. `apply_to` checks the same, then writes: new content to temporary files flushed with their mode, links as
temporary links, each renamed over its path, deletions last, directories synced; a failure part of the way leaves no
temporary file, and the paths already written are the ones applying again reports as stale. Besides `.git`, every name
NTFS or HFS+ reads as `.git` (`GIT~1`, `.git.`, `.git:x`, `.g\u200cit`) is refused as `bad_path`, as a path segment and
in a link's target, on every platform, as reins-tools refuses it; so is a link target with a NUL byte. Just before each
write the directories above its path are checked again: one that another process replaced by a link or a file meanwhile
stops the application there with `bad_path` rather than being written through. The first failing step decides the
refusal: `stale_revision` (`data.paths` in the diff's order, `data.expected` the base revision) when a base differs,
otherwise `validation_failed` with `data.stage` `input` and `data.reason` `bad_format`, `bad_path` (`data.file`),
`not_regular` (`data.file`), `digest_mismatch` (`data.file`), and for this host `too_large` (a file over
`reins.vdiff.MAX_VERIFIED_FILE`, 1 GiB: `data.limit`, `data.size`, `data.file`) and, on Windows, `windows_name` (a path
Windows cannot hold, checked before the directory is read) and `links_unsupported` (a diff that creates a link). On
Windows a file reads as mode `100644`. An I/O error is raised as the `OSError` it is. An empty diff (no change) applies
to anything. The Go and TypeScript bindings refuse the same diffs with the same reasons; the tests play every case of
`protocol/fixtures/vdiff`.

## Errors

Protocol errors are `reins.Error(code, message, *, retryable=None, data=None)`, an exception, with a constant for
every registered code (section 4.2) on `reins.Code` (`reins.Code.CONFLICT`, ...), the tuple `reins.CODES`, and
`reins.code_of(exc)` (the code of an exception, or `""`):

```python
try:
    await client.resume(run)
except reins.Error as failure:
    wait = reins.retry_after(failure)  # seconds, or None
    if wait is None:
        raise
    await asyncio.sleep(wait)  # another process owns the run for at most this long
```

`reins.is_run_owned(err)` is whether the error is a `conflict` with `data.reason` `run_owned` (another live process
owns the run, section 10.3). `reins.retry_after(err)` reads its `data.retry_after_ms` (revision 1.4): the seconds
until the owner's lease expires as the answering runtime sees it, at most `reins.MAX_RETRY_AFTER` (one hour), or
None for any other error and when the member is absent, negative, fractional or not a number. A runtime may take a
run over sooner, so it is the longest sensible wait.

When the connection ends, every pending and later call raises `reins.ConnectionClosed` (a `reins.Error`) with the
cause: `invalid_message` for a malformed line, or how the process exited and its last diagnostics. A reply from the
runtime without `v` fails its call with `invalid_message` (`data.path` `/v`, a missing member), one framed with
another integer version with `unsupported_version` (`data.received`, `data.supported`). The composition layer
(`reins.Agent`, `reins.coding`) refuses a configuration that does not fit together with a `reins.Error` whose code
is `validation_failed`, as the Go and TypeScript bindings do. `close()` is
bounded by `shutdown_timeout`: it cancels served handlers, waits for them and for the runtime, and returns even
when a plain-function handler ignores `call.cancelled` (its thread is left running). `async with` and `with`
close the client; an error from closing does not hide an exception that is already propagating.

## Over HTTP

```python
token = open("/run/secrets/reins-host.token").read().strip()   # never in code, a configuration or a log
async with await aio.connect_http("http://127.0.0.1:8411", token, worker="harness",
                                  controllers={"mine": mine}, tools=[lint]) as client:
    snapshot = await client.start(reins.Task(), reins.RunConfig(controller=reins.hosted("mine"), tools=["lint"]))
    async with await client.subscribe(snapshot.run) as events:
        async for event in events:
            ...
```

`aio.connect_http(url, token, ...)` (and `reins.Client.connect_http(url, token, ...)`, blocking) is a client of a
runtime started with `--http` (see [`runtime/README.md`](https://github.com/aryehlev/reins/blob/main/runtime/README.md)). Plain `http://` is accepted only
for a loopback address; any other host needs `https://` (`ssl_context=` overrides the default TLS settings). The
token goes in the `Authorization` header of every request and nowhere else: it never appears in an error, a
diagnostic or a `repr`. A URL with a path (`https://host/reins`) prefixes every request path.

Every host operation behaves as on a pipe, with the same types and error codes: `events` with a `wait` is a long
poll, and a `subscribe` is an event stream reconnected with `Last-Event-ID` after a dropped connection or a
restarted runtime, with the same bounded queue as on a pipe (a reader that falls behind ends the stream and opens
another after the last event it holds; durable events arrive once, in order). `unsubscribe` is local (it closes
the stream); unsubscribing a stream that already ended or was unsubscribed succeeds, as on a pipe (section 8.5),
for the last 4096 of them, and one the client never had is `not_found`. Cancelling the task that awaits a
call closes its request; `close()` closes every request in flight and stops the served handlers (the runtime and
its runs go on). An answer the protocol does not define (a status outside section 11.3, a body that is not JSON,
a status that does not match its error code, a connection that closed, a timeout) raises `reins.TransportError`, a
`reins.Error` with code `internal`: its outcome is unknown, as for a lost reply, and the client stays usable. A
request the runtime refused before it ran (`too_many_requests`) is sent again after its `Retry-After`, at most five
times. The blocking client shortens a `wait` so that the answer can arrive within the call's `timeout`.

An HTTP request cannot carry the runtime's requests to the host, so controllers, tools and models are served over
the remote-worker lease protocol (section 11.6) as the remote worker `worker=` (a name the token's principal may
serve): `connect_http` announces them before it returns (`client.hello` holds the answer, `client.capabilities`
the negotiated capabilities), and a loop leases the requests addressed to them, at most `leases=` (16) at a time,
and runs the same handler code as on a pipe: deltas are posted as they come, a lease is renewed at half its time
(at most every 0.1 s, whatever `expires_in_ms` the runtime answers; its time counts from the head of the answer
that granted or renewed it, so reading a large request never delays the first renewal past half the lease), a renewal that fails (the run was cancelled,
the deadline passed) or has no answer by the time the lease expires (at least 1 s) cancels the handler as a
`cancel` notification would, and the reply is posted. The announcement lists the worker capability
`durable_leases` (protocol section 11.6, revision 1.4): a renewal, delta or reply that fails with a transport
failure (the runtime is restarting, the connection dropped) leaves the handler running and is sent again after a
pause that starts at 50 ms and doubles up to 1 s, until it is answered or the lease would have expired by its
last renewal. A runtime that restarts on the same store restores the lease of a call of a tool that is not
idempotent, so the work goes on and its reply decides the reconciliation of the call (`applied`); a duplicate
reply is answered `answered`. Deltas stay in order: a later one waits for the one being sent again, and at most
64 deltas of at most 1 MiB together wait behind it; beyond either bound the oldest waiting deltas are dropped (a
delta is progress; the dropping is logged once per outage), and the reply is never dropped. `start` turns a
controller of kind `host` that the client serves into the remote worker's (`{"kind": "worker", "worker": ...}`)
and adds the worker to the configuration's `workers` as `{"kind": "remote"}` (`reins.remote_worker()`); a tool or
model the client serves is named as on a pipe. When the runtime restarts, the loop announces the worker again.
`policies=` serves policies as the remote worker's (revision 1.4, H1): the announcement lists the worker capability
`policies` without `provides.policies`, and once the runtime's answer lists `policies` a second announcement
provides them; only then are policy queries (`invoke` `policy:<name>`, leased, with the query's `deadline_ms`)
answered, and until then they get `unsupported_capability`. Both announcements go again whenever the runtime asks
for one. `start` does not rewrite a policy of kind `host`, which the runtime refuses over HTTP: a run names the
remote worker's policy with `reins.worker_policy(worker, name)`. Over HTTP every host capability is in effect, so
`has_capability(reins.Capability.WORKER_POLICIES)` is true. Without `worker=` nothing is announced and `hello` is
`None`; serving anything needs it.

This is a small HTTP/1.1 client on asyncio streams, standard library only, one connection per request, rather
than `http.client`: every request must be cancellable while it waits (a cancelled task, `close()`, a long poll
the caller gave up on, an event stream that stays open for a whole run), and a thread blocked in `http.client`
cannot be interrupted, while cancelling an asyncio task closes its socket at once. It does not use proxies.

## Serving controllers, tools, models and policies

```python
def mine(call: reins.DecideCall) -> reins.Decision:
    if call.event.type == "start":
        return reins.Decision(reins.call_tool("lint", {}))
    return reins.Decision(reins.finish(call.event.value))

@reins.tool("lint", description="Lint.", effects=[reins.Effect.FS_READ])
async def lint(call: reins.ToolCall, progress) -> reins.ToolResult:
    progress({"files": 3})
    return reins.ToolResult({"warnings": 0}, [reins.Evidence("lint", True)])

async def model(call: reins.ModelCall, delta) -> reins.ChatOutput:
    delta({"text": "..."})
    return reins.ChatOutput(text="...", stop=reins.chat.STOP_END)

def gate(query: reins.PolicyQuery) -> reins.PolicyDecision:
    if query.tool == "workspace.apply_patch":
        return reins.policy_defer("patches need review")
    return reins.policy_allow()
```

A controller is an object with `decide(call)` or a function `(call) -> Decision`; a tool a `reins.Tool(spec,
handler)` or the `@reins.tool` decorator; a model an object with `call(call, delta)` or a function; a policy an
object with `decide(query)` or a function. Actions are built with `call_model`, `call_tool`, `finish`, `fail`,
`fail_with`, `blocked`, `ask_input`, `checkpoint`, `spawn` and `join`. A model receives the canonical chat request
(`call.chat()`) and returns a `ChatOutput` or its JSON object; `delta(item)` streams `model.delta` events, and a
tool's `progress(item)` streams `tool.progress` events. A tool that names paths in its arguments lists JSON
Pointers to them in `path_args` (protocol 1.3, section 5.2), for example `@reins.tool("touch", effects=[...],
path_args=["/path"])`: the runtime reads the paths of each call from them, so `paths` policy rules match the call,
approvals carry and are bound to the paths, and a path outside the workspace is refused with `validation_failed`
before the tool runs.

Coroutine functions run as tasks on the connection's loop; plain functions run in threads. Every request runs
concurrently with the others. The runtime's `cancel` notification (deadline passed, run cancelled, reply no
longer wanted) cancels the handler's task, after which nothing more is sent for that request; a plain function
sees `call.cancelled` (a `threading.Event`) set. A request's `deadline_ms` is answered with `deadline_exceeded`
when it passes, and the handler is cancelled (`call.deadline` is on the `time.monotonic()` clock,
`call.remaining()` the seconds left); a handler that swallows its cancellation or keeps running is not waited
for, and what it returns later is discarded. That holds for a served controller too: with the capability
`deadline` (protocol revision 1.4, offered by default), every `decide` request carries `deadline_ms`, the time the
runtime waits for the decision (section 6.1), which the controller reads as `DecideCall.deadline_ms` (with
`call.deadline` and `call.remaining()` as above); when it passes, the controller's task is cancelled and the
request is answered `deadline_exceeded`. Without the capability a decide request has no deadline here and the
runtime's own decide deadline applies.
A policy query (`reins.PolicyQuery`) has the same `deadline`, `remaining()` and `cancelled` (revision 1.4), which
are not members of the query and stay out of `to_json()`: a policy served by a worker learns of the runtime's
`cancel` for its query, sent at the query's deadline and when its run is cancelled (section 7.8), through them.

**Revision 1.4 extensions** (`reins.extensions`, all exported from `reins`):

* *Run information* (capability `run_info`, section 6.1): `DecideCall.run_info` is a `reins.RunInfo` (the run's
  `tools` as `ToolSpec`s, `models` as `RoleFeatures`, `grants`, `verify`, `options`) or None when the runtime did not
  send it; `tool(name)`, `has_tool`, `tool_names()`, `features(role)` (None for an unknown role), `supports(role,
  feature)` and `verify_require()` answer the usual questions. It is computed when the run becomes active and never
  stored, so a controller must not let it change the actions it asked for before.
* *Context builders and observers* (section 7.9): `connect(..., context_builders={name: builder}, observers={name:
  observer})`. A builder is an object with `assemble(request)` or a function; it receives a `reins.ContextRequest`
  (`role`, `args`, `chat()`, `max_tokens`, `max_bytes`, `options`, a read-only `workspace`, `deadline`,
  `remaining()`, `cancelled`) and returns a `reins.ContextValue` (or its JSON object): the assembled args, the
  `ContextItem`s considered and the estimated tokens. Arguments that do not validate against `ContextArgs` are
  answered `invalid_message` with the path under `/args`; a value that does not validate against `ContextValue` is
  the builder's failure, `internal` with the path under `/value`. An observer (`observe(batch)` or a function)
  receives a `reins.ObserverBatch` (`events`, never empty, and `dropped`); its answer is `{}`, its error is logged by
  the runtime and never changes the run.
* *provide* (host capability `provide`, section 8.15): `await client.provide(reins.Provision(...),
  reins.Withdrawal(...))` adds, replaces or withdraws what the connection serves and returns the
  `reins.ProvidedNames` the connection provides afterwards; the request is validated before it is sent
  (`invalid_message` with the path), and nothing to change is `invalid_message` (`data.path` `/params`).
  `client.provision()` is what the served handlers need beyond `hello`: controllers that declare `capabilities`
  (an empty list too), models that declare chat `features`, every context builder and observer, sorted.
  `reins.ProvidedController` and `reins.ProvidedModel` carry them; `WorkerProvides` has the same members.
  Over HTTP `provide` has no request (`unsupported_op`): a remote worker announces again.
* *Artifacts created during a call* (capability `artifacts`, section 7.10): `reins.artifact_put(kind, content,
  media_type=None)` builds a `reins.ArtifactPut` (`json` from a JSON text or any value, `text` and `log` from UTF-8,
  `binary` from bytes as base64; `diff` and anything else are `invalid_message`), `reins.WorkerArtifactParams` the
  params of the worker request `artifact`, and `reins.extensions.lease_artifact_read` and `lease_artifact_put` the
  lease steps of a remote worker (section 11.6).
* *Structured output and media* (section 7.7): `ChatRequest.structured` is a `reins.StructuredRequest` (`name`,
  `schema`, `description`), `ChatOutput.structured` the value (absent, `None` for an explicit null, `False` and `0`
  are values). `reins.ImageBlock` and `reins.DocumentBlock` hold a `reins.MediaSource` (`base64_source`,
  `artifact_source`, `text_source`; `source.bytes()`), `image_from_bytes(media_type, data)` builds one,
  `user_blocks(*blocks)` a user message of blocks and `tool_result_parts(id, *parts)` a tool result of text and
  images. `reins.ChatFeature` names the features a model role declares.

**Serving them.** `connect` without `capabilities=` offers `run_info` with the other capabilities, and the host
capabilities `worker_policies`, `provide` and `artifacts`. When the runtime answers `provide` and something served
needs it, the handshake ends with a `provide` of `client.provision()`, so a controller's declared `capabilities`
govern its runs (section 3.3: the base capabilities and those it declared that the runtime's hello lists;
`client.controller_capabilities(name)` says which) and a model's `features`, the context builders and the
observers are known to the runtime. `deferred={"tools": ["note"]}` (any kind) serves an item but leaves it out of
`hello` and the handshake's `provide` until `client.provide(client.provision_for({"tools": ["note"]}))` names it;
`provision_for` is `not_found` (`data.kind`, `data.name`) for a name that is not served. `await client.serve(
controllers=..., tools=..., ...)` adds handlers after the connection is made and provides them;
`client.can_serve` says whether it can (on a pipe with `provide` negotiated, over HTTP as a remote worker). An
`Agent` given a client whose connection does not serve its loop's controller or its tools serves them that way,
and fails with a composition error when the client cannot. A host-served tool's `call.artifacts` puts with the host
operation `put_artifact` and reads with `artifact`; a decide request's `call.artifacts` reads only (a put is
`conflict`, `data.reason` `not_in_flight`). Over HTTP (`connect_http(worker=...)`) the client is the remote
worker: what needs `provide` goes in the second announcement, `provide` announces again, and artifacts use the
lease steps. A runtime that refuses the members only `provide` allows (`invalid_message` with `data.path` under
`/provides/controllers/N/capabilities`, `/provides/models/N/features`, `/provides/context_builders` or
`/provides/observers`) gets an announcement without them, logged; any other refusal is raised.

What a handler raises is mapped as follows: a `reins.Error` whose code is registered or an application code
(`x_...`) is sent as it is; another code becomes the handler's fallback code with the note; `CancelledError`
becomes `cancelled`; any other exception `tool_failed` (tools), `model_failed` (models) or `internal` (controllers,
policies), and is logged with its traceback; an exception whose `__str__` raises is described by its type
instead. A value, evidence or error data that cannot be encoded (NaN, an object that is not JSON) gets exactly
one error reply, and so does a decision or tool result that would not validate against the schema (an action
member of the wrong type, a custom event without a name, evidence whose `passed` is not a boolean), with the
problem's `data.path`; the connection carries on. The runtime then restricts what each extension may report
(section 4.4).

The binding also answers what a correct runtime never sends: requests of another version get
`unsupported_version`, unknown ops `unsupported_op`, requests that do not match the schema `invalid_message` with
`data.path` (an unpaired surrogate escape fails that request only), invokes of a capability nobody serves
`unsupported_capability`. A line that is not a JSON object, or has no usable `id`, is a connection fault. A cancel
or a reply for an ID that is not in flight is ignored and logged.

**Capabilities** are negotiated per connection and, since revision 1.4, per controller (G3). A controller that
declares `capabilities` (a `Script` declares `reins.SCRIPT_CAPABILITIES`, with `children` since revision 1.4: no
`signal`, `verify` or `budget`) has its own set once the runtime knows it: on a pipe that negotiated the host
capability `provide` the handshake's `provide` carries it, a worker lists it in its hello reply, and a remote
worker in its second announcement (**Revision 1.4 extensions** and **Serving them** above).
That controller's runs are then governed by the base capabilities plus those it declared that the runtime listed,
which `client.controller_capabilities(name)` reports and which may be wider than the connection's. So on one
connection a signal to a script's run fails with `unsupported_capability` while the run of a controller that
declares `signal` accepts it (conformance scenarios `host-extensions-controller-capabilities` and
`workers-controller-capabilities`). The connection's own set still governs controllers that declare nothing and
every run on a runtime without `provide`, so `connect` without `capabilities=` still offers in `hello` every
capability of version 1 narrowed by the served controllers (`reins.aio.served_capabilities`): a controller that
declares `capabilities` removes what it does not handle, and a script is safe on an older runtime too.
`capabilities=` sets the connection's offer exactly.

Host capabilities (`reins.HOST_CAPABILITIES`: `Capability.REMOTE_WORKERS` and `Capability.WORKER_POLICIES`,
section 3.3) are negotiated in the host hello only and never govern a run, so they are never in
`client.capabilities`. `connect` without `capabilities=` also offers `worker_policies` (revision 1.4), so that a run
may name a policy a worker serves (`reins.worker_policy(worker, name)`, `{"kind": "worker", ...}`);
`has_capability` reports a host capability that was offered and answered, and over HTTP every host capability.

## Script controllers

The plan's sample, made real:

```python
async def port_package(ctx: reins.ScriptContext, package: str) -> reins.Outcome:
    baseline = await ctx.tool("capture_go", package=package)
    feedback = None
    for attempt in range(3):
        patch = await ctx.model("editor").propose_patch(package=package, baseline=baseline, feedback=feedback)
        async with ctx.workspace.trial(patch) as trial:
            report = await trial.tool("parity", baseline=baseline)
            await ctx.emit("parity.checked", report.summary)
            if report.passed:
                return ctx.success(diff=trial.diff, evidence=report)
            feedback = report.smallest_mismatch
    return ctx.blocked(reason="parity_failed", evidence=feedback)

grants = [reins.Effect.FS_READ, reins.Effect.FS_WRITE, reins.Effect.EXEC]
async with await aio.connect(controllers={"port": reins.Script(port_package)}, tools=[capture_go, parity]) as client:
    snapshot = await client.start(
        reins.Task(goal="Port ini", input={"package": "ini"}, workspace=reins.disposable("/src/port", *grants)),
        reins.RunConfig(
            controller=reins.hosted("port"),
            tools=["capture_go", "parity", tools.FORK, tools.APPLY_PATCH],
            models={"editor": reins.anthropic("model-name")},
            policy=reins.static_policy(reins.ALLOW),
            grants=grants,
        ),
    )
```

`capture_go` and `parity` are host tools (`@reins.tool`), and `tools` is `reins.tools`.

The parameters after `ctx` are filled from the members of the task input (`ctx.task` is the whole input). The
context offers `tool(name, args, **kwargs)`, `tool_in(workspace, ...)`, `model(role, args)` (await it, or call a
method on it for a structured request), `workspace.trial(patch)`, `emit(name, data)`, `input(prompt)`,
`checkpoint(label)`, `success(output, **fields)`, `success_in(workspace, ...)`, `blocked(message, **fields)` and
`fail(error)`. A tool outcome's value members read as attributes (`report.passed`), and its bound evidence is
`evidence`. `input(prompt, schema=None)` asks the host for input (the action `input`); the response must satisfy
`schema` (a JSON Schema: an object or a boolean) when one is given.

A script runs again from the start at each decision; the outcomes of its earlier actions come from a journal in
the controller state, in the layout of protocol section 6.8 (revision 1.4), which `core/src/script.rs`, the Go
and the TypeScript bindings share: `{"journal": [...], "pending": {...}}`, each entry the controller event
without its null members plus `"args": "sha256:<hex>"` of the RFC 8785 form of the action's arguments (an
`input` hashes `{"prompt"}` and its `"schema"` when it has one; `reins.action_digest(action)` computes it), with
the same determinism checks and the same error messages. The state is bounded by its RFC 8785 length
(`reins.journal_size(state)`): 1 MiB by default, `Script(fn, journal_limit=...)` within 1 KiB to 8 MiB
(`reins.MIN_JOURNAL_LIMIT`, `reins.MAX_JOURNAL_LIMIT`; a value outside is clamped). A state written by Rust, Go,
TypeScript or Python is continued by any of them (`tests/test_script_journal.py` runs the Rust, Go and TypeScript
helpers), and `tests/test_script_fixtures.py` replays the conversations of `protocol/fixtures/journal/`.

**Child runs** (capability `children`, protocol sections 6.8.9 and 10.11). `await ctx.spawn([...])` creates
child runs from `reins.ChildSpec` values (or mappings of the same members: `key`, `input`, and optionally
`controller`, `budget`, `grants`) and returns a `list[reins.SpawnedChild]` (key and run ID, `<effect>/<key>`, in the
order given); it does not wait. `await ctx.join(runs)` waits for the runs named, or with no argument for every child
not yet joined, and returns their `list[reins.ChildResult]` (`status`, `output`, `diffs`, `evidence`, `error`) in the
order of their spawns. A child that failed is a result; a refusal (`validation_failed` with `data.reason`
`duplicate_key`, `not_a_child`, `fan_out` and so on) is raised as a `reins.Error`, which the script may catch. Both
are journaled like the other actions: the digest of a spawn is over `{"children": [...]}`, that of a join over
`{"runs": [...]}`, or `{}` without runs. `grants=None` takes the parent's grants and `grants=[]` none. The results
of a join count in full towards the journal bound.

```python
spawned = await ctx.spawn([reins.ChildSpec("lexer", {"part": "lexer"}),
                           reins.ChildSpec("ast", {"part": "ast"}, controller="reviewer", grants=["fs.read"])])
results = await ctx.join()  # every child: results[0].status, results[0].output, results[0].diffs
```

**Tools of MCP servers that ask for input** (section 6.8.8). `await ctx.mcp_call(server, tool, args)` (or keyword
arguments, as for `tool`) calls the tool `mcp.<server>.<tool>` and, while it fails with `tool_failed` and
`data.reason` `input_required`, answers the server's requests in RFC 8785 order of their keys (UTF-16 code units):
an elicitation with `input(prompt, schema)`, a sampling request with `model` on its role, then the companion tool
`mcp.<server>` with the continuation and the responses. It returns the tool's `ToolOutcome`, or raises its error
(also an `input_required` whose requests cannot be read) or the error of an `input` or `model` action. After
`max_rounds=` rounds (`reins.DEFAULT_MCP_ROUNDS`, 8; clamped into 1 to `reins.MAX_MCP_ROUNDS`, 64) a server that
still asks raises `blocked`. Every step is an ordinary journaled action.

A script's own errors fail the decision with code `internal` and a `data.reason` (`reins.ScriptErrorReason`,
`reins.ScriptErrorReason.of(error)` reads it):

| `data.reason` | When |
|---|---|
| `not_deterministic` | An action differs from the journal entry at its place (`data.step` is the entry's index). |
| `unexpected_event` | The event is not the outcome of the pending action (or a start event after the script ran). |
| `bad_journal` | The state is not a journal (a stray member, an entry that is not one, an unreadable error or evidence). |
| `bad_arguments` | The script asked for an action it cannot describe: a bad name, arguments that cannot be encoded, an ending it cannot form, a spawn without children or with a child that is not a child specification, a join whose runs are given but empty, name a run twice or hold a value that is not a run ID, a `max_rounds` that is not an integer. The script cannot catch it. |
| `awaited_outside` | The script awaited something other than its context. |
| `journal_limit` | The new state would exceed the bound (`data.limit`, `data.size`); a finish the gate rejected is measured too. |

A script must be deterministic and must await only its context: no clock, random numbers, files or network.
Python detects a script that awaits anything else (a sleep, a task, a future) and fails the decision with
`internal` and `data.reason` `awaited_outside`. A script is suspended at its first action
without a journal entry by closing its coroutine, so `finally` blocks run, but actions they ask for are not
recorded, and whatever they raise while the script is suspended (a name the suspended action never bound,
a `reins.Error` of the cleanup, a `RuntimeError` for an action they await, any other exception) is discarded, as
Rust drops a suspended future and TypeScript leaves its promise pending; only `KeyboardInterrupt` and
`SystemExit` propagate. A `reins.Error` that escapes the script ends the run with `blocked`; any other exception fails the
decision with `internal`.

Where the plan's sketch has no meaning on the wire, the binding says what it does instead:

* `ctx.model("editor").propose_patch(**fields)` is a canonical chat request with one user message (the RFC 8785
  JSON of the fields) and one offered tool named `propose_patch`; its answer is the arguments of the model's call
  of that tool, and a model that calls no such tool raises `validation_failed`. Since revision 1.4
  `await ctx.structured(role, name, fields, schema)` is the structured model call of the protocol (section 7.7),
  as Rust's `ctx.structured`: one user message with the RFC 8785 JSON of the fields and `structured: {name,
  schema}`, an ordinary journaled model action (`protocol/fixtures/journal/echo-structured.jsonl`). It returns the
  answer's `structured` value (`False` and `0` are values); an answer without one raises `model_failed` with
  `data.reason` `no_structured_output`, and a schema that is not an object or a boolean, or fields that cannot be
  encoded, are `bad_arguments`. The runtime refuses a role without the feature `structured`
  (`validation_failed`, `data.reason` `unsupported_feature`), which the script may catch.
* `ctx.workspace.trial(patch)` forks the run's workspace (`workspace.fork`) and applies the patch to the fork
  (`workspace.apply_patch`). When the block ends without selecting the trial, the fork is discarded with
  `workspace.discard` (P7, CW 7.2) if the run has that tool (`ctx.run_info` lists it); otherwise it is kept, as
  before revision 1.4. A trial is selected by finishing in it (`trial.success(...)`, `ctx.success(diff=trial.diff)`),
  and one the script discarded itself (`await trial.discard()`) is not discarded again. While the journal replays,
  the block's end follows the journal: it discards exactly when the next recorded action is that discard, so a
  later request whose run information differs does not change the actions. A failed discard is ignored, and a
  suspended script discards nothing.
* `ctx.run_info` is the decide request's `reins.RunInfo` or None (capability `run_info`, offered by a script);
  `ctx.tools`, `ctx.verify_require` and `ctx.features(role)` read it. It is not journaled.
* `trial.diff` is `{"workspace": <id>}` as output, and `ctx.success(diff=trial.diff, ...)` finishes in that
  workspace. The diff itself reaches the host as the run result's `diffs`, not inside the output.
* `ctx.emit(name, data)` publishes with the next decision. It can be awaited, as in the sketch, or not.

## Composing an agent

```python
from reins import coding, tools

tool_set = tools.combine(tools.editing(), tools.host(parity))
agent = reins.Agent(
    model=reins.anthropic("model-name"),
    context=coding.repo_context(),
    tools=tool_set,
    loop=coding.repair(coding.max_repairs(2)),       # or coding.repair(max_repairs=2)
    verify=coding.require("parity"),
    policy=reins.static_policy(reins.ALLOW),
    grants=tools.grants(tool_set),
    store=reins.sqlite_store("/var/lib/app/runs.db"),
    max_steps=24,
)
async with agent:
    run = await agent.start(reins.Task(goal="Make add() add.", workspace=reins.disposable("/src/calc",
        reins.Effect.FS_READ, reins.Effect.FS_WRITE, reins.Effect.EXEC)))
    result = await run.wait(timeout=600)
```

`Agent` is asynchronous only (`reins.Client` covers scripts that only drive runs). `agent.run_config()` is the run
configuration the agent sends: the loop's controller and options, the model bound to the loop's role (`coder` for
`repair`, `reviewer` for `review`), the tools, workers, policy, gate, context builder, grants and budget
(`max_steps`). `coding.repair` keeps its checks and the gate in step as the Rust `Repair::configure` does: a gate
name whose check tool is a tool of the run becomes a check of the loop, and every check's evidence joins the gate.
Loops are `coding.repair()`, `coding.review()`, `reins.builtin_loop(name)`, `reins.host_loop(name, controller)`
(for example a `reins.Script`) and `reins.worker_loop(name, worker_name, worker)`.

`agent.start(task)` starts the runtime on first use (`runtime=`, `runtime_options=` for the other arguments of
`connect`) and serves what the configuration needs: host controllers of the loop, host tools, `served_model`
models and `served_policy` policies. `agent.start_with(task, run_id)` starts a run with an ID the host chose, so a
host that lost a `start` reply can send it again (`conflict`, `run_exists`, starts nothing twice). The runtime the
agent starts offers only the capabilities the loop's served controllers handle (a `Script` loop: no `signal`, `verify` or `budget`), and
an agent refuses a connection that negotiated more. A `Run` handle carries every host operation for its run;
`agent.run(run_id)` makes one for an existing run.

Two parts of the plan's sketch are not settings of a run, and the binding does not pretend they are:

* `store` is a setting of the runtime process (`--store`, G1). The agent passes it to the runtime it starts;
  combined with an existing `client=` it is a `validation_failed` error.
* What a host serves belongs to its connection, not to a run. Since revision 1.4 it can change after `hello`
  (G2): `client.provide(reins.Provision(...), reins.Withdrawal(...))` adds, replaces and withdraws items, and
  `await client.serve(controllers=..., tools=..., ...)` adds handlers and provides them (on a pipe that negotiated
  `provide`; over HTTP the remote worker announces again; conformance scenarios `host-extensions-provide` and
  `workers-update`). An agent given an existing `client=` that does not serve the configuration's controllers,
  tools, models or policies serves them that way, and refuses the client only when `client.can_serve` is false: a
  runtime without `provide` (`host-extensions-provide-not-negotiated`).

## Workers

```python
import reins
from reins import worker

@reins.tool("parity", description="Compare with the Go package.", effects=[reins.Effect.FS_READ])
def parity(call, progress):
    progress({"step": "build"})
    return reins.ToolResult({"passed": True}, [reins.Evidence("parity", True)])

async def echo(call, delta):
    return reins.ChatOutput(text="...")

if __name__ == "__main__":
    worker.serve(controllers={"port": reins.Script(port_package)}, tools=[parity], models={"echo": echo},
                 name="parity-worker")
```

A run uses it through `RunConfig.workers` (`{"py": reins.Worker(command=["python3", "worker.py"], env={...})}`):
`reins.from_worker("port", "py")` as the controller, `"parity"` in `tools`, and
`ModelBinding(provider="echo")` for a role. The runtime passes only a baseline environment (`PATH`, `HOME`,
`LANG`, `LC_ALL`, `TZ`, `TMPDIR`) plus the worker's `env`, so a worker that imports `reins` from a source checkout
needs `PYTHONPATH` there.

`serve` answers `hello` with the protocol version, the worker's name and version, its capabilities (by default
every capability narrowed by its controllers, as for a host) and what it provides; a range that excludes version
1 gets `unsupported_version`. It then serves `decide` (with or without `op`) and `invoke` requests concurrently,
exactly as a host serves them: the same handler types, cancellation, deadlines, streamed deltas and error mapping.
`policies=` serves policies under the worker capability `policies` (revision 1.4, H1): the hello reply lists it,
with `provides.policies`, only when the runtime's hello offered it, and a later hello without it withdraws them; a
policy query before then gets `unsupported_capability`. A policy query ends at its `deadline_ms`
(`deadline_exceeded`) and on `cancel`; an error or no answer in time counts as `deny` in the runtime. A run names
such a policy with `reins.worker_policy(worker, name)`, where `worker` is the key of the worker in `workers`.
`context_builders=` and `observers=` (revision 1.4) serve the runtime's `context:<name>` and `observer:<name>` invokes
with the handlers described [above](#serving-controllers-tools-models-and-policies). The hello reply lists the
worker capability `provide`, with `provides.controllers[].capabilities`, `provides.models[].features`,
`provides.context_builders` and `provides.observers`, only when the runtime's hello offered it and a served handler
needs it (section 7.2); without it a controller is governed by the connection's capabilities and the context
builders and observers are not served. An observer receives the redacted events of the runs whose `workers` name the
worker, and its queue is flushed before the runtime stops the worker, so it sees `run.completed`. The reply lists
`artifacts` when the runtime offered it and a tool or a controller is served: a tool's `call.artifacts` then
creates artifacts with the worker request `put_artifact` and reads them with `artifact` (request IDs `w<n>`), and
a controller's reads the artifacts its decide request names; before that both fail with `unsupported_capability`
without sending anything. `serve_http` does the same with the lease steps `artifact_put` and `artifact_read`, and
announces what needs `provide` in its second announcement, falling back as `connect_http` does.
`tests/workers/served_worker.py` serves one of each.
A line that is not a request is described on standard error and the worker goes on. Standard output carries
protocol lines only: `serve` moves the protocol to a duplicate of file descriptor 1 and points 1 at standard error,
so `print` and the output of subprocesses cannot corrupt the protocol (`protect_stdout=False` turns this off).
On Windows a child started with `stdout=None` inherits the Win32 standard output handle rather than descriptor 1.
The C runtime's `dup2` sets that handle for a console program (`python.exe`), and `serve` checks it with the
standard library (`_winapi.GetStdHandle`, `msvcrt.get_osfhandle`); when it does not follow (`pythonw.exe`, an
embedded interpreter) or cannot be checked, `serve` warns on standard error. The binding makes no foreign call,
so it does not call `SetStdHandle` itself: give such children `stdout=subprocess.DEVNULL` or `stdout=sys.stderr`.
The tests run this on Windows, and on Linux with the platform injected.

When standard input ends, the worker cancels what is in flight (coroutine handlers are cancelled, plain functions
see `call.cancelled` set), waits up to `grace` seconds (default 5) for its handlers and returns. A thread that is
still running then cannot be stopped from Python, and a coroutine that swallows its cancellation would keep the
loop alive, so `serve` ends the process with `os._exit(0)` after flushing standard error. `serve_async(...)` is
the same on a running loop with any file descriptors, and returns whether every handler stopped.

`worker.serve_http(url, token_file=..., worker="py", tools=[parity])` serves the same handlers as a remote
worker of a runtime's HTTP endpoint (section 11.6), with the lease loop described [above](#over-http): a run
names it with `workers={"py": reins.remote_worker()}`, and the runtime does not start it. The endpoint, token
and name default to `$REINS_URL`, the file named by `$REINS_TOKEN_FILE` (or `$REINS_TOKEN`) and
`$REINS_WORKER`; the token's principal must be allowed to serve the name (`http.principals.<p>.workers`).
`serve_http` removes `$REINS_TOKEN` from `os.environ` once it has read the settings, whether it used it or
not, so that the processes the handlers start do not inherit the token; `$REINS_TOKEN_FILE` is still the
better choice, since the variable stays in the process's initial environment (`/proc/<pid>/environ`).
`ready=` is called with the runtime's answer once the announcement was taken; an announcement that fails raises.
The announcement lists the worker capability `durable_leases`: the worker keeps a lease's work through a transport
failure and sends its renewal, deltas and reply again until the lease would have expired, so a call it is serving
survives a restart of the runtime (see [above](#over-http)). With `policies=` it announces twice, as `connect_http`
does. It serves until SIGTERM or SIGINT (on Windows Ctrl-C or Ctrl-Break, SIGBREAK, through `signal.signal`, since the event loop has no signal handlers there), then stops leasing and cancels what is in flight as `serve` does at the end of
its input. `serve_http_async(..., stop=event)` is the same on a running loop.

**Isolation.** A tool declares the isolation it requires with `isolation=` (`reins.Isolation.PROCESS`,
`reins.Isolation.SANDBOX`), and since revision 1.4 the runtime contains a process worker as a whole, at the
highest level that the tools it serves declare (protocol section 10.12). **A worker that serves a `sandbox` tool
takes the network away from all of its tools**: they all run without network, with a file system that is
read-only except the run's workspaces (those that exist when the worker starts) and a private temporary
directory, and with an empty home directory. Put tools that need the network (a download, a package index, a web
API) in another worker. The runtime learns the level from the worker's `hello`: it starts the worker at `process`,
and when the answer lists a `sandbox` tool it starts the worker again in the sandbox and requires the same answer,
so the worker's code before `serve` runs once outside the sandbox and must not depend on where it runs. The home
and temporary directories are empty there, so the worker's script, its interpreter and its packages (a virtual
environment, for example) must be elsewhere, or in the root of the run's `local` workspace.
`sandbox` is provided on Linux only; elsewhere such a worker's start fails with `isolation_unavailable`. A remote
worker (`serve_http`) runs in a process the runtime did not start: its tools' levels are its own claims, which a
runtime may refuse (`not_contained`). So are the levels of tools this host serves: a runtime started with
`isolation_claims="refuse"` disables them with `isolation_unavailable` and `data.reason` `not_contained` before its
policy is asked, and never invokes them.

## Tests

`cd bindings/python && python3 -m pytest -q` runs everything, offline, without credentials, a terminal or
interactive input. The tests need a runtime: `REINS_RUNTIME` when it is set (it must exist); otherwise they run
`cargo build --quiet -p reins-runtime --bin reins-runtime` in the repository root once and use
`target/debug/reins-runtime`; without cargo they use that binary if it exists. Tests that need the runtime skip,
saying why, only when there is none of these; a build that fails fails them. The cross-language journal tests also
build a Rust program against `reins-core` (`bindings/go/testdata/scriptjournal/src/main.rs`, with a manifest
generated in `target/reins-py-journal-check`, `cargo build --offline`) and the Go helper in `tests/gojournal`
(`go build` with `GOTOOLCHAIN=local GOPROXY=off GOFLAGS=-mod=readonly`), and skip only without cargo or go; they
run the TypeScript helper (`bindings/typescript/test/journal-helper.ts`) with a Node.js of 22.18 or later, and
leave TypeScript out, saying why, without one.

Every line the binding sends in the tests is validated against the protocol's schemas. The packaged schemas
(`src/reins/schema`) are copies of `protocol/schema`; a test fails when they drift, and
`python3 tests/sync_schemas.py` copies them again.

| File | What it covers |
|---|---|
| `test_json.py`, `test_schema.py` | RFC 8785 canonical JSON, strict parsing, `serde_json` number text, unpaired surrogates found by path, the line splitter and encoder at 16 MiB, the schema validator against the protocol's fixtures, schema drift. |
| `test_client.py` | `hello`, capabilities, `start`, `events`, typed events, idempotent `cancel`, `run_exists`, `not_found`, the synchronous client; the release test "run without a terminal": a host program in a new session, with standard input at end of file and an empty environment, answers an approval through the API and prints the structured result. |
| `test_run.py` | A script served through the runtime with host tools (progress), host models (deltas), a host policy that defers, approvals and inputs, emits and checkpoints; closing and abandoning subscriptions; `signal`, `cancel` and abandoned waits; `unsupported_capability` for a script's signals; 24 concurrent runs; the verification gate; finding the runtime and runtime flags; `isolation_claims="refuse"` disabling a host tool that declares process isolation (`not_contained`), which runs by default; a runtime that refuses its arguments; `resume` of a SQLite run in a second process; the runtime killed in the middle of calls. |
| `test_fake.py` | A fake runtime over a socket pair (`aio.attach`): lines of 16 MiB and one byte more, `unsupported_version`, `unsupported_op`, `invalid_message` with `data.path`, decide without `op`, ignored cancels and replies, connection faults, unknown event types and members, ephemeral floods, no deltas after `cancel`, handlers that raise, return bad codes, values, evidence or data, block, or ignore their deadline, duplicate request IDs, artifact reads that are not the artifact, `wait` near its deadline (one `result` request), every registry code; a served controller cancelled at the `deadline_ms` of its decide request. |
| `test_vdiff_fixtures.py`, `test_vdiff.py` | Every case of `protocol/fixtures/vdiff` (each file's digest checked against `MANIFEST.json`): `check` agrees with `apply_to`, the tree after it or the refusal with its `data` and the directory unchanged, applying twice is `stale_revision` with every path; malformed literals, lengths, base85 lines and groups, header numbers of thousands of digits, unpaired surrogate escapes (refused at step 1, also in a path step 2 would refuse), `1.0` or `true` for the version, repeated members, a mode that is a list, bytes that are not UTF-8; White_Space and format characters at the end of paths; a symlinked root, link loops; a sparse file over 1 GiB (`too_large`); a named pipe (`not_regular`); a write that fails at each step (no temporary file left, the written paths reported as stale); every NTFS and HFS+ alias of `.git` refused as a path and as a link's target (names that only look alike apply), a link target with a NUL byte refused as `bad_path`; a directory replaced by a link outside the root just before a mkdir, a temporary, a rename or a deletion refused there as `bad_path`, with nothing written or deleted outside; the Windows names and links refused with the Windows rules on; `verified_diff` against a fake runtime (`digest_mismatch` and `bad_format` with `data.ref`) and, with the sync client, on a run that modifies, creates and deletes files in a disposable workspace, applied to a copy of its source. |
| `test_script.py` | The plan's `port_package` decision by decision, structured model requests, trials, emits, task parameters, foreign awaits, scripts that raise, return nothing or catch their suspension, the verification gate, the journal bound. |
| `test_script_fixtures.py` | The conversations of `protocol/fixtures/journal/` replayed through `reins.Script` running the reference script `journal-echo` (section 6.8.8), reply by reply, and the digests of `args-digests.json`; the journal bound (clamped to 1 KiB..8 MiB, measured as RFC 8785 text), every `data.reason`, `bad_arguments` that a script cannot catch, unreadable journal entries, stray state members named in code point order, a journal of 70,000 entries replayed in bounded time. |
| `test_extensions.py` | Revision 1.4, phase 4: every valid fixture of `RunInfo`, `ProvidedController`, `ProvidedModel`, `ArtifactPut`, `ContextValue`, `MediaSource`, `ImageBlock`, `DocumentBlock`, `StructuredRequest`, `ChatRequest` (media, structured, a tool result with an image) and `ChatOutput` read and written unchanged; `structured` absent, null and `false` kept apart; the chat helpers; the `RunInfo` accessors; `provide_params` against the `ProvideRequest` fixtures (an empty capability list kept, empty kinds dropped, nothing to change refused); `client.provision()`; `client.provide` against a fake runtime (request, answer, an item refused before sending, a refusal); a served context builder (bounds, options, the read-only workspace; args refused with their path, a value that does not validate is `internal` with `/value/...`) and observer (`dropped`, an empty batch refused, a failing observer); `artifact_put` for each kind and every refusal; the lease steps against `protocol/fixtures/http/artifact_read` and `artifact_put`; `retry_after` and `is_run_owned` (clamp, absent, negative, fractional, other errors). |
| `test_script_helpers.py` | `ctx.run_info` (not journaled), `ctx.structured` against `echo-structured.jsonl` and the digest of case 19 of `args-digests.json`, the ask and trial helpers replaying `echo-trial-ask.jsonl` with cases 20 to 24 (an explicit discard, and the discard at the block's exit with run information that lists `workspace.discard`), an ask without fields (case 21), `no_structured_output`, `false` and `0` as values, `bad_arguments`; trials that discard their fork when the run has `workspace.discard`, keep it without run information or the tool, are not discarded when selected or discarded by the script, ignore a failed discard, follow the journal while replaying, and discard nothing when suspended. |
| `test_worker_platform.py` | WIN-BINDINGS with the platform injected: on `win32` the stop handlers are `signal.signal` handlers for SIGINT and SIGBREAK that set the stop event through the loop and are restored afterwards; on POSIX the loop's handlers (and a real SIGINT); the Windows stdout check warns when the standard output handle does not follow descriptor 1 or cannot be read. |
| `test_stop_signals.py` | Ctrl-Break (Windows) or SIGINT (elsewhere) ends the runtime, and the remote workers written in Go, Python and TypeScript, with status 0. |
| `test_script_children.py` | `spawn`, `join` and `mcp_call` decision by decision against recorded replies: the actions and their digests, every `bad_arguments` case of a spawn and a join, child entries read as recorded (`null` members of a result dropped), entries that cannot be read (`bad_journal`), refusals the script catches; an MCP tool whose server asks for input, answered in UTF-16 order of the requests' keys, the bound on rounds (0, negative, 1, 3, 65 and the default), requests that cannot be read returned as the tool's error, the error of an input. |
| `test_children_runtime.py` | Child runs against the runtime, over a pipe and over HTTP: a script spawns two script children that each ask the host for an input and joins them; with `max_concurrency` 1 the second child waits for a slot (its log only `run.started` with its parent, the parent running with no request), the parent's log in its exact order, the spawn's and the join's run IDs and outputs; the runtime killed while the parent waits in its join, a new process on the same SQLite store (new script controllers over the pipe, `--recover` over HTTP) resuming the tree once the lease lapses, the parent's journal replayed. `mcp_call` against the runtime's MCP wiring with the fixture server of `adapters/mcp` (skipped without `python3`): a form elicitation answered as an input, a sampling request served by a host model on the role of the settings, both through the companion tool `mcp.fx`. |
| `test_script_journal.py` | Rust, Go, TypeScript and Python script controllers on the same journals, each continuing the others' state (repair, probe, spawns and joins, MCP tools that ask for input, an action created but awaited later or never, rejection cases, Unicode and numbers at the edges, custom events, hand-written journals, the journal bound to the byte, non-deterministic scripts, member order, strings that differ only in normalization, reordered effects), and the recorded exchanges of `protocol/fixtures`. |
| `test_agent.py` | The composed configuration of the plan's sketch, composition errors, a store with a given client, `start_with` with a host-chosen ID, an agent that repairs a file in a disposable workspace with `coding.repair`, a served model and a host `parity` check, reviewer options, a script loop that refuses signals, capability narrowing; `tools.DISCARD` (`workspace.discard`, revision 1.4) granting `fs.write`; an agent on a shared client that negotiated `provide` serving and providing the controller its connection lacks, and one on a client without `provide` refused, naming it. |
| `test_worker.py` | A Python worker (`tests/workers/sample_worker.py`) started by the runtime: its script controller, tool and model complete a run. The same worker driven line by line: `hello`, malformed lines on standard error, `invalid_message`, `unsupported_op`, `unsupported_version`, concurrency, `cancel`, `deadline_exceeded`, streamed deltas, `unsupported_capability`, `not_found`, a `print` kept off the protocol; exit at end of input once a thread handler honours `call.cancelled`, and after the grace with a thread that does not stop. |
| `test_mixed.py` | Workers of two languages in one run: a Python controller worker (`tests/workers/mixed_controller_worker.py`) whose run uses a TypeScript tool worker (`bindings/typescript/test/workers/text-tool-worker.ts`) and the built-in workspace tools, both started by the runtime from `config.workers`; skipped, saying why, without a Node that strips TypeScript types (22.18 or later). `tests/workers/text_tool_worker.py` is the Python tool worker that the TypeScript and Go mixed-language tests use. |
| `test_exit.py` | The exit test of weeks 6-8 on one runtime and one connection: `coding.repair` fixes a failing unit test with the built-in replay provider and the built-in `check`; `coding.review` reviews that diff; a migration harness written as a script ports a shell script to Python with a served editor and the parity worker `tests/workers/parity_worker.py`; then `coding.repair` again with a provider served by the test (part E), and with a host `unit` tool instead of the built-in `check`, the loop's configuration otherwise unchanged and the same outcome asserted. |
| `test_adversarial.py` | Cancellation (task cancel, `wait_for`) of every call without leaked tasks; exceptions without a string form and decisions or results that would not validate, answered once; `close` with calls, handlers and subscriptions in flight; the runtime killed under a subscription, a streamed model and the synchronous client; 2000 concurrent calls and 500 concurrent invokes matched by ID; a slow reader with bounded memory that loses no durable event (by count and by bytes, against a fake and against the runtime); subscriptions closed by either side; unknown members and codes kept; every registry code (checked against the schema) raised by a handler; handlers that swallow cancellation or return what cannot be sent; the synchronous client in a running loop; a worker (`tests/workers/adversarial_worker.py`) given malformed lines, invalid UTF-8, lone surrogates, Unicode, 16 MiB replies, cancels and a handler that never returns. |
| `test_extensions_runtime.py` | Revision 1.4 against the runtime, over a pipe and over HTTP (the client as the remote worker `py-host`): each controller governed by its own declared capabilities (`controller_capabilities`, a signal to a controller that does not declare `signal` is `unsupported_capability`) and the run information of one that declares `run_info`; `deferred` tools unknown until `provide` names them, `serve` adding a controller later, a withdrawn tool refused by `start`, an `Agent` on a shared client serving its loop; a context builder and an observer the host serves (the assembled request, `context.assembled`, redacted events up to `run.completed`); a host tool that puts and reads a PNG artifact, sent to a model that declares `image` as base64, `ctx.structured` and the tool-convention ask; a trial whose fork is discarded at its end when the run has `workspace.discard` and kept without it; `tests/workers/served_worker.py` (a controller that declares `run_info` and reads an artifact in its decide request, a tool that puts one, a model with `image`, a context builder and an observer) as a process worker and as a remote worker. |
| `test_worker_policies.py` | Policies of `reins.worker` over `os.pipe` file descriptors: listed and provided only when the runtime's hello offers `policies` and withdrawn by a hello without it, a query before then `unsupported_capability`; a policy query ended by its `deadline_ms` (`deadline_exceeded`) and by `cancel`; against a fake lease endpoint, `serve_http_async` announcing twice (without, then with `provides.policies`) when the answer lists `policies`, a policy lease answered, both announcements again after a `409 conflict` `hello_required`, and one announcement with `unsupported_capability` when the answer does not list it; a leased policy query cancelled at its `deadline_ms` (`deadline_exceeded`) and when a renewal answers `cancelled` (nothing posted); `connect_http(policies=...)` as the remote worker; `worker_policy` in a run configuration checked against the configuration schema and read back; `connect` offering `worker_policies` by default, `has_capability` for host capabilities, never in `capabilities`; a refused announcement of the members only `provide` allows sent again without them, and a refusal that points elsewhere raised. |
| `test_worker_policies_runtime.py` | Policies served by workers under the runtime (revision 1.4, H1), with `tests/workers/policy_worker.py` as a process worker over pipes and as a remote worker over HTTP (`serve_http`, announced twice), and through the host's own remote worker (`connect_http(policies=...)`): allow, deny (the tool never runs) and defer (a person allows), each `policy.decided` with its reason; a query that never answers denies at the run's `deadlines.decide_ms` (`query.remaining()` within it, `query.cancelled` set); a run cancelled while its query waits cancels the query before its deadline and runs no tool; a pipe host that does not offer `worker_policies` gets `unsupported_capability`, a policy the worker does not serve `validation_failed` at `/config/policy/name`. |
| `test_http.py` | The HTTP client against the runtime (`tests/http_runtime.py` starts it with `--http 127.0.0.1:0` and principals whose tokens the test generates): served controller, tool and model with a run ID of `..`, event streams that end, `unsubscribe` of ended streams, long polls, error codes (`token_invalid`, `not_permitted`, `not_found`, a host controller or policy refused), no token in any error or diagnostic, endpoint and token checks, cancellation reaching a leased handler through its renewal, abandoned waits, a subscription that resumes across a runtime killed and restarted on the same SQLite file (the worker announced again), a slow reader that loses no durable event, a remote worker served with `serve_http_async` and one in a process (`text_tool_worker.py` with `$REINS_URL`), `$REINS_TOKEN` taken out of the environment; against fake servers: answers outside the protocol as `TransportError`, a 400 `unsupported_version` as a protocol error with its data, protocol errors in chunked bodies, `Retry-After`, path encoding and prefixes, `close` and cancellation closing requests in flight; `policies=` needing `worker=`, and served as the remote worker's against the runtime. |
| `test_http_faults.py` | The HTTP client and the remote worker against raw-socket servers that misbehave: bodies cut off in the middle, chunked bodies and event streams that never end, wrong content types, oversized lines and events; redirects never followed and never sent the token; 401, 410 and 5xx answers, `Retry-After` and `retry:` values that are huge or malformed (a `Retry-After` longer than the request timeout is not waited for), a token the server echoes redacted in errors, and the token absent from `repr` and `vars`; every call cancelled with no task or connection left; event streams resumed with `Last-Event-ID` that lose and repeat no durable event and refuse a skipped sequence number or another run's event; leases renewed under slow handlers, renewals at most every 100 ms whatever `expires_in_ms` says and bounded by the lease when they get no answer, late replies after expiry, a handler that never returns, Unicode results, and a result too large for a body answered with an error reply instead of left to expire; a lease kept through transport failures of its renewal, delta and reply, each sent again after a growing pause, with `durable_leases` in the announcement; while the runtime does not take deltas, at most 64 of at most 1 MiB together wait, the newest arrive in order, the dropping is logged once and the reply arrives; the body of a 2 s lease that arrives 1.5 s after its head still gets its renewal in time (the lease's time counts from its answer), and the handler keeps its lease and replies. |
| `test_conformance.py` | The language-neutral conformance suite (`conformance/scenarios`) through the public API only (`conformance_runner.py`, `conformance_patterns.py`), each scenario over its own transport and over HTTP (or recorded as not applicable there, with the scenario's reason); the host's policies are served over HTTP by its remote worker (announced twice, revision 1.4), the principal `tenant` sees only its own runs, and a policy rule with `block` waits for the runtime's cancel or the query's deadline; with `REINS_CONFORMANCE_RESULTS` set it writes `python.json` for `conformance/MATRIX.md`. |
| `test_package.py` | The sdist and the wheel, built with `python -m build --no-isolation` from a copy with compiled caches planted in it, hold the package and its metadata and nothing else (no tests, no caches); skipped without `build` or setuptools 77 or later. |

## Gaps

What the protocol and the runtime lack for this binding is recorded in
[`docs/missing-primitives.md`](https://github.com/aryehlev/reins/blob/main/docs/missing-primitives.md), section "Step 6": G1 (the store is a process
setting) applies to Python as it does to Go. G2 (what a host serves is fixed by its `hello`), G3 (capabilities per
connection), P1 (workers cannot read or create artifacts), P8 (no served context builders, verifiers or observers)
and entries 1 and 2 of step 4 (a decide request carries neither the run's tool specifications nor its
`verify.require`) applied until phase 4 of step 8 (below; served verifiers are still not part of the protocol);
S1 (no structured model call), S2 (an output cannot hold the diff) and S3 (a worker's
environment is cleared) are the conventions above. G7 does not apply: Python detects a script that awaits something other than its context. G5 (the
specification's example `args_hash`) was resolved in step 6: `test_json.py` checks the digest of every hashed
fixture. G4 (a decide request carries no deadline), G8 (the journal format is specified only by
`core/src/script.rs`) and H2 (a lease does not survive a restart of the runtime) were resolved by protocol
revision 1.4: the capability `deadline` ([above](#serving-controllers-tools-models-and-policies)), section 6.8
([Script controllers](#script-controllers)) and the worker capability `durable_leases` ([Over HTTP](#over-http)).
Step 8 also closed P3 (`reins.vdiff`: the binding applies a verified diff itself) and the worker side of H1 (policies
served by workers and remote workers, `worker_policy`; [Workers](#workers)), and phase 3 gave scripts child runs
(`spawn`, `join`) and MCP tools that ask for input (`mcp_call`; [Script controllers](#script-controllers)). Phase 4
(revision 1.4) closes P1 (artifacts created and read during a call, by host tools, workers and remote workers), P8
(served context builders and observers), S1 (`ctx.structured`, structured output and media blocks), G2 (`provide`,
`deferred`, `serve`), G3 (`controller_capabilities`) and entries 1 and 2 of step 4 (`run_info`) for this binding,
with the trial discard of P7 and `retry_after` (P6); `test_extensions_runtime.py` runs each against the runtime.
