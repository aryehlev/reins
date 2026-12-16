# Reins for TypeScript

`reins` is the TypeScript binding of Reins. It starts a `reins-runtime` process and speaks the Reins protocol
([`protocol/README.md`](../../protocol/README.md), version 1) with it over standard input and output. It has no
runtime dependencies: Node.js 22.18 or later (which runs TypeScript sources directly), ESM only. The package ships
JavaScript and declarations built with `tsc` (`npm run build` writes `dist/`).

| Import | What it holds |
|---|---|
| `reins` | The connection (`Client.connect`, `Client.attach`), every host operation, typed messages and events, errors, served controllers, tools, models and policies, the script controller (`script`), and the composition layer (`Agent`, `ToolSet`, loops, stores). |
| `reins/tools` | Names of the runtime's built-in tools, the sets `readOnly()` and `editing()`, and `combine` for built-in, host and worker tools; `grants(set)`. |
| `reins/coding` | The built-in coding controllers: `repair` (`coding.repair`), `review` (`coding.review`), their options, `requireEvidence` for the verification gate, and `repoContext` (`coding.repo`). |
| `reins/worker` | `serve`: a worker process the runtime starts, serving controllers, tools and models. |

## Finding the runtime

`Client.connect` starts `options.runtime`; when it is absent, the path in `REINS_RUNTIME`; otherwise
`reins-runtime` from `PATH` (`findRuntime`). Build it from this repository with `cargo build -p reins-runtime` (the
binary is `target/debug/reins-runtime`). The runtime's flags are options: `store` (`--store memory` or
`sqlite:PATH`), `stateDir`, `settings`, `recover`, `leaseMs`, `runtimeLog` (`--log`), and the allowlists
`allowEndpoint`, `allowEndpointKey` (`{NAME: URL}`), `allowKeyEnv` and `allowEnvFrom`; `args` adds anything else
(see [`runtime/README.md`](../../runtime/README.md)). `options.stderr` receives what the runtime writes on standard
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

## Errors

A failed operation rejects with a `ReinsError` (`code`, `message`, `retryable`, `data`, as the runtime sent them).
`Code` holds the 28 registry codes (`Code.NotFound` is `"not_found"`), `CODES` lists them, `isCode(error, code)`
tests one, and `isApplicationCode` accepts `x_...` codes. A connection that ended rejects with a `ClosedError`; an
aborted wait with the signal's reason (an `AbortError` or `TimeoutError`). Arguments the binding refuses before
sending are a `TypeError`. The composition layer (`Agent`, `reins/coding`) refuses a configuration that does not fit
together with a `ReinsError` whose code is `validation_failed`, as the Go and Python bindings do. A reply from the
runtime without `v` fails its call with `invalid_message` (`data.path` `/v`, a missing member), one framed with
another integer version with `unsupported_version` (`data.received`, `data.supported`).

## Serving controllers, tools, models and policies

What a host serves is fixed by its `hello` and named in `ClientOptions`:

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

Every request runs at once, concurrently with the others, with `call.signal`: it aborts when the runtime sends
`cancel` (the reply is then never sent), when the request's deadline passes (the reply is `deadline_exceeded`;
`call.deadline` is a `Date.now()` time; a handler that ignores its signal replies when it returns, and the runtime
discards that late reply), or when the connection ends. A deadline further away than a timer can wait (2^31 − 1
ms, about 25 days; `deadline_ms` may be up to 2^53 − 1) is waited for in steps, never cut short; `wait` with such a
`timeoutMs` does the same. `progress` and `delta` stream until the reply. Every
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

**Capabilities** are negotiated per connection. Without `options.capabilities` the binding offers every capability
of version 1 narrowed by the served controllers: a controller that declares `capabilities` (a script declares
`SCRIPT_CAPABILITIES`: no `signal`, `verify`, `budget` or `children`) removes what it does not handle, so a signal
to a script's run fails with `unsupported_capability` instead of reaching a script that would drop it.
`options.capabilities` sets the offer exactly.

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
`workspace.trial(patch)`, `emit(name, data)`, `input(prompt)`, `checkpoint(label)`, and the outcomes
`success(output, {workspace})`, `successIn(workspace, output)`, `blocked(reason, data)` and `fail(error)`. A tool
outcome (`ToolOutcome`) has `value` and the bound `evidence`; it is written as its value.

