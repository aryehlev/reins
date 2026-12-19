# reins-core

The Reins engine as a Rust library. It implements the runtime side of the protocol in
[`protocol/README.md`](../protocol/README.md) for runs that execute in-process: the host API of section 8, the
run semantics of section 10, and the extension points through which an application supplies controllers,
models, tools, policies, context, workspaces, a store and observers.

The crate does no I/O of its own. Store, workspaces and adapters are traits; the implementations it ships are
in memory (`MemoryStore`, `MemoryWorkspace`) or scripted (`ScriptedProvider`, `ScriptedTool`,
`ScriptedController`), which is enough to run, suspend, resume and test harnesses deterministically. The SQLite
store (`reins-sqlite`), directory workspaces and real file and exec tools (`reins-tools`), live model adapters
(`reins-models`) and the runtime process are separate crates that plug into the traits below.

It is re-exported by the facade crate as `reins::core` (default feature `core`).

## A short example

```rust
use std::sync::Arc;
use reins_core::agent::{Agent, AgentConfig, AgentPolicy, Task};
use reins_core::model::ScriptedProvider;
use reins_core::reference::OnePass;
use serde_json::json;

let agent = Agent::new(AgentConfig {
    controller: Arc::new(OnePass),
    models: [("coder".to_owned(), Arc::new(ScriptedProvider::new().respond_value("coder", json!({"patch": "..."}))) as _)].into(),
    max_steps: Some(24),
    ..AgentConfig::default()
})?;
let run = agent.start(Task::new("Return an empty string if the input is empty.")).await?;
let result = run.result().await?; // returns when the run ends or waits for the host
println!("{:?} {:?}", result.status, result.output);
```

The same through the full host API:

```rust
let engine = Engine::builder()
    .store(Arc::new(MemoryStore::new()))
    .controller("repair", Arc::new(Repair))
    .tool(Arc::new(check_patch))
    .model_provider("scripted", Arc::new(provider))
    .build()?;
let started = engine.start(StartParams { task, config, run: None }).await?;
let result = engine.result(&started.run, Some(30_000)).await?;
for pending in &result.pending {
    engine.resolve(&started.run, pending.id(), ResolveResponse::Approval(ApprovalResponse::allow())).await?;
}
```

`core/tests/week1.rs`, `core/tests/approvals.rs` and `core/tests/agent.rs` are complete, runnable versions.

## Two ways to write a harness

* **Compose a loop.** `Agent::new(AgentConfig { controller, models, context, tools, verify, policy, grants,
  max_steps, store, .. })` builds an `Engine` and a `RunConfig`; `agent.start(Task { goal, input, workspace })`
  returns a `Run` handle with `id`, `events`, `subscribe`, `pending`, `resolve`, `signal`, `cancel` and
  `result`. `models` binds each role to its own provider; `providers` plus `bindings` bind roles to shared
  providers with a model name, options and `fallback`; `context_settings` passes the limits of
  `config.context`. The agent adds no behaviour: everything goes through the engine, which `agent.engine()`
  exposes. `agent.shutdown().await` shuts that engine down (see the host API below), also while `Run`
  handles are held.
* **Write the loop.** Implement `Controller` (one async `decide` function from `DecideCall` to `Decision`), use
  `FnController` for a closure, or write straight-line async code with `script::controller`:

  ```rust
  let repair = script::controller(|ctx: ScriptContext| async move {
      let proposal = ctx.model("coder", json!({"task": ctx.task()["task"]})).await?;
      let report = ctx.tool("check_patch", json!({"patch": proposal["patch"]})).await?;
      if report.value["passed"] == true {
          return ctx.success(json!({"patch": proposal["patch"]}));
      }
      ctx.blocked("check_patch failed", json!({"failure": report.value["failure"]}))
  });
  ```

  A script runs by **deterministic journal replay** over the ordinary decide contract. The controller state
  holds a journal of completed actions and their outcomes; every decide call re-runs the script from the start,
  answers each `ctx` call that has a journal entry from the journal, and turns the first call without one into
  the decision's action. The determinism rule: a script must ask for the same actions, in the same order, with
  the same arguments, given the same outcomes, and must await nothing but `ctx` calls. Each entry records the
  action's type, name and argument hash, so a script that breaks the rule fails the run with
  `controller_failed` instead of continuing from a wrong position. The cost is O(n²) in-memory script work over
  n steps; no effect is ever repeated. The journal is bounded (1 MiB of JSON by default,
  `with_journal_limit` to change it). Scripts negotiate `emit`, `input`, `checkpoint` and `workspaces`; they do
  not negotiate `signal`, `verify` or `children`.

