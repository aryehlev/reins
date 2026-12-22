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
  handles are held. Revision 1.4: `controller_factory` (a `RunControllerFactory`, used in place of
  `controller`) builds the loop per run from its options and what the engine resolved for it, and
  `controller_options` become `config.controller.options`; `agent.start_with(task, StartOptions)` starts one
  run with its own ID (`with_run`), its own controller options (`with_controller_options`, in place of the
  agent's) and evidence names added to the gate (`with_require`, after the agent's, without duplicates; a
  name that is not one fails with `validation_failed` at `/verify/require`); `agent.start_config(task,
  config, run)` starts a configuration of the caller's, refused with `validation_failed` at
  `/config/controller` unless its controller is the agent's own (`{"kind": "builtin", "name": "agent"}`).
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
  `with_journal_limit` to change it). Scripts negotiate `emit`, `input`, `checkpoint`, `workspaces`,
  `children` (`ctx.spawn`, `ctx.join`) and `run_info` (`ctx.run_info()`); they do not negotiate `signal` or
  `verify`. `ctx.structured(role, name, fields, schema)` asks a model role for a structured answer (section
  7.7) and journals it as an ordinary `model` entry. `ScriptController::decide` passes the call's `run_info`
  to the script (`decide_with_run_info` substitutes another, for tests); like the task input it is not journaled.

Native controllers get no shortcut: their decisions are checked against the negotiated capabilities and the
decide-reply schema exactly as a worker's reply would be.

## The extension traits

All are `Send + Sync` and object-safe (`async-trait`); every one can be replaced.