A script runs again from the start at each decision; the outcomes of its earlier actions come from a journal in
the controller state. The journal format is exactly that of `core/src/script.rs` and the Go binding:
`{"journal": [...], "pending": {...}}`, each entry the controller event as it arrived plus `"args":
"sha256:<hex>"` of the RFC 8785 form of the arguments, with the same determinism checks, the same error messages
and the same 1 MiB default bound, measured as `serde_json` writes the state (`script(fn, {journalLimit})`). A state
written by Rust, Go, Python or TypeScript is continued by any of them (`test/journal.test.ts` runs the Rust, Go and
Python helpers).

A script must be deterministic and await only its context: no clock, random numbers, files or network. A context
call takes its step when it is first awaited (or `then` is called on it), as a Rust future or a Python coroutine
does and as a Go call does when it is made: an action the script creates but never awaits takes no step, and
actions take their steps in the order they are awaited. The decision is taken once the script has settled or waits only on its first new action; a script that
awaits anything else fails the decision with `internal` ("the script awaited something other than its context;
scripts may only await ctx calls").
A `ReinsError` that escapes the script ends the run with `blocked` (`data.cause` holds it); any other thrown
value fails the decision with `internal`. A failed action rejects its promise with a `ReinsError`, which the
script may catch.

Where the plan's sketch has no meaning on the wire, the binding says what it does instead:

* `ctx.model("editor").propose_patch(fields)` is `ctx.ask("editor", "propose_patch", fields)`: a canonical chat
  request with one user message (the RFC 8785 JSON of the fields) and one offered tool named `propose_patch`; its
  answer is the arguments of the model's call of that tool (a string is parsed as JSON), and a model that calls no
  such tool fails with `validation_failed`. The protocol has no structured model call. The request is identical
  to the Python binding's.
* `async with ctx.workspace.trial(patch) as trial` is `const trial = await ctx.workspace.trial(patch)`: it forks
  the run's workspace (`workspace.fork`) and applies the patch (`workspace.apply_patch`, with the text of a diff
  or `{patch}`). The fork is never discarded: the runtime cannot discard a workspace (P7 in
  [`docs/missing-primitives.md`](../../docs/missing-primitives.md)). `Trial` has a no-op `Symbol.asyncDispose`, so
  `await using` works where the runtime supports it (Node 22 does not).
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
* What a host serves is fixed by its `hello`. An agent given an existing `client` checks that it serves the
  configuration's controllers, tools, models and policies (`client.serves(kind, name)`), and refuses otherwise.
* An agent whose loop is a script refuses a connection that negotiated a capability the script does not handle
  (an explicit `runtime.capabilities`).