Native controllers get no shortcut: their decisions are checked against the negotiated capabilities and the
decide-reply schema exactly as a worker's reply would be.

## The extension traits

All are `Send + Sync` and object-safe (`async-trait`); every one can be replaced.

| Trait | Role | In this crate |
|---|---|---|
| `Controller` | `decide(DecideCall) -> Decision`; `decide_within(DecideCall, deadline_ms, CancelToken)`, which the engine calls with the time it waits for the reply when the run negotiated `deadline` (default: `decide`; `DecideCall::to_request_within` gives the wire request with `deadline_ms`); `capabilities()` (default: base set). A `ControllerFactory` builds one from `config.controller.options` (`EngineBuilder::controller_factory`); when it refuses them, `start` fails with `validation_failed` (stage `config`) carrying the factory's error as `data.cause` and its JSON pointer, made relative to the params of `start`, as `data.path` (`/max_repairs` becomes `/config/controller/options/max_repairs`) | `FnController`, `ScriptedController`, `script::ScriptController`, `reference::{OnePass, Repair}` |
| `ModelProvider` | `call(ModelCall, DeltaSink, CancelToken) -> ModelOutput { value, usage }` | `ScriptedProvider` |
| `Tool` | `spec()`, `paths(args)`, `patch(args)`, `invoke(ToolCall, ProgressSink, CancelToken) -> ToolOutput { value, evidence }`, `reconcile(ToolCall)` (default `Unknown`), asked after a restart and also when `invoke` of a tool that is not idempotent reports `unknown_outcome`; `reconcile_within(ToolCall, CancelToken)` is what the engine calls, with a token cancelled when it stops waiting (its reason `DeadlineExceeded` at the tool deadline), for a tool that hands the reconciliation to another party and must tell it why (default: `reconcile`). `ToolCall.base_hashes` carries the content hashes the call was authorized against; a patch tool applies on those, not on whatever the files hold by then | `ScriptedTool`, `FnTool` |
| `Policy` | `decide(PolicyQuery) -> PolicyDecision` for `{"kind": "host"}` policies; `decide_within(PolicyQuery, deadline_ms, CancelToken)` is what the engine calls, with the time it waits and a token cancelled with the run (default: `decide`); static rules are evaluated by the engine (`policy::evaluate`) | `FnPolicy` |
| `ContextBuilder` | `assemble(ContextRequest) -> AssembledContext`; invoked before every model attempt when `config.context` is present, with every open workspace of the run. `context` without `builder` uses the one registered as `default`, which is `WorkspaceFiles` unless the application registers another. `WorkspaceFiles` keeps a canonical chat request (section 7.7) canonical by appending the files to `system` (`context::files_section`); other arguments get them in `context` | `WorkspaceFiles` |
| `Workspace`, `WorkspaceProvider` | revisions, read, list, hash, write, `apply_diff` with base hashes, revert, diff, fork | `MemoryWorkspace`, `MemoryWorkspaces` |
| `Store` | atomic commits with compare-and-swap, ordered events, effect records, artifacts, ownership lease; `head` (version, last `seq`, status, lease) for cheap polling and `active_runs` for `recover_all`, both with defaults over `load` | `MemoryStore`, `testing::FaultyStore`; `testing::store_suite` checks any implementation against every behaviour `MemoryStore` guarantees |
| `Observer` | receives every event after redaction | `FnObserver` |
| `Clock`, `IdSource` | time and identifiers (default `RandomIds`; `start` draws again if a drawn run ID exists) | `SystemClock`, `ManualClock`, `SeqIds`, `RandomIds` |
| `Extensions` | per-run resolver: `open` (accepts `config.workers`), `controller` (kinds `host` and `worker`, or a built-in name nothing registers), `tool`, `model_provider`, `policy`, `context_builder`, `close`. Asked when a run starts and again when an engine recovers it; what it serves is used for that run only, before anything registered statically is consulted | `StaticOnly` (serves nothing) |

Model calls receive only the complete output on the controller side; deltas become ephemeral `model.delta`
events for the host. A model role may name `fallback` bindings: on `model_failed` or `deadline_exceeded` the
engine tries the next one, as a new call under the same effect ID.

Tools are validated against their `input_schema` before execution and their `output_schema` after. Validity
is always decided exactly; for a schema whose error report could take exponential time (branches that lead to the
same subschemas at every level, `reins_protocol::schema::check_cost`), a value that fails it is refused with one
issue about the whole value instead of the path of the failure, so a model cannot stall the engine with a wrong
argument. The engine, not the tool, binds evidence to the call, the effect, the workspace and the revision the
call's handle carried.