| Trait | Role | In this crate |
|---|---|---|
| `Controller` | `decide(DecideCall) -> Decision`; `decide_within(DecideCall, deadline_ms, CancelToken)`, which the engine calls with the time it waits for the reply when the run negotiated `deadline` (default: `decide`; `DecideCall::to_request_within` gives the wire request with `deadline_ms`); `capabilities()` (default: base set). A `ControllerFactory` builds one from `config.controller.options` (`EngineBuilder::controller_factory`); when it refuses them, `start` fails with `validation_failed` (stage `config`) carrying the factory's error as `data.cause` and its JSON pointer, made relative to the params of `start`, as `data.path` (`/max_repairs` becomes `/config/controller/options/max_repairs`). A `RunControllerFactory` (`EngineBuilder::run_controller_factory`, revision 1.4) is called instead with a `ControllerSetup` (`options`, the run, the run's resolved `tools` in the order of `config.tools`, the chat features of each model role, `verify_require()`), after the run's tools, providers, policy, builder and observers are resolved, at start and at every activation; registering one name as both kinds is refused at `build`. `DecideCall` (now `#[non_exhaustive]`, built with `DecideCall::new`) carries `run_info` when the controller declares `Capability::RunInfo` and `artifacts`, a read-only handle (see below) | `FnController`, `ScriptedController`, `script::ScriptController`, `reference::{OnePass, Repair}` |
| `ModelProvider` | `call(ModelCall, DeltaSink, CancelToken) -> ModelOutput { value, usage }`; `chat_features()` (revision 1.4, default none): the features of section 7.7 it accepts in a canonical chat request (`structured`, `image`, `document`), which the engine checks before the call and reports in `run_info.models` | `ScriptedProvider` (`with_features`) |
| `Tool` | `spec()`, `paths(args)`, `patch(args)`, `invoke(ToolCall, ProgressSink, CancelToken) -> ToolOutput { value, evidence }`, `reconcile(ToolCall)` (default `Unknown`), asked after a restart and also when `invoke` of a tool that is not idempotent reports `unknown_outcome`; `reconcile_within(ToolCall, CancelToken)` is what the engine calls, with a token cancelled when it stops waiting (its reason `DeadlineExceeded` at the tool deadline), for a tool that hands the reconciliation to another party and must tell it why (default: `reconcile`). `ToolCall.base_hashes` carries the content hashes the call was authorized against; a patch tool applies on those, not on whatever the files hold by then. `patch_ref(args)` (revision 1.4) names the diff of a joined child a call applies instead of a text (`workspace.apply_patch` with `diff_ref`): the engine resolves it before the policy is asked (`not_joined`, `unknown_diff`, `not_a_diff`, `too_large`, and `stale_revision` when it overlaps what changed since its base revision), then treats the call as a patch (paths from `patch_paths(text)` or `diff::paths`, `patch_ref` and `base_hashes` on the approval) and gives the text in `ToolCall.patch`. `ToolCall.artifacts` (revision 1.4) is the call's writable artifact handle while the call is in flight (`None` outside an engine and for `reconcile`) | `ScriptedTool`, `FnTool` |
| `Policy` | `decide(PolicyQuery) -> PolicyDecision` for `{"kind": "host"}` policies; `decide_within(PolicyQuery, deadline_ms, CancelToken)` is what the engine calls, with the time it waits and a token cancelled with the run (default: `decide`); static rules are evaluated by the engine (`policy::evaluate`) | `FnPolicy` |
| `ContextBuilder` | `assemble(ContextRequest) -> AssembledContext`; invoked before every model attempt when `config.context` is present, with every open workspace of the run and `deadline_ms`, what remains of the model call's deadline (the role's `model_ms`, or less when `budget.max_elapsed_ms` leaves less; the engine stops waiting for the builder then, and a builder served on the wire gets it as its `deadline_ms`). `context` without `builder` uses the one registered as `default`, which is `WorkspaceFiles` unless the application registers another. `WorkspaceFiles` keeps a canonical chat request (section 7.7) canonical by appending the files to `system` (`context::files_section`); other arguments get them in `context`. What a builder returns is checked before the call (revision 1.4): more than `context_items` candidate items, or arguments that were a chat request and no longer parse as one, fail the call with `model_failed` whose `data.cause` is `validation_failed` (stage `output`, path `/items` with `reason` `too_many`, or `/args`) | `WorkspaceFiles` |
| `Workspace`, `WorkspaceProvider` | revisions, read, list, hash, write, `apply_diff` with base hashes, revert, diff, fork; `list_entries` and `read_at` at a revision (defaults over the current content); `open` from a `RevisionSource` of another run, `discard` (default: refused) and `release_run` (default: keeps everything), revision 1.4; `claim` of the identifier of a run that is being created, for a provider that several processes share (default: claims nothing) | `MemoryWorkspace`, `MemoryWorkspaces`, `DiscardedWorkspace`; `testing::workspace_suite` checks a provider's revisions across runs, sources and listings |
| `Store` | atomic commits with compare-and-swap, ordered events, effect records, artifacts, ownership lease; `head` (version, last `seq`, status, lease) for cheap polling and `active_runs` for `recover_all`, both with defaults over `load`; `final_runs` (default over `runs` and `load`), `delete_run` (default: refused) and `reclaim` (default: nothing to reclaim), revision 1.4 | `MemoryStore`, `testing::FaultyStore`; `testing::store_suite` checks any implementation against every behaviour `MemoryStore` guarantees |
| `Observer` | receives every event after redaction | `FnObserver` |
| `Clock`, `IdSource` | time and identifiers (default `RandomIds`; `start` draws again if a drawn run ID exists) | `SystemClock`, `ManualClock`, `SeqIds`, `RandomIds` |
| `Extensions` | per-run resolver: `open` (accepts `config.workers`), `controller` (kinds `host` and `worker`, or a built-in name nothing registers), `tool`, `model_provider`, `policy`, `worker_policy` (a policy of kind `worker`, revision 1.4; no static fallback), `context_builder`, `observers` (revision 1.4: the run's own observers, each with its name, asked once per activation after the other extensions; they get the run's events only, redacted like the engine's; an error refuses `start` with `validation_failed`, stage `config`, the error as `data.cause`), `close`. Asked when a run starts and again when an engine recovers it; what it serves is used for that run only, before anything registered statically is consulted. It is called on the task of the host operation that needs the run, so it may tell by a task-local value where the operation came from; a run the engine recovers by itself is opened on a task of the engine | `StaticOnly` (serves nothing) |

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
* `start` with an ID that another `start` is at work on waits for it and then answers `run_exists`, or starts the
  run if the first one failed. Between processes this takes a provider that implements
  `WorkspaceProvider::claim`: the ID is claimed right before the run's workspace is opened, once its extensions
  are, and the store is asked again under the claim, so that a late `start` never touches the workspace of a
  run. A claim held elsewhere for longer than the provider waits is a retryable `internal`. A start that fails
  after it opened the workspace releases it (`release_run`), unless the run may have been stored; a workspace
  that cannot be opened for a passing reason is a retryable error and not a `validation_failed`. A host that
  drops `start` leaves nothing open and no run, unless its creation had begun: then the run exists and goes on.
* `resolve` and `signal` recover a stored run implicitly; `cancel` works on a stored run without recovering it.
* `recover_all` recovers several runs at a time. A run that cannot be recovered now is left in the store as it
  is, for a later `resume` or `recover_all`, and holds up no other. A host that drops `resume` or `recover_all`
  while a run is being opened leaves nothing of it open and no lease held. `recover_each` does the same and says
  of every run whether it is active now, or why not.
* `shutdown(&self)` stops the engine's tasks and gives up the leases of its runs, also of those it is just
  recovering or waits to recover, as a clean process exit would; it works on an engine shared behind an `Arc`
  (`Agent::shutdown` calls it). It does not wait for workers or workspaces that are still opening: a `start` that
  waits for them fails and leaves no run. It does wait for tool calls in flight, up to two seconds: another
  engine that recovers the run asks the tool about such a call. The lease of a run whose call goes on after that
  is left to run out, and so are the leases that the store does not take back within a second. A `cancel` that has
  begun is waited for as long, also while it opens the workspace of a stored run for the partial result; one that
  takes longer fails. Afterwards the engine starts, resumes, cancels and changes no run
  (`internal`, "the engine has shut down") instead of taking a lease again; reads of the store still work, and a
  second call does nothing more.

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
gets `conflict` until the lease expires. It is renewed while the workers and workspaces of a recovered run are
opened, and an engine that lost it meanwhile (its process was stopped), or whose run was changed (cancelled, say),
gives the run back and neither drives nor fails it. A tool call confirms the lease before each fork it makes,
because a fork replaces what it finds under its identifier, and the new owner of a run allocates the same ones.
A workspace that processes share asks again right before it replaces anything (`Workspace::fork_confirmed`,
which `DirWorkspaces` implements): the snapshot a fork takes first can outlast the lease. A call that has ended
makes no fork any more.

`Tool::reconcile` is asked once the future of the interrupted call has ended or was dropped, as far as the engine
that asks can tell. An engine that takes the run over because the lease of another one ran out (a process that
stood still, a call that no abort ends) asks although that future may still be at work there. A tool whose work may
go on, in that future or without it (on a blocking thread, in another process, at a server), therefore answers
`not_applied` only when the effect cannot happen any more, and `unknown` while it still can: the engine executes
the call again after `not_applied`.

The tests prove this with `testing::FaultyStore`, which fails or "crashes" (the write happens, the caller
never learns) at every persistence boundary of a run in turn; a fresh engine then finishes the run with the
same result, and the non-idempotent tool runs exactly once.

A store that reports `unavailable` does not stall a run. The engine retries the commit in place a few times,
reloading the record to find out whether a commit it never heard back from was applied; if the store stays
unavailable it drops its cache of the run and recovers it in the background, with growing pauses (up to 5 s),
for as long as the engine lives. The call the run was interrupted in may still be winding down then: a
non-idempotent tool is asked about it only once it has ended, and a call that has not ended after two seconds
has an unknown outcome. A commit another engine got in first is reported as `conflict` with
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
failure cannot be committed, drops the cache so that recovery takes over. A panic while a run is opened (a
resolver, a factory, a provider) is an `internal` error of the `start`, `resume` or recovery, and fails a child
run; what was open is given back. No lock or lease is left held.

Clocks: semantic deadlines (request expiry, call deadlines, `max_elapsed_ms`, leases) use the engine's
`Clock`, so tests drive them with `ManualClock`; host waits (`result` and `events` with `wait_ms`) use real
time.

## Workspaces across runs, discards, retention and marks (revision 1.4)

* **Revisions name content.** `workspace::tree_revision` is the identifier of a tree: `rev_` and the SHA-256 of
  `reins-tree-1\0` followed by, for every entry in byte order of its path, the path's length (u64, big-endian),
  the path, the kind code (`f`, `x`, `l`: `TreeKind`) and the lowercase hex SHA-256 of the content. Equal
  content has the same revision in every run and every provider that uses it (`reins-tools` computes the same).
  `MemoryWorkspaces` keeps one table of revisions for all its runs; tests name revisions with
  `testing::revision_of_files` instead of writing identifiers down.
* **Revision sources.** `OpenWorkspace.source: Option<RevisionSource { run, workspace, revision }>` opens a new
  workspace of the opener whose base and first revision are that revision of another run. Opening again keeps
  what the opener did since; a revision the provider does not hold for that run is `not_found` with
  `data.revision` and `data.run`; the source run is never written, and the revision stays readable after the
  source run is released while the opener uses it. `WorkspaceRecord.source` records it, so recovery reopens
  the same way.
* **Listings at a revision.** `Workspace::list_entries(at, prefix, limit)` returns a `Listing` of `EntryInfo`
  (path, `EntryKind`, size) and `truncated`, at most `limit` entries (1 ..= `MAX_LIST_ENTRIES` = 100 000, else
  `validation_failed` with `data.limit` and `data.size`); `read_at(revision, path, limit)` reads a file as it was.
  The defaults serve the current revision only; `MemoryWorkspace` serves every revision it produced.
* **Discards.** A linked tool discards a workspace of its run through `ToolCall::discards`
  (`Discards::discard`): never the default workspace (`validation_failed`, stage `input`, reason
  `default_workspace`), never one the run does not have (`not_found`). The provider writes a tombstone, then
  removes the content; a discarded workspace reopens as a `DiscardedWorkspace`, whose content operations are
  `not_found` with `data.workspace`. The completion of the call marks `WorkspaceRecord.discarded`; recovery
  does not reopen a marked workspace, and an action that names a discarded workspace is refused right after
  its decision (`tool.failed`, `not_found`, `data.workspace`, no `policy.decided`).
* **Retention.** `RunRecord.ended_ms` is set in the commit that makes the run final (`store::record_ended_ms`
  reads it from a stored record). `Store::final_runs(ended_before_ms, after, limit)` pages final runs that ended
  before a time, in run ID order, as `FinalRuns` (the runs and `next`, the cursor of the next page; a store
  with an index of end times, as `MemoryStore` and SQLite have, reads O(`limit`) runs per page, and the default
  reads at most `limit` heads and records, so its pages can be short, even empty, while `next` goes on);
  `Store::delete_run` deletes a final run with its events, effects and artifacts (`Rejected` for a run that is
  not final, `Ok` for a missing one); `store::eligible(store, run)` is the hook a sweeper asks first (the run
  exists and is final; a child run is not eligible while its parent exists, and a parent only once every
  run of its tree is final: the tree goes as a whole, children first, in the order of
  `store::descendants(store, run)`); `WorkspaceProvider::release_run` releases a final
  run's workspaces (and those of a failed start) without changing its result (`Ok(true)` when it let something go, `Ok(false)` for a
  repeat); `Store::reclaim(pages)` returns free space where a store can (`Reclaimed`). A deleted run is
  `not_found` for every operation.
