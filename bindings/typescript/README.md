# Reins for TypeScript

`reins` is the TypeScript binding of Reins. It starts a `reins-runtime` process and speaks the Reins protocol
([`protocol/README.md`](https://github.com/aryehlev/reins/blob/main/protocol/README.md), version 1) with it over standard input and output, or connects
to a runtime's HTTP endpoint (section 11, [Over HTTP](#over-http)). It has no
runtime dependencies: Node.js 22.18 or later (which runs TypeScript sources directly), ESM only. The package ships
JavaScript and declarations built with `tsc` (`npm run build` writes `dist/`).

| Import | What it holds |
|---|---|
| `reins` | The connection (`Client.connect`, `Client.attach`, `Client.connectHTTP`), every host operation, typed messages and events, errors, served controllers, tools, models and policies, the script controller (`script`), and the composition layer (`Agent`, `ToolSet`, loops, stores). |
| `reins/tools` | Names of the runtime's built-in tools, the sets `readOnly()` and `editing()`, and `combine` for built-in, host and worker tools; `grants(set)`. |
| `reins/coding` | The built-in coding controllers: `repair` (`coding.repair`), `review` (`coding.review`), their options, `requireEvidence` for the verification gate, and `repoContext` (`coding.repo`). |
| `reins/worker` | `serve`: a worker process the runtime starts, serving controllers, tools and models; `serveHTTP`: the same handlers as a remote worker of a runtime's HTTP endpoint. |

## Finding the runtime

`Client.connect` starts `options.runtime`; when it is absent, the path in `REINS_RUNTIME`; otherwise
`reins-runtime` from `PATH` (`findRuntime`), on Windows also with `.exe` added. Build it from this repository with `cargo build -p reins-runtime` (the
binary is `target/debug/reins-runtime`). The runtime's flags are options: `store` (`--store memory` or
`sqlite:PATH`), `stateDir`, `settings`, `recover`, `leaseMs`, `runtimeLog` (`--log`), and the allowlists
`allowEndpoint`, `allowEndpointKey` (`{NAME: URL}`), `allowKeyEnv` and `allowEnvFrom`, and `isolationClaims`
(`--isolation-claims accept|refuse`); `args` adds anything else
(see [`runtime/README.md`](https://github.com/aryehlev/reins/blob/main/runtime/README.md)). `options.stderr` receives what the runtime writes on standard
error, and the last 8 KiB are quoted in the error when it exits unexpectedly. `client.pid` is its process ID.

Model credentials are never part of a configuration, an event or a result. The runtime's adapters read them from
the runtime's environment, which is this process's environment unless `options.env` sets another one. The
runtime's settings decide which variable may be sent where: a binding with a `base_url` (`openAI(model, url)`)
needs `allowEndpoint: [url]`, or `allowEndpointKey: {NAME: url}` when it names a credential with `api_key_env`; any
other `api_key_env` for a provider's own endpoint needs `allowKeyEnv: [NAME]`; and a worker variable copied with
`envFrom(NAME)` needs `allowEnvFrom: [NAME]`. Otherwise `start` fails with `denied`.

## Host operations

Every operation returns a promise and takes `{signal}`, an `AbortSignal`. Aborting stops waiting for the reply
(the promise rejects with the signal's reason, and a reply that arrives later is discarded); it never cancels a
run. Only `cancel` does.

```ts
import { Client, allow, disposable, hosted, hostPolicy, isEvent, value } from "reins";

await using client = await Client.connect({ controllers: { mine }, tools: [lint], policies: { gate } });
const snapshot = await client.start({
  task: { goal: "Fix the failing test", workspace: disposable("/src/app", "fs.read", "fs.write") },
  config: { controller: hosted("mine"), tools: ["lint"], policy: hostPolicy("gate") },
});
const page = await client.events(snapshot.run, 0, { limit: 100, waitMs: 1000 });
const subscription = await client.subscribe(snapshot.run, page.next);
for await (const event of subscription) {
  if (isEvent(event, "approval.requested")) await client.resolve(snapshot.run, event.id, allow({ reason: "reviewed" }));
  if (isEvent(event, "input.requested")) await client.resolve(snapshot.run, event.id, value("yes"));
}
const result = await client.result(snapshot.run, { waitMs: 60_000, signal: AbortSignal.timeout(65_000) });
```

(`await using` needs a runtime with explicit resource management; on Node 22 call `client.close()` in a
`finally` instead. `Client`, `Agent` and `Subscription` implement `Symbol.asyncDispose`.)

| Operation (section) | Method |
|---|---|
| `hello` (3.1) | `Client.connect` / `Client.attach`; `client.hello`, `client.capabilities`, `client.hasCapability(name)` |
| `start` (8.3) | `start({task, config, run?})`; `run` is a host-chosen ID (a repeat is `conflict`, `data.reason` `run_exists`) |
| `events` (8.4) | `events(run, after, {limit, waitMs})` → `{events, next, status, done}` |
| `subscribe`, `unsubscribe` (8.5) | `subscribe(run, after)` → a `Subscription`: an async iterator of events; `close()`; leaving a `for await` loop closes it |
| `signal` (8.6) | `signal(run, input)` |
| `resolve` (8.7) | `resolve(run, request, allow() / deny() / value(v))` |
| `cancel` (8.8) | `cancel(run, {reason})` |
| `resume` (8.9) | `resume(run)` |
| `result` (8.10) | `result(run, {waitMs})`; `wait(run, {timeoutMs})` follows a run until it is final or waits for the host |
| `artifact` (8.11) | `artifact(run, ref, {offset, limit})`; `readArtifact(run, ref)` reads it whole |

`wait` asks for the result with a wait of up to a minute at a time. With `timeoutMs`, within 50 ms of the deadline
it asks once more without a wait and then sleeps until the deadline instead of asking again; it then rejects with a
`TimeoutError`. `readArtifact` checks what it read against the artifact's descriptor: each chunk must hold the
bytes from its offset to its next offset, and the whole must have the descriptor's size and digest; otherwise it
fails with `internal`, `data.reason` `artifact_mismatch`. Text that is not valid UTF-8 arrives as base64 and is
decoded to its bytes (`chunkBytes`).

`close()` aborts the handlers of served requests, ends the runtime's input and waits for it to exit
(`shutdownTimeoutMs`, default 10 s, then it is killed); calls in flight fail at once with a `ClosedError`, and
`close` rejects when the runtime did not exit cleanly. `kill()` ends it at once, as a crash would (runs stay in
the store for another runtime to `resume`). `client.done` resolves with the `ClosedError` when the connection
ends, and `client.error` holds it.

### Messages and events

Messages keep the protocol's member names (`args_hash`, `deadline_ms`, ...); `RunConfig` and the other wire
objects are typed with them. Every event type of version 1 has an interface (`ApprovalRequested`, `ToolProgress`,
...) and `isEvent(event, "tool.completed")` narrows to it. An event of a type this binding does not know is kept
as it arrived, with every member, and so are unknown members of known events (`isKnownEvent` tells them apart).
`isEphemeral` marks `model.delta` and `tool.progress`, which only subscriptions deliver.

**A slow subscriber holds bounded memory.** A subscription that holds `MAX_QUEUED_EPHEMERAL` (1024) undelivered
events, or `maxQueuedBytes` of undelivered ephemeral events, drops the ephemeral events that arrive
(`subscription.dropped` counts them). Durable events are never lost: a subscription holds at most
`options.maxQueuedEvents` (default `MAX_QUEUED_EVENTS`, 4096) undelivered durable events and `options.maxQueuedBytes`
(default `MAX_QUEUED_BYTES`, 32 MiB of lines, always at least one event). The event that would exceed either is not
queued: the subscription unsubscribes, and once the consumer has read every queued event it subscribes again after
the last durable event it holds, so the runtime sends the rest from its log, each once and in order
(`subscription.id` then changes). Ephemeral events of that interval are lost. A wait aborted while it subscribes
again leaves the next `next()` to ask again; when the connection ends, the reader gets its error.

Numbers: an integer within ±(2^53 − 1) is a `number`; a larger integer (the protocol forbids them, but the
JSON layer keeps them) is a `bigint`; other numbers are doubles. Values passed to the binding may hold a
`JsonNumber`, which is written exactly as given. Strings are never normalized. The parser is strict: one object
per line, no duplicate member names, at most 16 MiB; an unpaired surrogate escape fails only its message
(`invalid_message` with `data.path`), or the connection when it is in the `id`.

## Applying the change

A completed run that changed a workspace carries one verified diff per workspace (`RunResult.diffs`, protocol
section 5.6): a header with the base and result revisions, one `reins-file:` line per path with the base and result
digests and modes, then the git sections. `verifiedDiff` (on `Client` and an agent's `Run`) reads it with
`readArtifact`, checks it against the reference's size, digest and revisions, and parses it; `applyTo` writes it to a
checkout:

```ts
const result = await run.wait();
const diff = await run.verifiedDiff(result.diffs[0]!);
try {
  await diff.applyTo("/src/app");
} catch (error) {
  if (error instanceof ReinsError && error.code === Code.StaleRevision) {
    // error.data.paths: the paths that are not at the diff's base
  }
}
```

`VerifiedDiff.parse(text)` (a `Uint8Array` or a string) checks steps 1 to 3 of section 5.6 (header, paths, body) without
touching a file system; `check(directory)` also checks the directory (steps 4 to 8: what is at each path, every base,
every result in memory, and that no path goes through a file or link and no link points out of the directory) and writes
nothing. `applyTo` checks the same, then writes: new content to temporary files flushed with their mode, links as
temporary links, each renamed over its path, deletions last, directories synced; a failure part of the way leaves no
temporary file, and the paths already written are the ones applying again reports as stale. Besides `.git`, every name
NTFS or HFS+ reads as `.git` (`GIT~1`, `.git.`, `.git:x`, `.g\u200cit`) is refused as `bad_path`, as a path segment and
in a link's target, on every platform, as reins-tools refuses it; so is a link target with a NUL byte. Just before each
write the directories above its path are checked again: one that another process replaced by a link or a file meanwhile
stops the application there with `bad_path` rather than being written through. The first failing step decides the
refusal: `stale_revision` (`data.paths` in the diff's order, `data.expected` the base revision) when a base differs,
otherwise `validation_failed` with `data.stage` `input` and `data.reason` (`VerifiedDiffReason`) `bad_format`,
`bad_path` (`data.file`), `not_regular` (`data.file`), `digest_mismatch` (`data.file`), and for this host `too_large` (a
file over `MAX_VERIFIED_FILE`, 1 GiB: `data.limit`, `data.size`, `data.file`) and, on Windows, `windows_name` (a path
Windows cannot hold, checked before the directory is read) and `links_unsupported` (a diff that creates a link). On
Windows a file reads as mode `100644`. An I/O error rejects as the Node error it is. An empty diff (no change) applies
to anything. The Go and Python bindings refuse the same diffs with the same reasons; the tests play every case of
`protocol/fixtures/vdiff`.

## Errors

A failed operation rejects with a `ReinsError` (`code`, `message`, `retryable`, `data`, as the runtime sent them).
`Code` holds the 28 registry codes (`Code.NotFound` is `"not_found"`), `CODES` lists them, `isCode(error, code)`
tests one, and `isApplicationCode` accepts `x_...` codes. A connection that ended rejects with a `ClosedError`; an
aborted wait with the signal's reason (an `AbortError` or `TimeoutError`). Arguments the binding refuses before
sending are a `TypeError`. The composition layer (`Agent`, `reins/coding`) refuses a configuration that does not fit
together with a `ReinsError` whose code is `validation_failed`, as the Go and Python bindings do. A reply from the
runtime without `v` fails its call with `invalid_message` (`data.path` `/v`, a missing member), one framed with
another integer version with `unsupported_version` (`data.received`, `data.supported`).

```ts
try {
  await client.resume(run);
} catch (error) {
  const wait = retryAfterMs(error); // milliseconds, or undefined
  if (wait === undefined) throw error;
  await new Promise((resolve) => setTimeout(resolve, wait)); // another process owns the run for at most this long
}
```

`isRunOwned(error)` is whether the error is a `conflict` with `data.reason` `run_owned` (another live process owns
the run, section 10.3). `retryAfterMs(error)` reads its `data.retry_after_ms` (revision 1.4): the milliseconds until
the owner's lease expires as the answering runtime sees it, at most `MAX_RETRY_AFTER_MS` (one hour), or `undefined`
for any other error and when the member is absent, negative, fractional or not a number. A runtime may take a run
over sooner, so it is the longest sensible wait.

## Over HTTP

```ts
import { readFileSync } from "node:fs";
import { Client, hosted } from "reins";

const token = readFileSync("/run/secrets/reins-host.token", "utf8").trim(); // never in code, a configuration or a log
const client = await Client.connectHTTP("http://127.0.0.1:8411", token, { worker: "harness", controllers: { mine }, tools: [lint] });
const snapshot = await client.start({ task: {}, config: { controller: hosted("mine"), tools: ["lint"] } });
for await (const event of await client.subscribe(snapshot.run, 0)) console.log(event.type);
await client.close();
```

`Client.connectHTTP(url, token, options)` is a client of a runtime started with `--http` (see
[`runtime/README.md`](https://github.com/aryehlev/reins/blob/main/runtime/README.md)). Plain `http://` is accepted only for a loopback address; any
other host needs `https://` (`options.tls` sets trusted certificates and the like). The token goes in the
`Authorization` header of every request and nowhere else: it never appears in an error, a diagnostic or an
event. A URL with a path (`https://host/reins`) prefixes every request path.

Every host operation behaves as on a pipe, with the same types and error codes: `events` with a `waitMs` is a
long poll, and `subscribe` is an event stream reconnected with `Last-Event-ID` after a dropped connection or a
restarted runtime (for up to `reconnectTimeoutMs`, 60 s), with the same bounded queue as on a pipe (a reader that
falls behind ends the stream and opens another after the last event it holds; durable events arrive once, in
order). `unsubscribe` is local (it closes the stream); unsubscribing a stream that already ended or was
unsubscribed succeeds, as on a pipe (section 8.5), for the last 4096 of them, and one the client never had is
`not_found`. Aborting a call's signal closes its request; `close()` closes every request in flight and stops the served
handlers (the runtime and its runs go on; there is no process to wait for, and `kill()` is `close()`). An answer
the protocol does not define (a status outside section 11.3, a body that is not JSON, a status that does not
match its error code, a connection that closed, no answer within the wait plus `requestTimeoutMs`) rejects with a
`TransportError`, a `ReinsError` with code `internal`: its outcome is unknown, as for a lost reply, and the client
stays usable. A request the runtime refused before it ran (`too_many_requests`) is sent again after its
`Retry-After`, at most five times. `wait` shortens its waits so that the answer can arrive within `timeoutMs`.

An HTTP request cannot carry the runtime's requests to the host, so controllers, tools and models are served over
the remote-worker lease protocol (section 11.6) as the remote worker `options.worker` (a name the token's
principal may serve): `connectHTTP` announces them before it resolves (`client.hello` is the runtime's answer,
`client.capabilities` the negotiated capabilities), and a loop leases the requests addressed to them, at most
`options.leases` (16) at a time, and runs the same handler code as on a pipe: deltas are posted as they come, a
lease is renewed at half its time (at most every 100 ms, whatever `expires_in_ms` the runtime answers; its time
counts from the head of the answer that granted or renewed it, so reading a large request never delays the first
renewal past half the lease), a renewal
that fails (the run was cancelled, the deadline passed) or has no answer by the time the lease expires (at least
1 s) aborts the handler's signal as a `cancel` notification would, and the reply is posted. The announcement
lists the worker capability `durable_leases` (protocol section 11.6, revision 1.4): a renewal, delta or reply that
fails with a transport failure (the runtime is restarting, the connection dropped) leaves the handler running and
is sent again after a pause that starts at 50 ms and doubles up to 1 s, until it is answered or the lease would
have expired by its last renewal. A runtime that restarts on the same store restores the lease of a call of a
tool that is not idempotent, so the work goes on and its reply decides the reconciliation of the call
(`applied`); a duplicate reply is answered `answered`. Deltas stay in order: a later one waits for the one being
sent again, and at most 64 deltas of at most 1 MiB together wait behind it; beyond either bound the oldest waiting
deltas are dropped (a delta is progress; the dropping is logged once per outage), and the reply is never dropped.
`start` turns a controller of kind `host` that the client serves into the remote worker's
(`{kind: "worker", worker}`) and adds the worker to the configuration's `workers` as `{kind: "remote"}`
(`remoteWorker()`); a tool or model the client serves is named as on a pipe. When the runtime restarts, the loop
announces the worker again. `options.policies` serves policies as the remote worker's (revision 1.4, H1): the
announcement lists the worker capability `policies` (`POLICIES`) without `provides.policies`, and once the
runtime's answer lists `policies` a second announcement provides them; only then are policy queries (`invoke`
`policy:<name>`, leased, with the query's `deadline_ms`) answered, and until then they get
`unsupported_capability`. Both announcements go again whenever the runtime asks for one. `start` does not rewrite
a policy of kind `host`, which the runtime refuses over HTTP: a run names the remote worker's policy with
`workerPolicy(options.worker, name)`. Over HTTP every host capability is in effect, so
`hasCapability(WORKER_POLICIES)` is true. Without `options.worker` nothing is announced and `hello` throws; serving
anything needs it.

The client uses `node:http` and `node:https`, not `fetch`: the WHATWG URL parser behind `fetch` turns a
percent-encoded dot segment (`%2E%2E`) back into `..`, so a run named `..` would never reach the runtime. Each
request has a connection of its own (no agent, no proxy), so that aborting it closes its socket at once.

## Serving controllers, tools, models and policies

What a host serves is named in `ClientOptions` and listed in its `hello`; since revision 1.4 it can change after
that (`client.provide` and `client.serve`, G2, below):

```ts
import { Client, ReinsError, chatRequest, finish, policyAllow, policyDefer, tool } from "reins";

const lint = tool(
  { name: "lint", description: "Lint the workspace.", input_schema: { type: "object" }, effects: ["fs.read"], idempotent: true },
  async (call, progress) => {
    progress({ done: 1, of: 2 }); // tool.progress, for the host only
    if (call.signal.aborted) throw call.signal.reason;
    return { value: { warnings: 0 }, evidence: [{ name: "lint", passed: true }] };
  },
);
const client = await Client.connect({
  controllers: { mine: (call) => ({ state: {}, action: finish({ done: true }) }) },
  tools: [lint],
  models: { local: (call, delta) => ({ text: "...", tool_calls: [], stop: "end", usage: { input_tokens: 1, output_tokens: 1 } }) },
  policies: { gate: (query) => (query.effects.includes("fs.write") ? policyDefer("writes need approval") : policyAllow()) },
});
```

A tool that names paths in its arguments lists JSON Pointers to them in its spec's `path_args` (protocol 1.3,
section 5.2), for example `path_args: ["/path"]`: the runtime reads the paths of each call from them, so `paths`
policy rules match the call, approvals carry and are bound to the paths, and a path outside the workspace is
refused with `validation_failed` before the tool runs.

Every request runs at once, concurrently with the others, with `call.signal`: it aborts when the runtime sends
`cancel` (the reply is then never sent), when the request's deadline passes (the reply is `deadline_exceeded`;
`call.deadline` is a `Date.now()` time; a handler that ignores its signal replies when it returns, and the runtime
discards that late reply), or when the connection ends. A deadline further away than a timer can wait (2^31 − 1
ms, about 25 days; `deadline_ms` may be up to 2^53 − 1) is waited for in steps, never cut short; `wait` with such a
`timeoutMs` does the same. That holds for a served controller too: with the capability `deadline` (protocol
revision 1.4, offered by default), every `decide` request carries `deadline_ms`, the time the runtime waits for
the decision (section 6.1), which the controller reads as `call.deadlineMs` (and `call.deadline`, a `Date.now()`
time); when it passes, `call.signal` aborts with a `TimeoutError` and the request is answered `deadline_exceeded`.
Without the capability a decide request has no deadline here and the runtime's own decide deadline applies. A
policy query (`PolicyQuery`) carries `signal` and `deadline` (a `Date.now()` time, revision 1.4) as well, outside
the query's wire members: a policy served by a worker sees its signal abort when the runtime sends `cancel` for the
query, at the query's deadline and when its run is cancelled (section 7.8). `progress` and `delta` stream until the reply. Every
request that is not cancelled gets exactly one reply, and it validates: a tool result that is not a `ToolResult`
object, evidence that is not a list of evidence objects, or a decision whose action or custom events do not match
the schema gets one error reply (`tool_failed`, `internal`) with `data.path` instead.

A handler's failure is mapped as follows: a `ReinsError` whose code is registered or an application code
(`x_...`) is sent as it is; another code becomes the handler's fallback code with a note; an `AbortError` becomes
`cancelled` (`deadline_exceeded` when the request's deadline aborted the signal) and a `TimeoutError`
`deadline_exceeded`; anything else becomes `tool_failed` (tools), `model_failed`
(models) or `internal` (controllers, policies) with its message, and is logged with its stack (`options.log`). A
value, evidence or error data that cannot be encoded (NaN, a function, a cycle) gets exactly one error reply; the
connection carries on. A thrown value without a string form (an object without a prototype, a `toString` that
throws, a hostile `Proxy`) is described instead (`describeThrown`), so a reply is still sent and no rejection is
left unhandled. The runtime then restricts what each extension may report (section 4.4).

The binding answers what a correct runtime never sends: requests of another version get `unsupported_version`,
unknown ops `unsupported_op`, requests that do not match the schema `invalid_message` with `data.path`, invokes
of a capability nobody serves `unsupported_capability`. A second request with an ID in flight is ignored and
logged. A line that is not a JSON object, or has no usable `id`, is a connection fault.

**Capabilities** are negotiated per connection and, since revision 1.4, per controller (G3). A controller that
declares `capabilities` (a script declares `SCRIPT_CAPABILITIES`, with `children` and `run_info` since revision 1.4:
no `signal`, `verify` or `budget`) has its own set once the runtime knows it: on a pipe that negotiated the host
capability `provide` the handshake's `provide` carries it, a worker lists it in its hello reply, and a remote worker
in its second announcement (**Serving them** below). That controller's runs are then governed by the base
capabilities plus those it declared that the runtime listed, which `client.controllerCapabilities(name)` reports
and which may be wider than the connection's. So on one connection a signal to a script's run fails with
`unsupported_capability` while the run of a controller that declares `signal` accepts it (conformance scenarios
`host-extensions-controller-capabilities` and `workers-controller-capabilities`). The connection's own set still
governs controllers that declare nothing and every run on a runtime without `provide`, so without
`options.capabilities` the binding still offers in `hello` every capability of version 1 narrowed by the served
controllers: a controller that declares `capabilities` removes what it does not handle, and a script is safe on an
older runtime too. `options.capabilities` sets the connection's offer exactly.

Host capabilities (`HOST_CAPABILITIES`: `REMOTE_WORKERS`, `WORKER_POLICIES`, and since revision 1.4 `PROVIDE` and
`ARTIFACTS`, section 3.3) are negotiated in the host hello only and never govern a run, so they are never in
`client.capabilities`. Without `options.capabilities` the binding also offers `worker_policies` (revision 1.4), so
that a run may name a policy a worker serves (`workerPolicy(worker, name)`, `{kind: "worker", ...}`);
`hasCapability` reports a host capability that was offered and answered, and over HTTP every host capability (as
protocol section 11.4 says; `provide` and `put_artifact` simply have no HTTP request).

**Revision 1.4 extensions** (`src/extensions.ts` and `src/served.ts`, all exported from `reins`):

* *Run information* (capability `run_info`, section 6.1): `call.runInfo` of a `DecideCall` is a `RunInfo` (the
  run's `tools` as `ToolSpec`s, `models` as `RoleFeatures`, `grants`, `verify`, `options`) or `undefined` when the
  runtime did not send it; `runInfoTool(info, name)`, `runInfoHasTool`, `runInfoToolNames`, `runInfoFeatures(info,
  role)` (`undefined` for an unknown role), `runInfoSupports(info, role, feature)` and `runInfoVerifyRequire` answer
  the usual questions, and take `undefined`. It is computed when the run becomes active and never stored, so a
  controller must not let it change the actions it asked for before.
* *Context builders and observers* (section 7.9): `ClientOptions.contextBuilders` (`{name: builder}`) and
  `observers`. A builder is an object with `assemble(request)` or a function; it receives a `ContextRequest`
  (`role`, `args`, `contextChat(request)`, `maxTokens`, `maxBytes`, `options`, a read-only `workspace`, `deadline`,
  `signal`) and returns a `ContextValue`: the assembled args, the `ContextItem`s considered and the estimated
  tokens. Arguments that do not validate against `ContextArgs` are answered `invalid_message` with the path under
  `/args`; a value that does not validate against `ContextValue` is the builder's failure, `internal` with the path
  under `/value`. An observer (`observe(batch)` or a function) receives an `ObserverBatch` (`events`, never empty,
  and `dropped`); its answer is `{}`, its error is logged by the runtime and never changes the run.
  `client.serves("context_builder", name)` and `serves("observer", name)` tell what is served.
* *provide* (host capability `provide`, section 8.15): `await client.provide(provision, withdrawal)` adds, replaces
  or withdraws what the connection serves and returns the `ProvidedNames` the connection provides afterwards; the
  request is validated before it is sent (`invalid_message` with the path), and nothing to change is
  `invalid_message` (`data.path` `/params`, `provideParams`). `client.provision()` is what the served handlers need
  beyond `hello`: controllers that declare `capabilities` (an empty list too), models that declare chat `features`
  (`ModelProvider.features`), every context builder and observer, sorted (`ProvidedController`,
  `ProvidedModel`); `WorkerProvides` has the same members. Over HTTP `provide` has no request (`unsupported_op`):
  a remote worker announces again.
* *Artifacts created during a call* (capability `artifacts`, section 7.10): `artifactPut(kind, content,
  mediaType?)` builds an `ArtifactPut` (`json` from a JSON text or any value, `text` and `log` from UTF-8,
  `binary` from bytes as base64; `diff` and anything else are `invalid_message` with `data.path`), `artifactData`
  its bytes, `WorkerArtifactParams` the params of the worker request `artifact` (`DEFAULT_ARTIFACT_READ`,
  `MAX_ARTIFACT_READ`), and `leaseArtifactRead` and `leaseArtifactPut` the lease steps of a remote worker (section
  11.6).
* *Structured output and media* (section 7.7): `ChatRequest.structured` is a `StructuredRequest` (`name`, `schema`,
  `description`), `ChatOutput.structured` the value (absent, `null` for an explicit null, `false` and `0` are
  values). `ImageBlock` and `DocumentBlock` hold a `MediaSource` (`base64Source`, `artifactSource`, `textSource`;
  `mediaBytes(source)`), `imageFromBytes(mediaType, data)` builds one, `userBlocks(...blocks)` a user message of
  blocks and `toolResultParts(id, parts)` a tool result of text and images (`IMAGE_MEDIA_TYPES`,
  `DOCUMENT_MEDIA_TYPES`). `ChatFeature` names the features a model role declares.

**Serving them.** Without `options.capabilities` the binding offers `run_info` with the other capabilities, and the
host capabilities `worker_policies`, `provide` and `artifacts`. When the runtime answers `provide` and something
served needs it, the handshake ends with a `provide` of `client.provision()`, so a controller's declared
`capabilities` govern its runs (section 3.3: the base capabilities and those it declared that the runtime's hello
lists; `client.controllerCapabilities(name)` says which) and a model's `features`, the context builders and the
observers are known to the runtime. `options.deferred` (`{tools: ["note"]}`, any kind) serves an item but leaves it
out of `hello` and the handshake's `provide` until `client.provide(client.provisionFor({tools: ["note"]}))` names
it; `provisionFor` throws `not_found` (`data.kind`, `data.name`) for a name that is not served.
`await client.serve({controllers, tools, ...})` adds handlers after the connection is made and provides them;
`client.canServe` says whether it can (on a pipe with `provide` negotiated, over HTTP as a remote worker). An
`Agent` given a client whose connection does not serve its loop's controller or its tools serves them that way,
and fails with a composition error when the client cannot. A host-served tool's `call.artifacts` (`CallArtifacts`:
`put`, `putValue`, `read`, `readAll`) puts with the host operation `put_artifact` and reads with `artifact`; a decide
request's `call.artifacts` reads only (a put is `conflict`, `data.reason` `not_in_flight`). Over HTTP
(`Client.connectHTTP` with `worker`) the client is the remote worker: what needs `provide` goes in the second
announcement, `provide` announces again, and artifacts use the lease steps. A runtime that refuses the members only
`provide` allows (`invalid_message` with `data.path` under `/provides/controllers/N/capabilities`,
`/provides/models/N/features`, `/provides/context_builders` or `/provides/observers`) gets an announcement without
them, logged; any other refusal rejects.

## Script controllers

The plan's sample, in TypeScript:

```ts
import { Client, anthropic, disposable, hosted, script, staticPolicy } from "reins";
import * as tools from "reins/tools";

const portPackage = script(async (ctx) => {
  const { package: name } = ctx.task as { package: string };
  const baseline = await ctx.tool("capture_go", { package: name });
  let feedback: unknown = null;
  for (let attempt = 0; attempt < 3; attempt++) {
    const patch = await ctx.ask("editor", "propose_patch", { package: name, baseline, feedback });
    const trial = await ctx.workspace.trial(patch as { patch: string });
    const report = await trial.tool("parity", { baseline });
    await ctx.emit("parity.checked", (report.value as { summary: string }).summary);
    if ((report.value as { passed: boolean }).passed) return ctx.success({ diff: trial.diff, evidence: report });
    feedback = (report.value as { smallest_mismatch: unknown }).smallest_mismatch;
  }
  return ctx.blocked("parity_failed", { evidence: feedback });
});

const grants = ["fs.read", "fs.write", "exec"];
const client = await Client.connect({ controllers: { port: portPackage }, tools: [captureGo, parity] });
await client.start({
  task: { goal: "Port ini", input: { package: "ini" }, workspace: disposable("/src/port", ...grants) },
  config: {
    controller: hosted("port"),
    tools: ["capture_go", "parity", tools.FORK, tools.APPLY_PATCH],
    models: { editor: anthropic("model-name") },
    policy: staticPolicy("allow"),
    grants,
  },
});
```

`captureGo` and `parity` are host tools (`tool(spec, invoke)`).

The context (`ScriptContext`) offers `run`, `task` (the task input; `rawTask` keeps its numbers exactly),
`tool(name, args)`, `toolIn(workspace, name, args)`, `model(role, args)`, `ask(role, method, fields)`,
`structured(role, name, fields, schema)`, `workspace.trial(patch)`, `emit(name, data)`, `input(prompt, schema?)`,
`checkpoint(label)`, the run information (`runInfo`, `tools`, `verifyRequire`, `features(role)`), and the outcomes
`success(output, {workspace})`, `successIn(workspace, output)`, `blocked(reason, data)` and `fail(error)`. A tool
outcome (`ToolOutcome`) has `value` and the bound `evidence`; it is written as its value. `input` asks the host
for input (the action `input`); the response must satisfy `schema` (a JSON Schema: an object or a boolean) when
one is given.

A script runs again from the start at each decision; the outcomes of its earlier actions come from a journal in
the controller state, in the layout of protocol section 6.8 (revision 1.4), which `core/src/script.rs`, the Go and
the Python bindings share: `{"journal": [...], "pending": {...}}`, each entry the controller event without its
null members plus `"args": "sha256:<hex>"` of the RFC 8785 form of the action's arguments (an `input` hashes
`{"prompt"}` and its `"schema"` when it has one; `actionDigest(action)` computes it), with the same determinism
checks and the same error messages. The state is bounded by its RFC 8785 length (`journalSize(state)`): 1 MiB by
default, `script(fn, {journalLimit})` within 1 KiB to 8 MiB (`MIN_JOURNAL_LIMIT`, `MAX_JOURNAL_LIMIT`; a value
outside is clamped). A state written by Rust, Go, Python or TypeScript is continued by any of them
(`test/journal.test.ts` runs the Rust, Go and Python helpers), and `test/script-fixtures.test.ts` replays the
conversations of `protocol/fixtures/journal/`.

**Run information** (capability `run_info`, revision 1.4). `ctx.runInfo` is the run as the runtime resolved it
(`RunInfo`, or `undefined`): `ctx.tools`, `ctx.verifyRequire` and `ctx.features(role)` read it. Like the task input
it is never journaled, and a request sent again after a recovery may carry another value (or none), so a script
must not let it change the actions it asked for in steps the journal already records.

**Structured calls** (chat feature `structured`, revision 1.4). `await ctx.structured(role, name, fields, schema)`
asks the model role for one JSON value that satisfies `schema` and returns it: the request is one user message, the
RFC 8785 JSON of `fields`, with `structured` `{name, schema}`, journaled as an ordinary model entry (the Rust
reference's `ctx.structured`; `test/script-helpers.test.ts` checks it against `echo-structured.jsonl`). An output
without `structured`, or with `null`, rejects with `model_failed` and `data.reason` `no_structured_output`; a name
that is not a name, a schema that is neither an object nor a boolean, or fields that cannot be encoded fail the
decision (`bad_arguments`). A model without the feature is refused by the runtime (`validation_failed`); use
`ctx.ask` for it.

**Trials** (P7, revision 1.4). A trial ends with its `Symbol.asyncDispose`: `await using trial = await
ctx.workspace.trial(patch)` where the runtime supports it, else a `finally` block (Node 22 has no `await using`):

```ts
const trial = await ctx.workspace.trial(patch);
try {
  const report = await trial.tool("check.run");
  if (report.value === "ok") return trial.success({ ok: true });
} finally {
  await trial[Symbol.asyncDispose]();
}
return ctx.blocked("checks fail");
```

At its end the fork is discarded (the tool `workspace.discard` on it, a journaled tool action) when the run has the
tool (its run information lists `workspace.discard`) and the trial was not selected for the run's outcome
(`trial.success`, or `ctx.success` naming the trial or its diff) nor discarded already (`trial.discard()`, or the
tool on it). Without run information, or without the tool, the fork stays until the run's workspaces are released,
as before. While the journal still records later steps the end follows the journal instead (it discards exactly
when the next recorded step is the discard), so a request without run information after a recovery replays the
same steps. A suspended script never reaches the end; a discard that fails does not change the outcome.

**Child runs** (capability `children`, protocol sections 6.8.9 and 10.11). `await ctx.spawn([...])` creates
child runs from `ChildSpec` values (`key`, `input`, and optionally `controller`, `budget`, `grants`; an `input`
left `undefined` is written as `null`) and returns a `SpawnedChild[]` (key and run ID, `<effect>/<key>`, in the order
given); it does not wait. `await ctx.join(runs)` waits for the runs named, or with no argument for every child not yet
joined, and returns their `ChildResult[]` (`status`, `output`, `diffs`, `evidence`, `error`; plain JSON values, with a
`bigint` for an integer beyond 2^53) in the order of their spawns. A child that failed is a result; a refusal
(`validation_failed` with `data.reason` `duplicate_key`, `not_a_child`, `fan_out` and so on) rejects with a
`ReinsError`, which the script may catch. Both are journaled like the other actions: the digest of a spawn is over
`{"children": [...]}`, that of a join over `{"runs": [...]}`, or `{}` without runs. A child without `grants` takes the
parent's grants and one with `grants: []` none. The results of a join count in full towards the journal bound.

```ts
const spawned = await ctx.spawn([
  { key: "lexer", input: { part: "lexer" } },
  { key: "ast", controller: "reviewer", input: { part: "ast" }, grants: ["fs.read"] },
]);
const results = await ctx.join(); // every child: results[0].status, results[0].output, results[0].diffs
```

**Tools of MCP servers that ask for input** (section 6.8.8). `await ctx.mcpCall(server, tool, args)` calls the tool
`mcp.<server>.<tool>` and, while it fails with `tool_failed` and `data.reason` `input_required`, answers the
server's requests in RFC 8785 order of their keys (UTF-16 code units): an elicitation with `input(prompt, schema)`, a
sampling request with `model` on its role, then the companion tool `mcp.<server>` with the continuation and the
responses. It resolves to the tool's `ToolOutcome`, or rejects with its error (also an `input_required` whose
requests cannot be read) or the error of an `input` or `model` action. After `{maxRounds}` rounds
(`DEFAULT_MCP_ROUNDS`, 8; clamped into 1 to `MAX_MCP_ROUNDS`, 64) a server that still asks rejects with `blocked`.
Every step is an ordinary journaled action, and the loop starts when the call is first awaited.

A script's own errors fail the decision with code `internal` and a `data.reason` (`ScriptErrorReason`,
`SCRIPT_ERROR_REASONS`; `scriptErrorReason(error)` reads it):

| `data.reason` | When |
|---|---|
| `not_deterministic` | An action differs from the journal entry at its place (`data.step` is the entry's index). |
| `unexpected_event` | The event is not the outcome of the pending action (or a start event after the script ran). |
| `bad_journal` | The state is not a journal (a stray member, an entry that is not one, an unreadable error or evidence). |
| `bad_arguments` | The script asked for an action it cannot describe: a bad name, arguments that cannot be encoded, an ending it cannot form, a spawn without children or with a child that is not a child specification, a join whose runs are given but empty, name a run twice or hold a value that is not a run ID, a `maxRounds` that is not an integer. The script cannot catch it. |
| `awaited_outside` | The script awaited something other than its context. |
| `journal_limit` | The new state would exceed the bound (`data.limit`, `data.size`); a finish the gate rejected is measured too. |

A script must be deterministic and await only its context: no clock, random numbers, files or network. A context
call takes its step when it is first awaited (or `then` is called on it), as a Rust future or a Python coroutine
does and as a Go call does when it is made: an action the script creates but never awaits takes no step, and
actions take their steps in the order they are awaited. The decision is taken once the script has settled or waits only on its first new action; a script that
awaits anything else fails the decision with `internal` and `data.reason` `awaited_outside` ("the script awaited
something other than its context; scripts may only await ctx calls").
A `ReinsError` that escapes the script ends the run with `blocked` (`data.cause` holds it); any other thrown
value fails the decision with `internal`. A failed action rejects its promise with a `ReinsError`, which the
script may catch.

Where the plan's sketch has no meaning on the wire, the binding says what it does instead:

* `ctx.model("editor").propose_patch(fields)` is `ctx.ask("editor", "propose_patch", fields)`: a canonical chat
  request with one user message (the RFC 8785 JSON of the fields) and one offered tool named `propose_patch`; its
  answer is the arguments of the model's call of that tool (a string is parsed as JSON), and a model that calls no
  such tool fails with `validation_failed`. The request is identical to the Python binding's. It works with every
  model; `ctx.structured` (above) uses the protocol's structured call (revision 1.4) and needs a model role with
  the feature `structured`.
* `async with ctx.workspace.trial(patch) as trial` is `const trial = await ctx.workspace.trial(patch)`: it forks
  the run's workspace (`workspace.fork`) and applies the patch (`workspace.apply_patch`, with the text of a diff
  or `{patch}`). Its end (`Symbol.asyncDispose`, see **Trials** above) discards the fork when the run has
  `workspace.discard` (`tools.DISCARD`); `await using` works where the runtime supports it (Node 22 does not).
* `ctx.success(diff=trial.diff, evidence=report)` is `ctx.success({diff: trial.diff, evidence: report})`: a
  `Trial` or `TrialDiff` in the output (or one of its members) finishes in that workspace and is written as
  `{"workspace": id}`. The diff itself reaches the host as the run result's `diffs`, not inside the output.
  `report.passed` is `report.value.passed`.
* The plan's parameters after `ctx` have no TypeScript equivalent: read them from `ctx.task`.
* `ctx.emit(name, data)` publishes with the next decision. It can be awaited, as in the sketch, or not.

## Composing an agent

```ts
import { Agent, anthropic, disposable, staticPolicy, sqliteStore } from "reins";
import * as coding from "reins/coding";
import * as tools from "reins/tools";

await using agent = new Agent({
  model: anthropic("model-name"),
  context: coding.repoContext(),
  tools: tools.combine(tools.editing(), tools.host(parity)),
  loop: coding.repair({ maxRepairs: 2 }),
  verify: coding.requireEvidence("parity"),
  policy: staticPolicy("allow"),
  grants: ["fs.read", "fs.write", "exec"],
  store: sqliteStore("/var/lib/app/runs.db"),
  maxSteps: 24,
});
const run = await agent.start({ goal: "Make the tests pass", workspace: disposable("/src/app", "fs.read", "fs.write", "exec") }, { run: "fix-42" });
const result = await run.wait();
```

`agent.runConfig()` is the configuration every run gets; it throws when the composition is not usable (no loop,
a loop option the controller does not take, a tool the loop uses that the run lacks, two different host tools of
one name, a role bound twice). `agent.start(task, {run})` starts a run, with a host-chosen ID when `run` is given;
`agent.run(id)` is a handle for an existing run; a `Run` has the host operations bound to its ID. The agent starts
its runtime on first use with what the configuration needs it to serve: the loop's controllers (`hostLoop`), the
host tools, models bound with `servedModel(provider, impl)` and a policy given with `servedPolicy(name, impl)`.
Loops are `coding.repair(options)`, `coding.review(options)`, `builtinLoop(name, options)`,
`hostLoop(name, controller)` and `workerLoop(name, workerName, worker)`; `config.model` is bound to the loop's
model role (`coder`, or `reviewer` for `coding.review`). `coding.repair` mirrors the Rust `Repair::configure`:
every gate name whose check tool is a tool of the run becomes a check of the loop, and the checks' evidence names
join the gate.

Parts of the plan's sketch are not settings of a run, and the binding does not pretend they are:

* `store` is a setting of the runtime process (`--store`). The agent passes it to the runtime it starts; combined
  with an existing `client` it is an error, and so is a `runtime.store` that disagrees.
* What a host serves belongs to its connection, not to a run. Since revision 1.4 it can change after `hello` (G2):
  `client.provide(provision, withdrawal)` adds, replaces and withdraws items, and `client.serve({controllers,
  tools, ...})` adds handlers and provides them (on a pipe that negotiated `provide`; over HTTP the remote worker
  announces again; conformance scenarios `host-extensions-provide` and `workers-update`). An agent given an
  existing `client` that does not serve the configuration's controllers, tools, models or policies
  (`client.serves(kind, name)`) serves them that way, and refuses the client only when `client.canServe` is false:
  a runtime without `provide` (`host-extensions-provide-not-negotiated`).
* An agent whose loop is a script refuses a connection whose set for the script (`client.controllerCapabilities`:
  its own once declared, the connection's otherwise) holds a capability the script does not handle (an explicit
  `runtime.capabilities` on a runtime without `provide`).
* A host chooses `coding.repoContext()` or serves its own context builder and observers (P8, revision 1.4):
  `ClientOptions.contextBuilders` and `observers` (or `client.serve`) serve them, the agent's `context: {builder:
  name}` names the builder for its runs, and a host's observer receives the events of the runs the host serves
  (conformance scenarios `host-extensions-context-builder`, `host-extensions-observer` and
  `workers-context-builder`). The verifier stays the runtime's: a verification gate requires evidence, which the
  run's tools (served ones too) return; `verifier:<name>` stays reserved (protocol section 7).
* `coding.Require` of the Go binding is `coding.requireEvidence` here.

## Workers

```ts
import { tool } from "reins";
import { serve } from "reins/worker";

const parity = tool({ name: "parity", description: "Compare with Go.", effects: ["fs.read", "exec"] }, async (call, progress) => {
  progress({ step: "build" });
  return { value: { passed: true }, evidence: [{ name: "parity", passed: true }] };
});
await serve({ tools: [parity], name: "parity-worker" });
```

A run configuration names the worker (`workers: {parity: {command: [process.execPath, "worker.js"]}}`, or
`tools.worker("parity", worker, "parity")` and `workerLoop` in an agent). The worker answers `hello` with what it
serves and the capabilities its controllers handle, then serves every `decide` and `invoke` concurrently, with the
same signals, deadlines, streaming and error mapping as a host. A line that is not a request is described on
standard error and the worker goes on (section 13). When standard input ends it aborts what is in flight, waits up
to `graceMs` (5 s) for the handlers and exits with status 0. While it serves, what else the process writes to
`process.stdout` (`console.log`) goes to standard error; write nothing to standard output before `serve`, and give
child processes `"pipe"` or `"ignore"` for theirs. `serve({input, output, exit: false})` serves other streams and
resolves instead of exiting.

`options.policies` serves policies under the worker capability `policies` (revision 1.4, H1): the hello reply
lists it, with `provides.policies`, only when the runtime's hello offered it, and a later hello without it
withdraws them; a policy query before then gets `unsupported_capability`. A policy's signal aborts at the query's
`deadline_ms` (the reply is then `deadline_exceeded` if the handler throws) and on `cancel`; an error or no answer
in time counts as `deny` in the runtime. A run names such a policy with `workerPolicy(worker, name)`, where
`worker` is the key of the worker in `workers`. `serveHTTP` with `options.policies` announces twice, as
`Client.connectHTTP` does ([Over HTTP](#over-http)).

`options.contextBuilders` and `options.observers` (revision 1.4) serve the runtime's `context:<name>` and
`observer:<name>` invokes with the handlers described [above](#serving-controllers-tools-models-and-policies). The
hello reply lists the worker capability `provide`, with `provides.controllers[].capabilities`,
`provides.models[].features`, `provides.context_builders` and `provides.observers`, only when the runtime's hello
offered it and a served handler needs it (section 7.2); without it a controller is governed by the connection's
capabilities and the context builders and observers are not served. An observer receives the redacted events of the
runs whose `workers` name the worker, and its queue is flushed before the runtime stops the worker, so it sees
`run.completed`. The reply lists `artifacts` when the runtime offered it and a tool or a controller is served: a
tool's `call.artifacts` then creates artifacts with the worker request `put_artifact` and reads them with
`artifact` (request IDs `w<n>`), and a controller's reads the artifacts its decide request names; before that both
fail with `unsupported_capability` without sending anything. `serveHTTP` does the same with the lease steps
`artifact_put` and `artifact_read`, and announces what needs `provide` in its second announcement, falling back as
`Client.connectHTTP` does. `test/workers/served-worker.ts` serves one of each.

`serveHTTP(options)` serves the same handlers as a remote worker (protocol section 11.6) of a runtime's HTTP
endpoint: a process the runtime does not start, named in a run's `workers` as `remoteWorker()`. The endpoint,
token and name come from `options.url`, `options.token` (or the file `options.tokenFile`) and `options.worker`,
else from `REINS_URL`, the file named by `REINS_TOKEN_FILE` (or `REINS_TOKEN`) and `REINS_WORKER`; the token's
principal must be allowed to serve the worker (the runtime's `http.principals.<p>.workers`), and the token is never
logged. serveHTTP deletes `REINS_TOKEN` from `process.env` once it has read the settings, whether it used it or not,
so that the processes the handlers start do not inherit the token; `REINS_TOKEN_FILE` is still the better choice,
since the variable is in the process's initial environment (`/proc/<pid>/environ`). It announces the handlers (an announcement that fails rejects), calls `options.ready` with the runtime's
answer, then leases at most `options.leases` (16) requests at a time until `options.signal` aborts, or, without
one, until SIGTERM or SIGINT (on Windows also SIGBREAK, the Ctrl-Break a supervisor sends: `stopSignals`,
`installStopHandlers`), after which it exits with status 0 (`exit: false` resolves instead). A failing
endpoint is retried and the announcement repeated when the runtime asks for it (after a restart). Each handler's
signal is aborted by the request's cancellation, its deadline or the stop; deltas and the reply go to its lease.
The announcement lists the worker capability `durable_leases`: the worker keeps a lease's work through a
transport failure and sends its renewal, deltas and reply again until the lease would have expired, so a call it
is serving survives a restart of the runtime (see [Over HTTP](#over-http)).
`test/workers/text-tool-worker.ts` serves either way: over HTTP when `REINS_URL` is set.

**Standard output** is the protocol channel of a worker the runtime starts, so a child process that inherits it
writes into the protocol. Node cannot move the descriptor (no `dup2` without a native addon): on every platform give
spawned children `stdio: childStdio` (`["ignore", 2, 2]`, exported by `reins/worker`: their output goes to standard
error) or `["ignore", "pipe", "inherit"]`, never `"inherit"` for standard output.

The runtime starts a process worker with a cleared environment: it gets only the runtime's baseline (`PATH`,
`HOME`, `LANG`, `LC_ALL`, `TZ` and `TMPDIR`; on Windows also `SystemRoot`, `PATHEXT`, `TEMP`, `TMP` and
`USERPROFILE`) plus the worker's `env` in the run configuration (protocol section 9). A variable a worker needs,
such as `NODE_PATH` or `NODE_OPTIONS`, is a literal value of `env`; a credential is `envFrom("NAME")`, which the
runtime passes only when it was started with `--allow-env-from NAME`. A worker that imports an installed `reins`
package needs nothing more. This is by design: inheriting the runtime's environment would hand its credentials to
every worker (docs/missing-primitives.md, S3).

**Isolation.** A tool declares the isolation it requires with `isolation` in its specification
(`Isolation.Process`, `Isolation.Sandbox`), and since revision 1.4 the runtime contains a process worker as a
whole, at the highest level that the tools it serves declare (protocol section 10.12). **A worker that serves a
`sandbox` tool takes the network away from all of its tools**: they all run without network, with a file system
that is read-only except the run's workspaces (those that exist when the worker starts) and a private temporary
directory, and with an empty home directory. Put tools that need the network (a download, a package registry, a
web API) in another worker. The runtime learns the level from the worker's `hello`: it starts the worker at
`process`, and when the answer lists a `sandbox` tool it starts the worker again in the sandbox and requires the
same answer, so the worker's code before `serve` runs once outside the sandbox and must not depend on where it
runs. The home and temporary directories are empty there, so the worker's script, its `node_modules` and `node`
itself (which version managers install in the home directory) must be elsewhere, or in the root of the run's
`local` workspace. `sandbox` is provided on Linux only; elsewhere such a worker's start fails with `isolation_unavailable`. A
remote worker (`serveHTTP`) runs in a process the runtime did not start: its tools' levels are its own claims,
which a runtime may refuse (`not_contained`). So are the levels of tools this host serves: a runtime started with
`isolationClaims: "refuse"` disables them with `isolation_unavailable` and `data.reason` `not_contained` before its
policy is asked, and never invokes them.

## Tests

`npm ci && npx tsc --noEmit && npm test` runs everything (`node --test`). The tests that need a runtime use
`REINS_RUNTIME` when it is set; otherwise they run `cargo build -p reins-runtime --bin reins-runtime` in the
repository root and use `target/debug/reins-runtime`; without cargo they use that binary if it exists. They skip,
saying why, only when there is no cargo and no binary; a build that fails, or a `REINS_RUNTIME` that does not
exist, fails them. The journal tests also build a Rust helper (`target/debug/reins-ts-journal-check`, offline,
from `core`) and a Go helper (`test/gojournal`, against `bindings/go`); they skip when cargo or Go is missing. They
run the Python helper (`bindings/python/tests/journal_helper.py`) with a `python3` of 3.10 or later, and leave
Python out, saying why, without one.

| File | What it covers |
|---|---|
| `json.test.ts`, `schema.test.ts`, `errors.test.ts` | Strict parsing, numbers, RFC 8785 and serde forms; the embedded schemas against the protocol's and its fixtures; the 28 codes. |
| `client.test.ts`, `wire.test.ts` | Every host operation against the runtime; the runtime's flags, `isolationClaims: "refuse"` disabling a host tool that declares process isolation (`not_contained`), which runs by default; aborted waits never cancel a run; `wait` near its deadline; unknown events and members kept; artifacts checked against their descriptor (base64 text); subscriptions ended by either side; surrogates, long lines and fatal lines against a fake runtime; the release test "run without a terminal": a host program in a new session, with standard input closed and an empty environment, answers an approval through the API and prints the structured result. |
| `served.test.ts` | A script with host tools, models and a policy against the runtime; capability narrowing; cancellation of a tool call in flight; handlers that throw, block, ignore deadlines, return what cannot be encoded; duplicate IDs; deadlines beyond the longest timer (2^31 ms up to 2^53 − 1 ms) kept, and chained timers that fire at their time; a served controller's signal aborted at the `deadline_ms` of its decide request. |
| `script.test.ts`, `journal.test.ts` | The script controller; Rust, Go, Python and TypeScript deciding the same requests and continuing each other's journals (spawns and joins, MCP tools that ask for input; an action created but awaited later, or never, takes its step when awaited, as in Rust and Python), the recorded exchanges, edge cases, the journal bound to the byte, journals in another member order, strings that differ only in normalization, and reordered effects (the same determinism error in every language). |
| `vdiff-fixtures.test.ts`, `vdiff.test.ts` | Every case of `protocol/fixtures/vdiff` (each file's digest checked against `MANIFEST.json`): `check` agrees with `applyTo`, the tree after it or the refusal with its `data` and the directory unchanged, applying twice is `stale_revision` with every path; malformed literals, lengths, base85 lines and groups, header numbers of thousands of digits, unpaired surrogate escapes (refused at step 1, also in a path step 2 would refuse), `1.0` or `true` for the version, repeated members, a mode that is a list, bytes that are not UTF-8, strings that are not Unicode text; White_Space (not JavaScript's `\s`) and format characters at the end of paths; a symlinked root, link loops; a sparse file over 1 GiB (`too_large`); a named pipe (`not_regular`); a write that fails at each step (no temporary file left, the written paths reported as stale); every NTFS and HFS+ alias of `.git` refused as a path and as a link's target (names that only look alike apply), a link target with a NUL byte refused as `bad_path`; a directory replaced by a link outside the root just before a mkdir, a temporary, a rename or a deletion refused there as `bad_path`, with nothing written or deleted outside; the Windows names and links refused with the Windows rules on; `Run.verifiedDiff` against a fake runtime (`digest_mismatch` and `bad_format` with `data.ref`) and `Client.verifiedDiff` on a run that modifies, creates and deletes files in a disposable workspace, applied to a copy of its source. |
| `script-fixtures.test.ts` | The conversations of `protocol/fixtures/journal/` replayed through `script()` running the reference script `journal-echo` (section 6.8.8), reply by reply, and the digests of `args-digests.json`; the journal bound (clamped to 1 KiB..8 MiB, measured as RFC 8785 text), every `data.reason`, `bad_arguments` that a script cannot catch, unreadable journal entries, a journal of 70,000 entries replayed in bounded time. |
| `script-children.test.ts` | `spawn`, `join` and `mcpCall` decision by decision against recorded replies: the actions and their digests, every `bad_arguments` case of a spawn and a join, child entries read as recorded (`null` members of a result dropped, numbers kept exactly), entries that cannot be read (`bad_journal`), refusals the script catches; an MCP tool whose server asks for input, answered in UTF-16 order of the requests' keys, the bound on rounds, requests that cannot be read returned as the tool's error, the error of an input, and the loop starting only when the call is first awaited. |
| `children.test.ts` | Child runs against the runtime, over a pipe and over HTTP: a script spawns two script children that each ask the host for an input and joins them; with `max_concurrency` 1 the second child waits for a slot (its log only `run.started` with its parent, the parent running with no request), the parent's log in its exact order, the spawn's and the join's run IDs and outputs; the runtime killed while the parent waits in its join, a new process on the same SQLite store (new script controllers over the pipe, `--recover` over HTTP) resuming the tree once the lease lapses, the parent's journal replayed. `mcpCall` against the runtime's MCP wiring with the fixture server of `adapters/mcp` (skipped without `python3`): a form elicitation answered as an input, a sampling request served by a host model on the role of the settings, both through the companion tool `mcp.fx`. |
| `agent.test.ts` | The composed configuration of the plan's sketch (validated against the schema), composition errors (`validation_failed`), agents with served models, tools and policies, host-chosen run IDs, the capability check, a given client, two agents on one SQLite store; `tools.DISCARD` (`workspace.discard`, revision 1.4) granting `fs.write`; an agent on a shared client that negotiated `provide` serving and providing the controller its connection lacks, and one on a client without `provide` refused, naming it. |
| `worker.test.ts` | The worker loop of section 13, the worker process (standard output protected, exit at the end of its input), and a worker the runtime starts for a run. |
| `worker-policies.test.ts` | Policies of `reins/worker` over in-memory streams: listed and provided only when the runtime's hello offers `policies` and withdrawn by a hello without it, a query before then `unsupported_capability`, a worker without policies never listing it; a policy query ended by its `deadline_ms` (`deadline_exceeded`) and by `cancel` (no reply); against a fake lease endpoint, `serveHTTP` announcing twice (without, then with `provides.policies`, otherwise equal; `ready` after both) when the answer lists `policies`, a policy lease answered, both announcements again after a `409 conflict` `hello_required`, and one announcement with `unsupported_capability` when the answer does not list it; a leased policy query's signal aborted at its `deadline_ms` (`deadline_exceeded`) and when a renewal answers `cancelled`; `Client.connectHTTP` with `policies` as the remote worker; `workerPolicy` in a run configuration and through an `Agent`, checked against the configuration schema; `Client.attach` offering `worker_policies`, `provide` and `artifacts` by default, `hasCapability` for host capabilities, never in `capabilities`, and a given set as it is; a refused announcement of the members only `provide` allows sent again without them, and a refusal that points elsewhere rejected. |
| `extensions-runtime.test.ts` | Revision 1.4 against the runtime, over a pipe and over HTTP (the client as the remote worker `ts-host`): each controller governed by its own declared capabilities (`controllerCapabilities`, a signal to a controller that does not declare `signal` is `unsupported_capability`) and the run information of one that declares `run_info`; `deferred` tools unknown until `provide` names them, `serve` adding a controller later, a withdrawn tool refused by `start`, an `Agent` on a shared client serving its loop; a context builder and an observer the host serves (the assembled request, redacted events up to `run.completed`); a host tool that puts and reads a PNG artifact, sent to a model that declares `image` as base64, `ctx.structured` and `ctx.ask`; a trial whose fork is discarded at its end when the run has `workspace.discard` and kept without it; `test/workers/served-worker.ts` (a controller that declares `run_info` and reads an artifact in its decide request, a tool that puts one, a model with `image`, a context builder and an observer) as a process worker and as a remote worker. |
| `worker-policies-runtime.test.ts` | Policies served by workers under the runtime (revision 1.4, H1), with `test/workers/policy-worker.ts` as a process worker over pipes and as a remote worker over HTTP (`serveHTTP`, announced twice), and through the host's own remote worker (`Client.connectHTTP` with `policies`): allow, deny (the tool never runs) and defer (a person allows), each `policy.decided` with its reason; a query that never answers denies at the run's `deadlines.decide_ms` (`query.deadline` within it, its signal aborted); a run cancelled while its query waits aborts the query's signal before its deadline and runs no tool; a pipe host that does not offer `worker_policies` gets `unsupported_capability`, a policy the worker does not serve `validation_failed` at `/config/policy/name`. |
| `adversarial.test.ts` | Every operation abandoned through an aborted signal and through `AbortSignal.timeout`, with no listener or pending call left; `close` with calls, handlers and subscriptions in flight; 2000 concurrent calls and 500 concurrent invokes matched by ID; a slow reader with bounded memory that loses no durable event (by count, by bytes, ephemeral bytes, an aborted wait or `close` while it subscribes again, the end of the connection), and against the runtime's log; thrown values without a string form; results and decisions that would not validate; every registry code from a handler; the runtime killed under a subscription, a streamed model and a wait; a worker process (`test/workers/adversarial-worker.ts`) given malformed lines, invalid UTF-8, lone surrogates, exact Unicode, 16 MiB values and deltas, thrown values without a string form, and a handler that ignores its deadline, a cancel and the end of its input. |
| `process.test.ts` | The runtime killed (SIGKILL, SIGTERM) in the middle of calls; resume by another process after a close and after a kill; many runs on one runtime, closed while calls wait. |
| `package.test.ts` | `dist/` built with `npm run build` (which removes it first: a file planted there beforehand is gone, and every file left maps to a module of `src/`), imported through `node_modules` by name and subpath, type-checked by a consumer, and a worker written against it. |
| `mixed.test.ts` | Workers of two languages in one run: a TypeScript controller worker (`test/workers/mixed-controller-worker.ts`) whose run uses a Python tool worker (`bindings/python/tests/workers/text_tool_worker.py`, with `PYTHONPATH` in its `env`) and the built-in workspace tools, both started by the runtime from `config.workers`; skipped, saying why, without a `python3` of 3.10 or later. `test/workers/text-tool-worker.ts` is the TypeScript tool worker of the Python mixed-language test. |
| `exit.test.ts` | The exit test of weeks 6-8 on one runtime and one connection: `coding.repair` fixes a failing unit test with the built-in replay provider and the built-in `check`; `coding.review` reviews that diff; a migration harness written as a script ports a shell script to a JavaScript module with a served editor and small host `capture` and `parity` tools; then `coding.repair` again with a provider served by the test, and with a host `unit` tool instead of the built-in `check`, the loop's configuration otherwise unchanged and the same outcome asserted. |
| `http.test.ts` | The HTTP transport against a runtime serving `--http` with principals whose tokens the test generates (`http-runtime.ts`): a served controller, tool and model on a run named `..`, and `unsubscribe` of ended streams; error codes kept and tokens absent from errors and diagnostics; a lease renewed past its period and cancelled with the run; abandoned waits; a subscription resumed with `Last-Event-ID` across a runtime killed and restarted on its SQLite store, the remote worker announced again; a reader that falls behind its queue; `serveHTTP` in process and in a worker process, and `REINS_TOKEN` taken out of the environment; `policies` needing `options.worker`, and served as the remote worker's. Against fake servers: answers outside the protocol as `TransportError`, a 400 `unsupported_version` as a protocol error with its data, codes kept in chunked bodies, `Retry-After`, path encoding, `close` and aborted calls closing their requests. |
| `http-faults.test.ts` | `connectHTTP` and the remote worker against raw-socket servers that misbehave: bodies cut off in the middle, chunked bodies and event streams that never end (also a refusal whose body never ends), wrong content types, oversized lines and events; redirects never followed and never sent the token; 401, 410 and 5xx answers, a huge or malformed `Retry-After` (one longer than the request timeout is not waited for), a token the server echoes redacted in errors, and the token absent from `util.inspect` of the client and its open streams; aborted calls with no request or socket left; event streams resumed with `Last-Event-ID` that lose and repeat no durable event and refuse a skipped sequence number or another run's event; leases renewed under slow handlers, renewals at most every 100 ms whatever `expires_in_ms` says and bounded by the lease when they get no answer, late replies after expiry, a handler that never returns, Unicode results, and a result too large for a body answered with an error reply instead of left to expire; a lease kept through transport failures of its renewal, delta and reply, each sent again after a growing pause, with `durable_leases` in the announcement; while the runtime does not take deltas, at most 64 of at most 1 MiB together wait, the newest arrive in order, the dropping is logged once and the reply arrives; the body of a 2 s lease that arrives 1.5 s after its head still gets its renewal in time (the lease's time counts from its answer), and the handler keeps its lease and replies. |
| `extensions.test.ts` | Revision 1.4, phase 4: every valid fixture of `RunInfo`, `ProvidedController`, `ProvidedModel`, `ArtifactPut`, `ContextValue`, `MediaSource`, `ImageBlock`, `DocumentBlock`, `StructuredRequest`, `ChatRequest` and `ChatOutput` kept through the codec and valid; the media helpers building the fixtures; `structured` absent, null and `false` kept apart; the `RunInfo` accessors; `provideParams` against the `ProvideRequest` fixtures (an empty capability list kept, empty kinds dropped, nothing to change refused); `client.provision()`; `client.provide` against a fake runtime (request, answer, an item refused before sending, a reply without `provides`, a refusal); a served context builder (bounds, options, the read-only workspace; args refused with their path, a value that does not validate is `internal` with `/value/...`) and observer (`dropped`, an empty batch refused, a failing observer); `artifactPut` for each kind and every refusal; the lease steps against `protocol/fixtures/http/artifact_read` and `artifact_put`; `retryAfterMs` and `isRunOwned` (clamp, bigint, absent, negative, fractional, other errors, the wire form). |
| `script-helpers.test.ts` | `ctx.runInfo` (not journaled) and `DecideCall.runInfo` from the fixture, `ctx.structured` against `echo-structured.jsonl` and the digest of case 19 of `args-digests.json`, `no_structured_output`, `false` and `0` as values, every `bad_arguments`; `ctx.ask` and trials replaying `echo-trial-ask.jsonl` with cases 20 to 24 (an explicit discard, and the discard at `asyncDispose` with run information that lists `workspace.discard`), an ask without fields (case 21); trials that discard their fork at their end when the run has `workspace.discard`, keep it without run information or the tool, are not discarded when selected or discarded by the script, ignore a failed discard, follow the journal while replaying, and discard nothing when suspended; `trial.discard()`. |
| `worker-platform.test.ts` | WIN-BINDINGS with the platform injected: on `win32` `installStopHandlers` listens to SIGBREAK besides SIGINT and SIGTERM, stops once and removes its listeners; elsewhere no SIGBREAK; a real SIGINT; `childStdio` keeps a child's output off standard output. |
| `conformance.test.ts` | The language-neutral conformance suite (`conformance/scenarios`) through the public API only (`conformance-runner.ts`, `conformance-patterns.ts`), each scenario over its own transport and over HTTP (or recorded as not applicable there, with the scenario's reason); the host's policies are served over HTTP by its remote worker (announced twice, revision 1.4), the principal `tenant` sees only its own runs, and a policy rule with `block` waits for the runtime's cancel or the query's deadline; with `REINS_CONFORMANCE_RESULTS` set it writes `typescript.json` for `conformance/MATRIX.md`. |

## Gaps

What the protocol and the runtime lack for the bindings is recorded in
[`docs/missing-primitives.md`](https://github.com/aryehlev/reins/blob/main/docs/missing-primitives.md), section "Step 6": G1 (the store is a process
setting) applies as it does to Go. G2 (what a host serves is fixed by its `hello`), G3 (capabilities per
connection), P1 (workers cannot read or create artifacts), P8 (no served context builders, verifiers or observers)
and entries 1 and 2 of step 4 (a decide request carries neither the run's tool specifications nor its
`verify.require`) applied until phase 4 of step 8 (below; served verifiers are still not part of the protocol); S1 (no
structured model call before revision 1.4: `ctx.ask`) and S2 (an output cannot hold the diff) are the conventions above. G7 does not apply: a script that awaits something
other than its context fails the decision. G5 (the specification's example `args_hash`) was resolved in step 6:
`json.test.ts` checks the digest of every hashed fixture. G4 (a decide request carries no deadline), G8 (the
journal format is specified only by `core/src/script.rs`) and H2 (a lease does not survive a restart of the
runtime) were resolved by protocol revision 1.4: the capability `deadline`
([above](#serving-controllers-tools-models-and-policies)), section 6.8 ([Script controllers](#script-controllers))
and the worker capability `durable_leases` ([Over HTTP](#over-http)). Step 8 also closed P3 (`parseVerifiedDiff`,
`client.verifiedDiff`: the binding applies a verified diff itself) and the worker side of H1 (policies served by
workers and remote workers, `workerPolicy`; [Workers](#workers)), and phase 3 gave scripts child runs (`spawn`,
`join`) and MCP tools that ask for input (`mcpCall`; [Script controllers](#script-controllers)). Phase 4 (revision
1.4) closes P1 (artifacts created and read during a call, by host tools, workers and remote workers), P8 (served
context builders and observers), S1 (`ctx.structured`, structured output and media blocks), G2 (`provide`,
`deferred`, `serve`), G3 (`controllerCapabilities`) and entries 1 and 2 of step 4 (`runInfo`) for this binding,
with the trial discard of P7 and `retryAfterMs` (P6); `extensions-runtime.test.ts` runs each against the runtime.