## The host API

`Engine` has one async method per operation of section 8: `start`, `events`, `subscribe`, `signal`, `resolve`,
`cancel`, `resume`, `result` and `artifact`, plus `pending`, `recover_all` and `shutdown`. Parameters, results
and events are the types of `reins-protocol`; errors are its structured error objects (`reins_core::Error`
wraps an `ErrorObject`).

* `events(run, after, limit, wait_ms)` reads durable events, waiting up to `wait_ms` for a first one unless the
  run is in a final state (then it answers at once); `subscribe(run, after)` replays them and then
  follows the run live, including ephemeral `model.delta` and `tool.progress` events, which are coalesced for
  slow subscribers and dropped once stale.
* `result(run, wait_ms)` waits (in real time) until the run leaves `running`, then returns the final or partial
  result with diff references, bound evidence, usage and pending requests.
* `resolve` follows the outcome table of section 8.7: `already_resolved` for a repeated equal response,
  `request_not_pending` with `data.state` for stale ones, and binding verification for approvals.
* `resolve` and `signal` recover a stored run implicitly; `cancel` works on a stored run without recovering it.
* `shutdown(&self)` stops the engine's tasks and gives up the leases of its runs at once, as a clean process
  exit would; it works on an engine shared behind an `Arc` (`Agent::shutdown` calls it). Afterwards the engine
  starts, resumes and changes no run (`internal`, "the engine has shut down") instead of taking a lease again;
  reads of the store still work, and a second call does nothing more.

Engine-wide settings: `isolation(&[..])` lists the isolation levels the application can provide to tools
(default `none`); `lease_ms` sets the ownership lease (default 60 s); `watch_ms` sets how often (in real time)
an engine executing a run checks the store for a change another engine made, such as a cancellation (default
250 ms); `extensions` installs a resolver; `tap` sees every message the engine produces (`wire::SchemaCheck`
validates them against the embedded schemas, which the tests use).

Waiting readers (`result`, `events` with `wait_ms`, subscriptions of runs this engine does not execute) poll
the store's `head` only, backing off from 20 ms to 250 ms; a run nobody watches leaves nothing behind in the
engine.

## The durability model

A run lives in the `Store`; the engine keeps only a cache. The run record (task, configuration, negotiated
capabilities, status, controller state and revision, the current phase, usage, counters, workspaces, denials,
evidence ledger, queued signals, requests and the final result) is one serialisable JSON document, replaced
by each commit under a compare-and-swap on its version. Each commit also appends events (contiguous `seq`),
writes effect records (at most one result per effect ID) and stores artifacts, atomically. The engine commits
at the boundaries of section 10.3:

1. the accepted decision together with the intent of its action (`step.decided` and what goes with it);
2. the started mark of a tool call (`tool.started`), before the tool is invoked;
3. the result together with the next event;
4. every change a host operation makes (a resolution, a signal, a cancellation).

Recovery (`resume`, or implicitly `resolve`/`signal`, or `recover_all`) takes the ownership lease, reloads the
record, reopens the workspaces, appends `run.resumed` and continues from the recorded phase: a decision without
a result is asked again with the same request; a model call without a result is called again; a tool call
without a started mark is executed; an idempotent tool with a started mark is executed again under the same
effect ID; a non-idempotent one is **reconciled** (`applied` records its result without executing,
`not_applied` executes it, `unknown` reports `unknown_outcome` to the controller). A call of a non-idempotent
tool that itself reports `unknown_outcome` (the process serving it exited, its lease expired) is reconciled at
once, within what is left of its deadline: `applied` records the result, `not_applied` fails the call with a
retryable `tool_failed` and does not execute it again, `unknown` fails it with `unknown_outcome` whose message
and `data.cause` are the tool's (revision 1.4). The lease is held while a
run is `running` and released when it waits or ends, so at most one live engine executes a run; another engine
gets `conflict` until the lease expires.

The tests prove this with `testing::FaultyStore`, which fails or "crashes" (the write happens, the caller
never learns) at every persistence boundary of a run in turn; a fresh engine then finishes the run with the
same result, and the non-idempotent tool runs exactly once.