* **Marks.** `Engine::start_marked(params, marks)` stores artifacts of the embedding (who started the run, over
  which transport) in the commit that creates the run, so the run never exists without them. Each mark's
  reference starts with `x-`; at most `MAX_RUN_MARKS` (64) marks of at most `MAX_MARK_BYTES` (65 536) bytes,
  with distinct references; otherwise the call fails with `internal` (`data.limit`, `data.size` for the
  bounds) and creates nothing.
* **Worker policies.** `config.policy` of kind `worker` is served by `Extensions::worker_policy` and asked like
  a host policy. At `start`, a worker that is not in `config.workers` is refused at `/config/policy/worker` and
  a policy the worker does not serve at `/config/policy/name`; when it is missing later (its worker is gone),
  every action is denied ("the policy N of the worker W is not available").
* **`ToolCall::for_test(tool, args)`** builds a call as the engine does (call `call_1`, effect `run_1/1`, run
  `run_1`, a deadline of 60 s, nothing else); `ToolCall` is `#[non_exhaustive]`, so code outside the crate
  builds calls with it and sets the fields it needs.

## Child runs (revision 1.4)

A controller that negotiated `children` (offered unless `ChildSettings::enabled` is false) proposes
`spawn` and `join` (sections 6.2, 6.4, 10.8 to 10.11); the engine executes them, never the controller.