* The context builder, the verifier and the observer of the plan are the runtime's: a host can choose
  `coding.repoContext()` and a verification gate, but cannot serve its own (P8).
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
resolves instead of exiting. Workers serve no policies (only hosts do).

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
| `client.test.ts`, `wire.test.ts` | Every host operation against the runtime; aborted waits never cancel a run; `wait` near its deadline; unknown events and members kept; artifacts checked against their descriptor (base64 text); subscriptions ended by either side; surrogates, long lines and fatal lines against a fake runtime. |
| `served.test.ts` | A script with host tools, models and a policy against the runtime; capability narrowing; cancellation of a tool call in flight; handlers that throw, block, ignore deadlines, return what cannot be encoded; duplicate IDs; deadlines beyond the longest timer (2^31 ms up to 2^53 − 1 ms) kept, and chained timers that fire at their time. |
| `script.test.ts`, `journal.test.ts` | The script controller; Rust, Go, Python and TypeScript deciding the same requests and continuing each other's journals (an action created but awaited later, or never, takes its step when awaited, as in Rust and Python), the recorded exchanges, edge cases, the journal bound to the byte, journals in another member order, strings that differ only in normalization, and reordered effects (the same determinism error in every language). |
| `agent.test.ts` | The composed configuration of the plan's sketch (validated against the schema), composition errors (`validation_failed`), agents with served models, tools and policies, host-chosen run IDs, the capability check, a given client, two agents on one SQLite store. |
| `worker.test.ts` | The worker loop of section 13, the worker process (standard output protected, exit at the end of its input), and a worker the runtime starts for a run. |
| `adversarial.test.ts` | Every operation abandoned through an aborted signal and through `AbortSignal.timeout`, with no listener or pending call left; `close` with calls, handlers and subscriptions in flight; 2000 concurrent calls and 500 concurrent invokes matched by ID; a slow reader with bounded memory that loses no durable event (by count, by bytes, ephemeral bytes, an aborted wait or `close` while it subscribes again, the end of the connection), and against the runtime's log; thrown values without a string form; results and decisions that would not validate; every registry code from a handler; the runtime killed under a subscription, a streamed model and a wait; a worker process (`test/workers/adversarial-worker.ts`) given malformed lines, invalid UTF-8, lone surrogates, exact Unicode, 16 MiB values and deltas, thrown values without a string form, and a handler that ignores its deadline, a cancel and the end of its input. |
| `process.test.ts` | The runtime killed (SIGKILL, SIGTERM) in the middle of calls; resume by another process after a close and after a kill; many runs on one runtime, closed while calls wait. |
| `package.test.ts` | `dist/` built with `tsc`, imported through `node_modules` by name and subpath, type-checked by a consumer, and a worker written against it. |
| `mixed.test.ts` | Workers of two languages in one run: a TypeScript controller worker (`test/workers/mixed-controller-worker.ts`) whose run uses a Python tool worker (`bindings/python/tests/workers/text_tool_worker.py`, with `PYTHONPATH` in its `env`) and the built-in workspace tools, both started by the runtime from `config.workers`; skipped, saying why, without a `python3` of 3.10 or later. `test/workers/text-tool-worker.ts` is the TypeScript tool worker of the Python mixed-language test. |
| `exit.test.ts` | The exit test of weeks 6-8 on one runtime and one connection: `coding.repair` fixes a failing unit test with the built-in replay provider and the built-in `check`; `coding.review` reviews that diff; a migration harness written as a script ports a shell script to a JavaScript module with a served editor and small host `capture` and `parity` tools; then `coding.repair` again with a provider served by the test, and with a host `unit` tool instead of the built-in `check`, the loop's configuration otherwise unchanged and the same outcome asserted. |
| `conformance.test.ts` | The language-neutral conformance suite (`conformance/scenarios`) through the public API only (`conformance-runner.ts`, `conformance-patterns.ts`); with `REINS_CONFORMANCE_RESULTS` set it writes `typescript.json` for `conformance/MATRIX.md`. |

## Gaps

What the protocol and the runtime lack for the bindings is recorded in
[`docs/missing-primitives.md`](../../docs/missing-primitives.md), section "Step 6": G1 (the store is a process
setting), G2 (what a host serves is fixed by its `hello`), G3 (capabilities per connection), G4 (a decide request
carries no deadline), G6 (`unsubscribe` of a finished subscription), G8 (the journal format is specified only by
`core/src/script.rs`), P1 (workers cannot read or create artifacts), P3 (only Rust can apply a verified diff: the
exit test reads the diff's text and applies nothing), P7 (no workspace discard) and P8 (no served context builders,
verifiers or observers) apply as they do to Go, and so do entries 1 and 2 of step 4 (a decide request carries
neither the run's tool specifications nor its `verify.require`: `coding.repair` writes its checks and the gate from
one list and checks that the tools it uses are tools of the run, and a script names its tools itself); S1 (no
structured model call: `ctx.ask`) and S2 (an output cannot hold the diff) are the conventions above. G7 does not apply: a script that awaits something
other than its context fails the decision. G5 (the specification's example `args_hash`) was resolved in step 6:
`json.test.ts` checks the digest of every hashed fixture.