A store that reports `unavailable` does not stall a run. The engine retries the commit in place a few times,
reloading the record to find out whether a commit it never heard back from was applied; if the store stays
unavailable it drops its cache of the run and recovers it in the background, with growing pauses (up to 5 s),
for as long as the engine lives. A commit another engine got in first is reported as `conflict` with
`data.reason = "run_owned"`; host operations retry such a race a few times before reporting it.

An engine executing a run also checks the store's `head` every `watch_ms`: a version it did not write, or an
unexpired lease of another owner, means another engine has changed the run (a cancellation, a takeover), so
it drops its cache and cancels the call in flight instead of finishing it. A model or tool call that is
cancelled, or whose deadline passes, is told to stop through its `CancelToken` and has one second of real time
to wind down before its task is aborted; whatever it returns is discarded (section 10.7). The token tells the
call why: `CancelToken::reason()` is `StopReason::Cancelled` or `StopReason::DeadlineExceeded`, set before the
call is dropped; the first reason wins and a child token sees its parent's.

## Limits on values and results (revision 1.4)

Free-form values nest at most 100 levels (`reins_protocol::depth::MAX_VALUE_DEPTH`), controller `state` 112, so
every message derived from them stays within the codec's 128. Deeper values are refused where they enter:
`start`, `signal` and `resolve` with `invalid_message` (`data.reason` `too_deep`, `data.limit`, `data.path` into
the params); a decision (its `state`, `args`, `output`, the `schema` of an `input` action, the `data` of a `fail` error and of `emit` items) with `controller_failed` whose `data.cause` is that `invalid_message`; a tool or model
value or evidence `data` with `validation_failed` (stage `output`); error `data` of a tool or model with its own
code, the error without its `data` as `data.cause`. A stream delta deeper than 100 levels is dropped: deltas are progress
for the host only, and the call goes on.

`EngineBuilder::result_limits(ResultLimits)` sets the bounds that keep a result, the `run.completed` event and
every page of `events` within one message; values are clamped into their bounds (`Engine::result_limits`
returns what applies):

| Setting | Default | Bounds | Effect |
|---|---|---|---|
| `evidence_item_bytes` | 262 144 | 1 024 ..= 1 048 576 | a larger evidence item fails the call: `validation_failed`, `data.reason` `evidence_limit` |
| `revision_evidence_bytes` | 4 194 304 | 65 536 ..= 8 388 608 | the same when the evidence bound to one revision would exceed it |
| `diff_files_bytes` | 262 144 | 0 ..= 1 048 576 | a longer `DiffRef.files` is omitted; the diff artifact lists the files |
| `result_bytes` | 16 711 680 | 1 048 576 ..= 16 711 680 | an accepted `finish` whose `run.completed` (plus 4 096 bytes) would be larger fails the run with `controller_failed`, `data.reason` `result_too_large`; so does a `fail` action or a controller's error reply whose `run.failed` or failed result would be larger, with the controller's error, without its `data` and with at most 4 096 bytes of its message, as `data.cause`; a page of `events` holds fewer events than `limit` rather than exceed it, and at least one |

Each refusal carries `data.limit`, `data.bound` (the setting) and `data.size` where it applies.

Panics in extensions are contained. A controller, model, tool, policy, context builder or workspace that
panics fails the run with `internal` (a tool call is reported to the controller as a failed call, as section
7.6 asks); an observer or tap that panics is ignored; a panic in the engine's own step fails the run or, if the
failure cannot be committed, drops the cache so that recovery takes over. No lock or lease is left held.

Clocks: semantic deadlines (request expiry, call deadlines, `max_elapsed_ms`, leases) use the engine's
`Clock`, so tests drive them with `ManualClock`; host waits (`result` and `events` with `wait_ms`) use real
time.

## What is not implemented

* Child runs (section 10.11, capability `children`) and `max_concurrency`. The engine does not offer
  `children`, so `spawn` and `join` are rejected with `unsupported_action`. The record, the phases and the
  identifiers are laid out so that child runs can be added without changing them.
* Controllers of kind `host` or `worker`, and `config.workers`, without a resolver: `start` rejects them with
  `validation_failed`. The runtime process is expected to install an `Extensions` resolver that serves them
  from its host connection and its worker processes; the crate ships none.
* Durable stores and real workspaces, model adapters and tools: they are other crates (`reins-sqlite`,
  `reins-tools`, `reins-models`) behind the traits above.
* The run record is one document rewritten by every commit. `reins-sqlite` answers `head` and `active_runs`
  from columns of their own, and measured whether to keep the fields that never change after `start` apart
  from the others; it does not, because the bytes saved cost no measurable time (its README has the numbers).