* **Identifiers.** A child's run ID is `ids::child_run_id(effect, key)`: `<effect of the spawn>/<key>`, or,
  when that would be longer than 179 characters, the first 100 characters of the effect, `/~` and 16 hex
  digits of the SHA-256 of the long form. Every effect ID of the child stays within the 200 characters of a
  run ID's derived identifiers.
* **Checks before any child exists** (`validation_failed`, stage `input`, the first failure in this order):
  `fan_out` (more than `per_spawn` children in one action, more than `per_run` in the run, a run at `depth`
  that spawns; with `bound`, `limit` and `size`), `duplicate_key`, `grant_not_held` (a grant the parent does
  not hold), `unknown_controller`, `budget` (a limit the parent cannot share: `bound` names the member,
  `limit` what it had left) and `run_exists` (a run that is not this child already has the identifier). A
  refused spawn changes nothing but the step.
* **Budgets.** A child's limit is the one its specification asks for, capped by what the parent has left,
  or a share of it: what is left (steps keep two for the parent) divided by the children without one plus
  the parent. The parent's limits count what its children hold in reserve until each is observed to end;
  then its actual usage replaces its reservation, in both `usage` and `child_usage`. `budget_exceeded`
  reports the reserved part as `data.reserved`. Active time is capped, not shared.
* **What a child gets.** The parent's configuration with its own budget, its grants when it names some,
  and its controller when it names one; capabilities are the parent's intersected with what the child's
  controller declares. The task is the item's `input`. When the parent has a default workspace, the child
  opens a disposable workspace at the parent's revision at the time of the spawn
  (`OpenWorkspace.source`), with the grants of both; `run.started` of the child names `parent` and
  `workspace_revision`. `EngineBuilder::inherited_marks(hook)` names the marks of the parent (`x-...`) a
  child is created with; the hook gets the child's configuration.
* **Joins.** `join` waits for the named children (or every one not joined yet), then returns one
  `ChildResult` per child in order: status, output, diffs, evidence with its original binding, error (a
  cancelled child reports "the run was cancelled: <reason>"). The evidence joins the parent's ledger and
  counts at its gate only for the identical revision. A run that is not a child is `not_a_child`, a child
  joined before is `already_joined`, and a value larger than `join_bytes` is `too_large` at `/runs` and
  joins nothing. So is a join whose evidence would bring what the parent records for one revision past
  `results.revision_evidence_bytes` (or an item past `results.evidence_item_bytes`): `data.bound` names
  the bound, and evidence is never dropped to make it fit. A child's `finish` output larger than `output_bytes` fails the child with
  `controller_failed` (`data.cause`: `validation_failed`, stage `output`, `too_large`).
* **Settings.** `EngineBuilder::children(ChildSettings)`, clamped: `per_spawn` 8 (1 ..= 64), `per_run` 32
  (1 ..= 256), `depth` 2 (1 ..= 8), `concurrency` 4 (1 ..= 64), `engine_active` 64 (1 ..= 1024),
  `output_bytes` 1 MiB (1 KiB ..= 8 MiB), `join_bytes` 8 MiB (64 KiB ..= 12 MiB).
* **A foreign run is never touched.** A run that appears under a child's identifier between the plan and the
  creation, without the child's `parent` link, stays as it is; the child counts as failed with `conflict`
  (`data.reason` `run_exists`) and is not announced with `child.started`.

### Who drives a child

* **Admission.** A spawn admits its children, first created first, while fewer than the parent's slots are
  admitted: `ChildSettings::slots(budget)`, the parent's `max_concurrency` capped by
  `children.concurrency`. The others wait (`run.started` only in their logs). Each child observed to end
  frees its slot for the next one, in the same commit.
* **The supervisor.** While a parent is active in an engine and has children waiting, admitted or being
  joined, the parent's timer supervises them: at every `watch_ms` tick, and at once when a child ending in
  the same engine wakes it. It reads each child's head (an unreadable head is tried again at the next
  tick, a child missing from the store counts as failed with `internal`), records the children that ended
  (`child.finished`, write W3, not while the parent waits for its own controller's decision) and admits the
  next, and activates admitted children that are `running`, not active here and not leased by another
  engine (write A1). It activates at most `children.engine_active` children at once in one engine; the
  others wait for a later tick or another engine. A child's first activation commits nothing (its log keeps
  only `run.started`); an activation that cannot open the child here (a controller or tool this engine
  lacks, or one that panics) fails the child, since otherwise no engine might ever drive it, unless the error is
  retryable: a later tick tries again, after a pause that doubles from 50 ms to 5 s and in which the child
  takes no place; children that did not fail go first, unless they came more than a minute after its pause ended,
  then the one whose pause ended first, whatever their parents. Each child is opened on its own, so that one that
  is slow to open holds up neither the others nor the parent.
* **Any engine may drive an admitted child**, by `resume`, `recover_all`, a host operation on the child or
  its own supervisor; the store's lease keeps it to one at a time. A child that waits for admission is never
  driven: `resume` and `recover_all` leave it, and a `signal` to it is recorded in the store for its first
  decision (`Input::SignalWaiting`). A child waiting for an approval or an input is resumed by its host's
  `resolve`, like any run.
* **Recovery per state.** A recovered child is first checked against its parent's record: admitted,
  ended or joined, it is driven; waiting or not listed, it is left; its parent final or missing, it is
  cancelled ("the parent run <id> ended"). A host's `resolve` on such a child is `request_not_pending`
  (the request was invalidated by the cancel).
* **Cascade.** After an engine commits a parent's final state (completed, failed or cancelled, also a
  `cancel` of a stored parent), it cancels every child not ended in the store, with the reason "the parent
  run <id> ended"; a child's cancel cascades to its own children. A cancelled child's approvals and inputs
  are invalidated. A child whose parent ended while its engine was down sees it at its timer's next tick
  (the parent watch) and cancels itself; `resume` of a final parent finishes a cascade that its engine left
  undone. A run ended in the store by another engine (a stored cancel, a cascade, a failed activation)
  gives up the lease, whoever held it.