* A non-idempotent tool that panics is reported as `tool_failed`, not reconciled: the engine cannot tell
  whether the panic happened before or after the effect.
* `max_elapsed_ms` counts from the run's start in the engine's clock; time spent while no engine was alive
  counts too, but an engine that restarts does not know how long a call in flight had already run.
* Drop without `shutdown` leaves the lease of a `running` run to expire; `shutdown` releases it at once. (A run
  that waits for the host holds no lease.)
* A tool that ignores its `CancelToken` can still complete an effect during the one-second grace period
  after a cancellation; its result is discarded, but the effect is not undone. In-process tools should
  observe the token, as out-of-process ones are expected to honour a `cancel` notification.

## Tests

`cargo test -p reins-core` runs, besides the unit tests of each module:

| File | What it proves |
|---|---|
| `tests/week1.rs` | A host starts a task and receives a structured result through the host API alone. |
| `tests/conformance.rs` | The engine reproduces the recorded exchanges of `protocol/fixtures/exchanges/` request for request and reply for reply, and every message it produces validates against the schemas. |
| `tests/approvals.rs` | Durable approvals resolved by a new engine, denials and repeated denials, duplicate and stale answers, invalidation when bound files change, expiry. |
| `tests/recovery.rs` | Failure and crash at every persistence boundary; reconciliation `applied`, `not_applied`, `unknown`, after a restart and during a call that reports `unknown_outcome`; re-execution of idempotent tools; leases. |
| `tests/deadlines.rs` | Stop reasons on call tokens (a deadline, a run cancel), the time a host policy is given, `deadline_ms` in decide requests with and without the capability. |
| `tests/nesting.rs` | Values 101 levels deep (state 113) refused where they enter, with their path, 100 accepted, and every message derived from a run full of 100-level values within the codec's 128 levels. |
| `tests/results.rs` | Evidence bounds per item and per revision, a long file list left out of the diff reference, a `finish` too large for one message, the gate before the size check, pages of `events` cut by size, the limits clamped. |
| `tests/control.rs` | Cancellation during a model stream and a tool call, late results, every budget limit, signals, the verification gate, capability gating, model fallback, values over 64 KiB as artifact references. |
| `tests/script.rs` | A script controller decides exactly like the hand-written `repair` controller, and survives a new engine. |
| `tests/agent.rs` | The `Agent` layer through `Run` handles only; `Agent::shutdown` with handles held gives a `running` run's lease up at once (a second agent resumes it without the clock moving) and refuses to start or take back runs afterwards; a `start` in progress at the shutdown leaves its run in the store without a lease (the host is told) for another agent to resume. |
| `tests/store_suite.rs` | `MemoryStore` (and `FaultyStore` without a fault) passes the store conformance suite `testing::store_suite`, on one thread and on several, and the suite fails a store that ignores leases. |
| `tests/crash_matrix.rs` | A failure and a crash at every store write of one run with a model call, a deferred patch, a reconciled tool, evidence and a rejected then accepted `finish`, each finished by a fresh engine with the same result; the cases `unknown_in_call` and `result_too_large`; for every case and fault, the effect records equal what the events show and the events pass the audit rule of section 10.3. |
| `tests/races.rs` | Resolve against cancel, host operations through an engine that does not own the run, two engines resuming one run, a decision from an engine that lost the run, a cancel by another engine during a call. |
| `tests/adversarial.rs` | Extensions that panic (controllers, tools, providers, builders, policies, reconciliation), a decision after a cancel, actions outside the capabilities or tool list, arguments that fail a tool schema whose error report would be exponential (refused at once), scripts that break the replay rule. |
| `tests/streams.rs` | A cursor carried across an engine restart, a slow subscriber, a subscription on an engine that does not execute the run, an elapsed budget that runs out mid-stream. |
| `tests/permissions.rs` | Automatic, deferring and denying hosts; the permission order; a host policy that never answers; isolation; approval bindings; an input request that expires while no engine runs. |
| `tests/gate.rs` | The verification gate against evidence that should not count. |
| `tests/resilience.rs` | A store that is unavailable for one commit or for a while, panicking workspaces, observers and taps, a cancellation by another engine during a call, a restarted process drawing run IDs, readers that back off. |
| `tests/extensions.rs` | Controllers built from their options (a factory's refusal keeps its `data.path`, relative to the run configuration, and its error as `data.cause`), a resolver serving a worker controller, workers, tools, providers and policies at start and at recovery, the default context builder, every workspace for a builder, a patch readable by its policy and applied only on the authorized content, agent bindings with fallback. |