* **What the runtime must provide.** Every engine that may drive a child needs its controller and tools
  (the parent's configuration); a child is activated with `RunInfo.recovering` true and `RunInfo.parent`
  set, and inherits the marks the `inherited_marks` hook names. Dead engines' children are taken over when
  their leases expire, at once where the store tells a dead owner (SQLite owner locks) through `resume`
  or `recover_all`; a supervisor waits for the lease to expire.

## Contained tools (revision 1.4)

`Tool::contained()` lists the isolation levels a tool enforces itself (default `None`: it relies on the
engine's `isolation`). A tool whose required level is neither among the engine's levels nor among its own is
disabled with `isolation_unavailable`, `data.reason` `machine` (no level is available), `not_contained` (the
machine has it, the tool does not run inside it) or `workspace` (the workspace kind cannot be opened here;
`errors::workspace_unavailable`). `errors::isolation_unavailable(tool, isolation, reason)` builds the error;
`tool::isolation_check` is the rule.

## What peers see and serve (revision 1.4)

* **Run information.** A controller that declares `Capability::RunInfo` gets `DecideCall.run_info` (the wire
  `run_info` of section 6.1): the run's tools as the engine resolved them, in the order of `config.tools`,
  each model role with the features every binding of it supports (the intersection of the providers'
  `chat_features`), `verify`, `grants` and the controller's options. It is computed once per activation and
  shared by every request of it (one `Arc`), and never stored: after a recovery it describes the new
  resolution. Its size is bounded by `EngineBuilder::run_info_limit` (`controllers.run_info_bytes`); over it,
  `start` is refused before the workspace opens (`validation_failed`, stage `config`, path `/config/tools`,
  `reason` `too_large`, `limit`, `bound`, `size`), and a recovered run fails at its next decision with
  `controller_failed` and the refusal as `data.cause`. A controller without the capability is not measured.
* **Artifacts of a call** (`reins_core::artifacts`). `Artifacts` is the handle of one call: `put(kind,
  media_type, bytes)` and `put_wire(&ArtifactPut)` create a content-addressed artifact of the run (no `diff`
  kind; `json` must parse, `text` and `log` must be UTF-8) and return once `Store::put_artifact` returned;
  `read` and `read_all` read one of the run or of a descendant. Scope `Run` (the engine's handles) or
  `Referenced` (`Artifacts::referenced(collect_refs(&request, max))`, for a wire peer: what its request
  names, plus what the same call created). After `close()`, and for a read-only handle's `put`, every use is
  `conflict` with `data.reason` `not_in_flight` and `data.invoke`; a reference outside the scope, an `x-`
  reference or a missing one is `not_found`. A closed handle holds no store, so a handle a tool or a test
  kept never keeps the store of a dropped engine open. A tool call gets a writable handle, closed when the call
  ends or its task is dropped; a decide call a read-only one; a model call's media are read through a read-only one. A put the store refuses
  counts nothing; after a crash, the artifact of a call whose completion was not committed is an orphan the
  host can still read, and a reconciliation can look for it (it gets no handle).
* **Structured answers.** A canonical chat request with `structured: {name, schema}` is checked before the
  call: the provider must declare `structured` (otherwise `validation_failed`, `reason`
  `unsupported_feature`, `feature`), and the schema must compile (compiled schemas are cached, 64 at most;
  otherwise `validation_failed`, stage `input`, path `/structured/schema`; nothing remote is fetched). The
  answer must carry `structured` (otherwise `model_failed`, `reason` `no_structured_output`, after which a
  fallback binding is tried) that validates (otherwise `validation_failed`, stage `output`, path
  `/structured...`). `structured` cannot be combined with `tools`: such a request is refused before the call
  (`validation_failed`, stage `input`, path `/structured`).
* **Media.** Image and document blocks need the provider's `image` or `document` feature. Before the call the
  engine resolves each block's source to `base64` with its media type: an `artifact` source is read from the
  run (or a descendant named by `run`), a `base64` source must decode; a block in an `assistant` message is
  refused (`validation_failed`, stage `input`, the block's path), a source that cannot be read is refused at
  `.../source` with the read error as `data.cause`, bad base64 at `.../source/data`, and a source its block
  does not accept at `.../source` (an image takes `image/png`, `image/jpeg`, `image/gif` or `image/webp`, a
  document `application/pdf` or `text/plain`, and only a document takes a `text` source; an artifact's media
  type is checked once it is read). The record keeps the
  reference, never the bytes. A failure before the call commits `model.failed` without `model.started` and
  does not try a fallback.
* **Observers per run** come from `Extensions::observers` (above). They receive the run's durable events
  only, never the ephemeral `model.delta` and `tool.progress`; an engine's own observers still see every run
  and its deltas.

Settings (clamped into their bounds; the runtime names them as in the first column):

| Setting | Builder | Default | Bounds |
|---|---|---|---|
| `controllers.run_info_bytes` | `run_info_limit` | 2 097 152 | 65 536 ..= 8 388 608 |
| `context.items` | `context_items` | 4 096 | 1 ..= 65 536 |
| `artifacts.put_bytes` | `artifact_limits(ArtifactLimits::with_put_bytes)` | 4 194 304 | 4 096 ..= 8 388 608 |
| `artifacts.call_puts` | `with_call_puts` | 64 | 1 ..= 1 024 |
| `artifacts.call_bytes` | `with_call_bytes` | 33 554 432 | 1 048 576 ..= 268 435 456 |
| `artifacts.call_reads` | `with_call_reads` | 1 024 | 1 ..= 65 536 |
| `artifacts.run_bytes` | `with_run_bytes` (per run and activation) | 268 435 456 | 1 048 576 ..= 4 294 967 296 |
| `media.item_bytes` | `media_limits(MediaLimits::with_item_bytes)` | 5 242 880 | 1 024 ..= 8 388 608 |
| `media.call_bytes` | `with_call_bytes` | 8 388 608 | 1 024 ..= 10 485 760 |

`controllers.run_info_bytes` and `children.join_bytes` together stay within 14 MiB (a decide request carries
both): `build` lowers `join_bytes` when their sum would exceed it. `Engine::run_info_limit`, `context_items`,
`artifact_limits` and `media_limits` return what applies. Refusals carry `data.limit`, `data.bound` (the
setting) and `data.size`.

## What is not implemented

* Child runs (revision 1.4): a supervisor does not ask the store whether the engine that holds a child's
  lease is alive; it waits for the lease to expire (`resume` and `recover_all` take it over at once where
  the store knows its owner died). Children are joined in order of their keys' creation, not of their
  ends.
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
* Drop without `shutdown` leaves the lease of a `running` run to expire; `shutdown` releases it. (A run
  that waits for the host holds no lease.)
* A process that is stopped while a fork puts its files in place keeps the workspace's lock. When another engine
  takes the run over meanwhile, its fork of the same name waits for as long as the provider does (about 5 s for
  `DirWorkspaces`), and then the call fails retryably.
* A tool that answers `not_applied` although its call still goes on somewhere (see `Tool::reconcile` above) is
  executed twice.
* An idempotent tool is executed again without waiting for a call that is still winding down.
* A tool that ignores its `CancelToken` can still complete an effect during the one-second grace period
  after a cancellation; its result is discarded, but the effect is not undone. In-process tools should
  observe the token, as out-of-process ones are expected to honour a `cancel` notification.

## Tests

`cargo test -p reins-core` runs, besides the unit tests of each module:

| File | What it proves |
|---|---|
| `tests/week1.rs` | A host starts a task and receives a structured result through the host API alone. |
| `tests/conformance.rs` | The engine reproduces the recorded exchanges of `protocol/fixtures/exchanges/` request for request and reply for reply, and every message it produces validates against the schemas. |
| `tests/approvals.rs` | Durable approvals resolved by a new engine, denials and repeated denials, duplicate and stale answers, invalidation when bound files change, expiry; an allowed idempotent tool executed again after a fault at every write, although its first execution changed what the approval was bound to (the binding is verified before the first start only). |
| `tests/recovery.rs` | Failure and crash at every persistence boundary; reconciliation `applied`, `not_applied`, `unknown`, after a restart and during a call that reports `unknown_outcome`; re-execution of idempotent tools; leases. |
| `tests/deadlines.rs` | Stop reasons on call tokens (a deadline, a run cancel), the time a host policy is given, `deadline_ms` in decide requests with and without the capability. |
| `tests/nesting.rs` | Values 101 levels deep (state 113) refused where they enter, with their path, 100 accepted, and every message derived from a run full of 100-level values within the codec's 128 levels. |
| `tests/results.rs` | Evidence bounds per item and per revision, a long file list left out of the diff reference, a `finish` too large for one message, the gate before the size check, pages of `events` cut by size, the limits clamped. |
| `tests/control.rs` | Cancellation during a model stream and a tool call, late results, every budget limit, signals, the verification gate, capability gating, model fallback, values over 64 KiB as artifact references. |
| `tests/script.rs` | A script controller decides exactly like the hand-written `repair` controller, and survives a new engine. |
| `tests/agent.rs` | The `Agent` layer through `Run` handles only; `Agent::shutdown` with handles held gives a `running` run's lease up at once (a second agent resumes it without the clock moving) and refuses to start or take back runs afterwards; a `start` in progress at the shutdown is given up (the host is told) and leaves no run. `start_with` passes per-run controller options to a run-aware factory and extends the gate without duplicates; `start_config` refuses another controller. |
| `tests/store_suite.rs` | `MemoryStore` (and `FaultyStore` without a fault) passes the store conformance suite `testing::store_suite`, on one thread and on several, and the suite fails a store that ignores leases, one that claims to delete runs but keeps them, one whose `final_runs` ignores the end time, and one that drops the members of child runs from records. |
| `tests/crash_matrix.rs` | A failure and a crash at every store write of one run with a model call, a deferred patch, a reconciled tool, evidence and a rejected then accepted `finish`, each finished by a fresh engine with the same result; the cases `unknown_in_call`, `result_too_large` and `discard` (a fork written, discarded and refused afterwards, created with a mark that exists exactly when the run does, and a discard interrupted between its tombstone and its removal); for every case and fault, the effect records equal what the events show and the events pass the audit rule of section 10.3. The deployments `children` (a parent's first spawn is refused, then it spawns three children with two slots, one asks for an approval, the parent's join of all three is refused as too large, it joins them in two parts and applies two diffs with a tool that is not idempotent, through `diff_ref` resolved before the policy, which defers one of them, so the approval's `patch_ref` must read back after any recovery; the parent is created with a mark that every child inherits in its creation) and `children-cancel` (the host cancels the parent while one child calls, one waits for its approval and one for a slot) fail and crash at every write of the tree, then at the first write of a recovery: the same results, each child created once and with the parent's mark exactly when it exists, each diff applied once, every child cancelled for its parent. The case `artifacts` (revision 1.4): a tool puts an image with its handle, a model call names it as a source through a builder, and a tool that is not idempotent puts a snapshot and reconciles by looking for it; at every write (each `put_artifact` included) and in the recovery, the same result, every reference an event names stored, the bytes given to each model call, one `context.assembled` per `model.started`. |
| `tests/races.rs` | Resolve against cancel, host operations through an engine that does not own the run, two engines resuming one run, a decision from an engine that lost the run, a cancel by another engine during a call; two engines that share a parent and its children (one recovering everything over and over: each child's call runs once, in one engine), and the parent's engine dying during the join, completed by another. |
| `tests/adversarial.rs` | Extensions that panic (controllers, tools, providers, builders, policies, reconciliation), a decision after a cancel, actions outside the capabilities or tool list, arguments that fail a tool schema whose error report would be exponential (refused at once), scripts that break the replay rule. |
| `tests/streams.rs` | A cursor carried across an engine restart, a slow subscriber, a subscription on an engine that does not execute the run, an elapsed budget that runs out mid-stream. |
| `tests/permissions.rs` | Automatic, deferring and denying hosts; the permission order; a host policy that never answers; isolation; approval bindings; an input request that expires while no engine runs. |
| `tests/gate.rs` | The verification gate against evidence that should not count; evidence a child joined counts for the identical revision only. |
| `tests/children.rs` | Who drives children: more children than slots, the concurrency setting, a waiting child never driven by another engine, its workspace opened by nobody but its driver, a signal to a waiting child, `engine_active`, a child ending in the same engine waking its parent, approvals of children, the cascade on cancel and on finish, a child cancelling itself when its parent ended, recovery of a child of a final parent, grandchildren, a child missing from the store, head reads that fail, a child ending during a parent's tool call, a run ended in the store keeping no lease, the exit test of child runs on memory workspaces (five children, a stale diff refused, a merge whose evidence counts at the parent's gate), and a `diff_ref` resolved before the policy (a policy path rule sees its paths, an overlap is refused without an approval, references that name no joined child's diff are refused, the approval names the child's diff as its `patch_ref` with `base_hashes`), a cancel while the children of a spawn are being created (those created after the cascade of the cancel are cancelled once the creation ends), and joined evidence counted against `results.revision_evidence_bytes` of its revision in the parent (a join that would exceed it is refused as `too_large` and records nothing). |
| `tests/spawn.rs` | Child runs: derived identifiers, the configuration and share a child gets, each check that refuses a spawn (and creates nothing), the depth bound, joins of runs that are not children or were joined, a join too large, a child output too large, failed and cancelled children, a join that outlives the parent's time, inherited marks, the parent's revision, a foreign run that appears after the plan, negotiation. |
| `tests/resilience.rs` | A store that is unavailable for one commit or for a while, panicking workspaces, observers and taps, a cancellation by another engine during a call, a restarted process drawing run IDs, a `start` repeated while the first is at work, a run being started that is asked for, readers that back off. |
| `tests/activation.rs` | How a run becomes active and what is left when it does not: one run started by two engines over workspaces they share (the second waits, or comes late, and leaves the run its workspace), a failed start releasing what it opened and one with an unknown outcome keeping it, retryable errors, children and recoveries that are slow to open holding up nobody, a child tried again after a passing failure, with pauses in which others are opened and after those that did not fail (also those of another parent, but not for ever), the lease renewed while a run is opened, a run cancelled while it is opened, a panic while it is opened, a child and a fork left alone by an engine that lost them, no fork after the call, a tool that keeps its call, extensions opened on the task that asks for the run, a `start` and a `resume` nobody waits for, what a recovery says of the runs it could not make active, a call still ending when its run is recovered or its engine shut down, a signal to a child being admitted, and a shutdown during a start, an activation or a `cancel`, with a store that takes no lease back, or with calls that do not end. |
| `tests/discards.rs` | Discarding a fork marks it and a recovery does not reopen it; an action on a discarded workspace is refused before any policy, also after a call that failed once it had discarded; the default workspace and an unknown one cannot be discarded. |
| `tests/retention.rs` | `ended_ms` is the time a run became final (completed or cancelled) and never moves; `final_runs` and `eligible` follow it; released workspaces keep the result and the events; a deleted run is `not_found` for every operation; a running run is not deleted. |
| `tests/marks.rs` | Marks are stored with the run; the bounds are accepted; a reference outside `x-`, too many marks, a mark too large and a repeated reference are refused with `internal` and create nothing. |
| `tests/run_info.rs` | `run_info` lists exactly the run's tools in order, is absent without the capability, is shared by every request of an activation, is never stored, describes the new resolution after a recovery, and its bound refuses a start and fails a recovered run; a run-aware factory sees the run's tools, and its refusal refuses the start; features are the intersection of a role's bindings; the bound and `children.join_bytes` are clamped together; a controller registered as both kinds is refused. |
| `tests/models.rs` | An unsupported feature is refused before the call; structured answers validated, a schema that does not compile refused, a missing one tries the fallback; a builder that adds an image is checked; free-form arguments are not; `structured` with `tools` refused; an artifact source resolved to its bytes (the record keeps the reference), an image in an assistant message, bad base64, sources their block does not accept, the media bounds, an artifact of another run. |
| `tests/context.rs` | Observers a resolver serves for one run see that run only, redacted as the engine's own, and never its deltas; a resolver that cannot serve them refuses the start; `context.items` and a chat request that a builder breaks fail the call before the provider; a builder's request carries what remains of the model call's deadline (the role's `model_ms`, or what `budget.max_elapsed_ms` leaves after the decision). |
| `tests/artifacts.rs` | A tool puts an artifact and a later call reads it; a decide call reads but cannot put; a handle kept after its call refuses every use; puts per call bounded; the limits clamped; another run's artifact is not found; a put the store refuses fails the tool and no event names its reference; a handle kept after its call, or after the engine was dropped mid-call, holds no store. |
| `tests/extensions.rs` | A worker policy allows, defers and denies, never falls back to a host policy of the same name, is refused at start at `/config/policy/worker` and `/config/policy/name`, and denies once its worker is gone. Controllers built from their options (a factory's refusal keeps its `data.path`, relative to the run configuration, and its error as `data.cause`), a resolver serving a worker controller, workers, tools, providers and policies at start and at recovery, the default context builder, every workspace for a builder, a patch readable by its policy and applied only on the authorized content, agent bindings with fallback. |
