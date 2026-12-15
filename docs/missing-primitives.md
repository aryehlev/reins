# Missing public primitives

The plan asks that the default coding loop, the reviewer and every later built-in be ordinary
consumers of the SDK: they may use only the public API that any host, binding or worker can use, and
every primitive they needed and did not find is documented here rather than added as a private hook.
Each entry says what was needed, who needs it (an in-process controller in Rust, a controller in a
worker process speaking the wire protocol, a host, or a context builder), how the crate works around
it today, and the fix we propose. Unless an entry says it was resolved, in whole or in part, nothing
here was changed in `protocol/` or `core/` for it; the fixes are proposals for a later version. A
resolved entry keeps its number and says what changed, and where.

Entries are grouped by the step that found them. Step 4 is `reins-coding` (`coding/`). Step 5 is
the runtime process (`runtime/`), the Go binding (`bindings/go/`) and the migration example
(`examples/port/`), which also rechecked every earlier entry (see "Step 5: `examples/port`" below).
None of the open entries blocks an exit test of the plan through week 5.

## Step 4: `reins-coding`

### 1. Controllers cannot learn the run's tool specifications

* **Needed:** the coding loop sends a canonical `ChatRequest` whose `tools` carry each offered tool's
  description and input schema, and it must know which tools exist (to map a check name to a tool, and
  to know whether `workspace.read` or `workspace.diff` can be called). The decide request carries
  `input`, `state`, `event`, `signals` and `budget`, but nothing about the run's tools.
* **Who:** every controller that builds model requests with tools, in process and in workers alike. A
  worker has no other channel at all.
* **Workaround:** the loop and the reviewer take the specifications at construction:
  `Repair::tools(&specs)` / `Review::tools(&specs)` from `Tool::spec()`; `Repair::configure` reads
  them from `AgentConfig::tools`; `register(builder, &specs)` captures them in the controller
  factories. The specifications can therefore drift from what a run really offers (for example when a
  run's `config.tools` lists fewer tools than were registered: the loop would still offer them, and
  the engine refuses the call).
* **The same gap for controller factories:** a `ControllerFactory` receives only
  `config.controller.options`, never the run (`RunInfo`) or the specifications of the tools the run
  resolved, and the engine calls it before it resolves the run's tools. `register(builder, &specs)`
  therefore builds every run's loop from the specifications given at registration. A run whose
  tools come from an `Extensions` resolver (per-run tools) is invisible to it: a check such as
  `parity`, whose tool exists only for that run, maps to the tool `check` instead. The loop no longer
  hides this: a check whose tool answers `not_found`, `validation_failed` or `isolation_unavailable`
  stops the run at once with `blocked` (`data.reason` `check_unavailable`, the check, the tool, the
  arguments and the tool's error as `data.cause`) instead of spending its repairs on it.
* **Workaround for per-run tools:** `Extensions::controller` receives the `RunInfo` (run, task and
  config) for any controller kind, built-ins included, and the resolver knows the tools it gives the
  run, so it builds the loop with `register::builtin(kind, options, &specs)` from exactly those
  specifications (the doc-test of `register::builtin` shows such a resolver; `tests/adversarial.rs`
  runs one with a real `check` tool and a per-run `parity` tool). This is a clean public path, so no
  core change was made for it.
* **Proposed fix:** a negotiated capability `tools`: when it is negotiated, the `start` event (or every
  decide request) carries the specifications of the tools in the run's `config.tools` (`name`,
  `description`, `input_schema`, `effects`, `isolation`), so the controller offers exactly what the
  run has. For in-process factories, a second factory signature that receives the options, the
  `RunInfo` and the resolved `&[ToolSpec]`, called after the tools are resolved.

### 2. Controllers cannot see the run's verification requirement

* **Needed:** the loop runs checks after each attempt and should run exactly the checks whose evidence
  the engine's gate (`config.verify.require`) will demand.
* **Who:** in-process and worker controllers that finish runs with `verify.require`.
* **Workaround:** the loop's checks and `verify.require` are written from one list (`Repair::configure`,
  `CodingAgent`); per-task checks travel in the controller input (`checks`). When the gate still
  rejects a `finish`, the loop reads the names from `data.missing` of the `verification_failed`
  event (capability `verify`), runs those checks once and finishes again.
* **Proposed fix:** include `verify.require` in the `start` event (or in a capability-gated member of
  the decide request), so a controller can plan its checks instead of learning them from a rejection.

### 3. The `Agent` layer has no per-run controller options

* **Needed:** `CodingAgent` with `Verify::detected_tests()` chooses checks per task repository, so each
  run needs its own loop options (and its own `verify.require`).
* **Who:** hosts that use `reins_core::agent::Agent` with an in-process controller.
* **Workaround:** `Agent::new` registers the controller with `EngineBuilder::controller` (options
  ignored), and `Agent::start` always uses the same `RunConfig`. `CodingAgent::start` therefore clones
  `Agent::run_config()`, extends `verify.require`, passes the detected checks in the controller input
  member `checks`, calls `agent.engine().start(..)` itself and wraps the run with `Agent::run`.
* **Proposed fix:** `AgentConfig::controller_factory` (a `ControllerFactory` registered under the
  agent's name) and `Agent::start_with(task, config)` or a closure that adjusts the `RunConfig` per
  run, so per-run options reach the controller through `config.controller.options` as they do for
  any built-in.

### 4. `Agent` had no `shutdown` (resolved in step 5)

* **Needed:** a process that stops cleanly releases the leases of its runs and stops their tasks, so
  that another process can take over at once.
* **Who:** hosts that use the `Agent` layer (`CodingAgent`, `ReviewAgent`).
* **Was:** `Engine::shutdown` took the engine by value while `Agent` and every `Run` hold it in an
  `Arc`, so a host had to drop its runs and its agent and take the engine back with
  `Arc::try_unwrap` first.
* **Resolved (additive):** `Engine::shutdown` takes `&self` (existing calls compile unchanged) and
  `Agent::shutdown(&self)` calls it, also while `Run` handles are held. Afterwards the engine starts,
  resumes and changes no run (`internal`, "the engine has shut down") instead of taking a lease
  again (a `start` in progress creates its run but leaves it without a lease and says so); reads of
  the store still work, and a second call does nothing more. `core/tests/agent.rs` shows a run that
  was `running` (its lease held) resumed by a second agent at once after `shutdown`, without moving
  the clock; `coding/tests/exit.rs` shuts the first agent down with the run's handle still held and
  answers its approval in a second agent. A run that waits for the host (an approval, an input)
  holds no lease at all, so an answer can go to another process at once even when the first one
  just dies; only a run that was `running` when its process died without `shutdown` keeps its
  lease until it expires (60 s).

### 5. No listing or read of a workspace at a revision

* **Needed:** `RepoContext` would describe the repository at the run's base revision, so the system
  prompt stays the same for the whole run (stable prompts keep a provider's prompt cache valid).
* **Who:** context builders (in process; they run in the host).
* **Workaround:** the map and the rules files are read from the workspace as it is at each model call
  (`Workspace::list` and `read_limited`). The section changes when the model adds, removes or resizes
  files.
* **Proposed fix:** `Workspace::list_at(revision)` and `Workspace::read_at(revision, path)`, with a
  default that fails with `not_found` for implementations that keep no history. Directory workspaces
  already keep content-addressed revisions, so both are cheap there.

### 6. Controller factory errors lost `data.path` (resolved in step 5)

* **Needed:** a factory that validates `config.controller.options` against a schema reports where the
  options are wrong (`data.path`, as every other `validation_failed` does).
* **Who:** in-process controllers registered with `EngineBuilder::controller_factory`.
* **Was:** the engine wrapped the factory's error into a new `validation_failed` (`data.stage`
  `config`) whose `data` held only `stage` and `reason`.
* **Resolved:** the engine's error keeps the factory's JSON pointer, made relative to the run
  configuration (`/max_repairs` becomes `data.path` `/controller/options/max_repairs`, and `""`
  becomes `/controller/options`), and carries the factory's whole error as `data.cause`; a factory
  error without a pointer gives no `data.path` (`core/tests/extensions.rs`,
  `coding/tests/adversarial_options.rs`). `reins-coding` still names the option in its messages
  ("option /max_repairs: ..."), not as a workaround but so that a message reads on its own: many
  reasons (a name that is not valid, say) do not name the option.

### 7. No read-only tool set in `reins-tools`

* **Needed:** the reviewer's toolbox: tools whose only effect is `fs.read`.
* **Who:** hosts assembling read-only agents from `reins-tools`.
* **Workaround:** `Toolbox::read_only_tools()` also returns the git tools and `check`, which declare
  `exec`, so `ReviewAgent` takes `Toolbox::workspace_tools()` and keeps `workspace.read`,
  `workspace.list`, `workspace.search` and `workspace.diff` by name (and the reviewer refuses any
  offered tool that declares more than `fs.read`).
* **Proposed fix:** a `Toolbox::fs_read_tools()` (or a filter by effect class), and a note on
  `read_only_tools` that it means "does not change the workspace", not "effect `fs.read` only".

### 8. Revisions belong to one run

* **Needed:** a review of what a coding run changed, as a separate run: the reviewer's `from` names
  the coding run's base revision and the reviewer diffs its workspace against it with the read-only
  `workspace.diff`.
* **Who:** hosts that chain runs (code, then review), and any controller that takes a revision as
  input.
* **Workaround:** `DirWorkspaces` keeps one content-addressed object store per run, so a run can
  only diff against revisions of its own workspaces (a revision id names the same tree in every
  run, but its objects are only in the run that snapshotted it). A review of the patched checkout
  `from` the coding run's base fails with `not_found`; the reviewer now fails the run with that code
  and `data.path` `/from` instead of reviewing the error text (`tests/review.rs`). Hosts pass the
  coding run's verified diff as `changes` (`VerifiedDiff::text`) instead; `git.diff` against a git
  ref would also work but declares `exec`, which the reviewer does not offer.
* **Proposed fix:** a workspace option that seeds a new run's object store from another run's
  revision (`WorkspaceSpec.options.revisions` naming the run and revision, checked against the
  provider's state), or a shared object store per state directory with per-run manifests.

### 9. No listing with metadata, and no bounded listing

* **Needed:** `RepoContext`'s map shows each path with its size and stops at `max_entries`.
* **Who:** context builders and controllers that describe a repository.
* **Workaround:** `Workspace::list` returns every path (with no size or kind, and no limit), and the
  map then calls `read_limited(path, 0)` on each path it shows to learn the size. That opens each
  file: for a large repository the whole list is built to show a few hundred entries. (A special
  file such as a named pipe no longer blocks it: `reins-tools` refuses every path that is not a
  regular file with `validation_failed`, reason `not a regular file`, without opening it in a way
  that waits, and leaves such files out of listings; the map shows the path as not readable.)
* **Proposed fix:** `Workspace::list_entries(prefix, limit)` returning `path`, `size` and `kind`
  (file, directory, link, other) from metadata, with a default built on `list` for existing
  implementations.

## Step 5: `reins-runtime`

Found while building the runtime process on the public API of `reins-core` and `reins-protocol`. None of them
blocks the runtime; each is worked around as described, and `runtime/README.md` documents the behaviour.

### R1. No error for "the runtime's settings forbid this configuration" at `start`

* **Needed:** refusing a run configuration whose model binding sets `base_url` to an endpoint the runtime's
  settings do not list (`models.allow_endpoints`), with an error a host can act on.
* **Who:** `reins-runtime`, and any runtime that guards its own credentials.
* **Workaround:** `start` fails with `denied`, `data.path` at the option (for example
  `/models/coder/options/base_url`) and `data.reason` `endpoint_not_allowed`, without `data.source`: the closed
  registry has no `permission_denied`, `denied` documents only the sources `policy`, `host`, `grants` and
  `previous`, and section 8.3 does not list `denied` among the errors of `start`.
  The same holds for the other refusals of the runtime's allowlists (R5): `data.reason` `key_env_not_allowed`
  (a credential variable a binding may not send where it points) and `env_not_allowed` (a worker's
  `{"from": NAME}` that `workers.allow_env_from` does not list).
* **Proposed fix:** list `denied` among the errors of `start` with a new `data.source` value `settings` (additive
  in the specification and the error data table), or a dedicated code.

### R2. Call IDs are unique per run, but a host connection serves many runs

* **Needed:** an `invoke` `id` that is unique on a connection that carries the calls of several runs, and that a
  host can match with the `call` of events and evidence.
* **Who:** every host that serves tools, models or policies (section 8.12).
* **Workaround:** the engine numbers calls per run (`call_1`, `call_2`, ...), so the runtime sends
  `<run>/<call>` as the `id` on the host connection (with `~<n>` appended should it ever repeat) and the bare
  call ID on worker connections, which serve one run. Events and evidence carry the bare call ID; a host
  correlates by the run prefix or by `effect`.
* **Proposed fix:** state in section 7 that the `id` of an `invoke` on a connection that serves several runs is
  `<run>/<call>`, or have the engine issue call IDs that are unique per store.

### R3. A tool cannot report `unknown_outcome` from `invoke` (partly resolved in step 5)

* **Needed:** when a worker exits while a call of a tool that is not idempotent is in flight, the controller
  should receive `unknown_outcome` (section 10.3).
* **Who:** the runtime's worker supervisor; any `Tool` that loses its connection mid-call.
* **Resolved part (`core/`):** `Tool::restricts_errors` (`core/src/tool.rs`, additive, default `false`). A tool
  that relays another party's errors restricts them itself (`ErrorObject::from_tool`), and the engine then passes
  its errors as they are (`core/src/engine/driver.rs`). `RemoteTool` does so, so the controller receives
  `unknown_outcome` itself when a worker exits during a call of a tool that is not idempotent, while every error
  the worker's tool replies with is still restricted as section 4.4 says.
* **Still open:** the effect is recorded as failed (`tool.failed` with `unknown_outcome`), not reconciled: no
  `effect.reconciled` event with outcome `unknown` is written, and `Tool::reconcile` is not asked.
* **Proposed fix:** a dedicated result of `Tool::invoke` that the engine records as `effect.reconciled` with
  outcome `unknown`.

### R4. `Policy::decide` has no deadline and no cancellation

* **Needed:** the `deadline_ms` of a policy query sent to the host should be the time the engine actually waits.
* **Who:** host-served policies (`config.policy` of kind `host`).
* **Workaround:** the runtime sends `config.deadlines.decide_ms` (default 30000) as the query's `deadline_ms`;
  the engine races the call against its own deadline and the run's cancellation and drops it, which the runtime
  turns into a `cancel` notification.
* **Proposed fix:** pass the deadline (and a `CancelToken`) to `Policy::decide`, as `ToolCall` and `ModelCall`
  do.

### R5. A run configuration can choose which environment variable is sent as a credential (resolved in step 5)

* **Needed:** a runtime that serves less trusted hosts should control which of its environment variables an
  adapter may send, and to which endpoint, as `models.allow_endpoints` controls where it sends them; and which of
  them a worker may receive.
* **Who:** `reins-runtime` with the built-in live adapters and workers.
* **Resolved (`runtime/` only):** the runtime's settings decide which secret may go where (`runtime/src/allow.rs`,
  `runtime/README.md`). For the provider's own endpoint (no `base_url`), `api_key_env` may name only the
  provider's own variable (`ANTHROPIC_API_KEY` for `anthropic`, `OPENAI_API_KEY` for `openai`) or one that
  `models.allow_key_env` lists. A `base_url` must be listed in `models.allow_endpoints`, and an entry
  `{"url": URL, "key_env": [NAME, ...]}` names the only variables that may be sent there: `api_key_env` must be one
  of them, and an `anthropic` binding without `api_key_env` (which would send `ANTHROPIC_API_KEY` or
  `ANTHROPIC_AUTH_TOKEN`) needs both listed. A worker's `{"from": NAME}` must name a variable that
  `workers.allow_env_from` lists. Each refusal is `denied` at `start`, with `data.reason` `key_env_not_allowed` or
  `env_not_allowed` (see R1 for the error). On Linux the runtime also makes itself undumpable, so that a worker,
  which runs as the same user, cannot read the runtime's environment through `/proc`.

## Step 5: the Go binding (`bindings/go`)

Found while building the Go binding on the protocol and the runtime as they are. None of them blocks the binding;
each is worked around as described, and `bindings/go/README.md` and the package documentation describe the
behaviour.

### G1. The store is a setting of the runtime process, not of a run

* **Needed:** the plan's `reins.New(reins.Config{..., Store: ...})`: an agent that chooses where its runs are kept.
* **Who:** every binding's composition layer.
* **Workaround:** `start` (section 8.3) and the run configuration (`config.schema.json#RunConfig`) have no store;
  the runtime opens one store per process (`--store`, `runtime/README.md`, Settings). `reins.Config.Store` is
  therefore passed as `--store` to the runtime the agent starts, and an agent given an existing `Config.Client`
  together with a `Store` refuses to start runs instead of ignoring the setting.
* **Proposed fix:** none in the protocol: state in the plan that `Store` configures the runtime process, and keep
  one runtime per store.

### G2. What a host serves is fixed by its `hello`

* **Needed:** an agent composed after its connection exists (`Config.Client`) whose loop, tools, models or policy
  are served by the host.
* **Who:** bindings that share one connection among several agents.
* **Workaround:** `provides` exists only in `hello` (section 3.2; section 8.12), and a second `hello` fails with
  `conflict` (`hello_repeated`). An agent that starts its own runtime registers everything it needs; an agent given
  a client checks that the client already serves its controllers, tools, models and policies and refuses
  otherwise, naming what is missing.
* **Proposed fix:** an additive host request (for example `provide`, with the members of `provides`) that adds
  named items to the connection, with the same duplicate checks as `hello`.

### G3. Capabilities are negotiated per connection, not per served controller

* **Needed:** serving a script controller, which negotiates neither `signal` nor `verify` in Rust
  (`core/src/script.rs`), next to a controller that uses both, on one connection.
* **Who:** hosts that serve several controllers.
* **Workaround:** section 3.2 negotiates one set per connection and the runtime gives it to every controller the
  host serves (`runtime/src/resolver.rs`). The Go binding narrows the set for the whole connection: a served
  controller may declare the capabilities it handles (`reins.CapabilityDeclarer`; a `reins.Script` declares
  `reins.ScriptCapabilities`), `Connect` without `Options.Capabilities` offers only what every declaring
  controller handles, and an `Agent` refuses a connection that negotiated more than a script of its loop
  handles. A script next to a controller that uses `signal` therefore takes `signal` away from both, unless the
  host sets `Options.Capabilities`; on such a wider connection the Go script ignores the signals and the budget
  of its decide requests and fails the run with the gate's error when a `finish` is rejected (where the Rust
  script, without `verify`, has the engine fail the run with `verification_failed` itself).
* **Proposed fix:** an optional `capabilities` list per item of `provides.controllers` (a subset of the
  connection's set) that the runtime uses for that controller.

### G4. A decide request does not carry its deadline

* **Needed:** a `context.Context` for `Controller.Decide` that ends when the runtime stops waiting, as the context
  of a tool, model or policy invoke does (section 7.3, `deadline_ms`).
* **Who:** every host or worker that serves controllers.
* **Workaround:** the decide request (section 6.1) has no `deadline_ms`; the deadline is
  `config.deadlines.decide_ms` of the run, which the host does not see. The binding gives `Decide` a context
  without a deadline and cancels it when the runtime's `cancel` notification arrives (sections 2.2 and 7.5), which the
  runtime sends when the deadline passes.
* **Proposed fix:** an optional `deadline_ms` in the decide request, measured as in section 7.3.

### G5. The specification's example `args_hash` is not the digest of its arguments

* **Needed:** examples a binding can test its RFC 8785 digest against.
* **Who:** every binding that computes or checks `args_hash`.
* **Workaround:** the examples of sections 7.8, 8.5, 8.10 and 8.14 give `args` `{"patch_ref": "diff_21"}` with
  `args_hash` `sha256:090772cf4068973daad3f715eb788d39fe2c02be42efd86de81f0e59198d6237`, and so do six valid
  fixtures: `valid/events/ApprovalRequested/fully-bound.json`, `valid/adapter/PolicyQuery/patch.json`,
  `valid/adapter/InvokeRequest/policy-query.json`, `valid/host/EventsReply/page.json`,
  `valid/host/ResultReply/awaiting-approval.json` and `valid/host/EventNotification/durable-event.json` (under
  `protocol/fixtures/`), and twelve invalid fixtures built from those messages, which are invalid for another
  reason. The digest of the canonical form `{"patch_ref":"diff_21"}` is
  `sha256:41012274788a149f203b21768d52ece6d5a65936c5ffc668ba8d4ce60267094f`. The schemas check only the form of a
  digest, so the fixtures validate either way. The binding tests its digest against the Rust implementation and
  the recorded exchanges instead (`internal/jsonx`, `script_journal_test.go`).
* **Proposed fix:** replace the value in the four examples and, as fixtures that never change are concerned
  (`protocol/VERSIONING.md`), in new fixtures that supersede the six; or say that example digests are
  illustrative.

### G6. `unsubscribe` of a subscription that is over is not specified

* **Needed:** a defined answer to a second `unsubscribe` of the same subscription, and to an `unsubscribe` that
  races the subscription's `end`.
* **Who:** hosts that unsubscribe from several places (a `Close` racing the end of a run).
* **Workaround:** section 8.5 says only that an unknown `sub` fails with `not_found`. The runtime makes
  `unsubscribe` idempotent (`runtime/src/host.rs`, `runtime/README.md`): a subscription that ended, by `end` or an
  earlier `unsubscribe`, gets `{}` again, for the last 4096 ended subscriptions of the connection; only a `sub`
  the connection never issued (or one that has dropped out of those 4096) is `not_found`. The binding treats `{}`
  and `not_found` alike when it closes a subscription, so it does not depend on the bound.
* **Proposed fix:** state in section 8.5 that `unsubscribe` is idempotent (`{}` for a subscription the connection
  had, at least for a bounded number of recent ones) and that a host must not treat `not_found` for an old one as
  an error.

### G7. Go cannot tell that a script waits on something other than its context

* **Needed:** the Rust script controller's check that a script awaited only its context
  ("the script awaited something other than its context", `core/src/script.rs`), which turns a script that
  waits on the outside world into an immediate `internal` error.
* **Who:** the Go script controller (a limit of the language, not of the protocol).
* **Workaround:** none that is reliable: a Go script runs on a goroutine that the controller cannot inspect, so a
  script that blocks on a channel, a lock or the network holds its decide request until the runtime's decide
  deadline cancels it (see G4), and the run fails with `controller_failed` (`deadline_exceeded`). The package
  documentation says that scripts must reach every outside value through their `ScriptContext`.
* **Proposed fix:** none in the protocol.

### G8. The script journal is a cross-language contract that only `core/src/script.rs` specifies

* **Needed:** a script controller in Go that continues a run whose journal a Rust script wrote, and the other way
  round, which the Go package promises (`bindings/go/doc.go`, `bindings/go/README.md`) and
  `script_journal_test.go` and `script_edge_test.go` test step by step. The planned Python and TypeScript bindings
  and the conformance suite need the same.
* **Who:** every binding that offers a script controller, and hosts that move a run between languages.
* **Workaround:** the format exists only as Rust source; the protocol says nothing about it (`protocol/README.md`
  has no journal). To match it the Go binding reimplements Rust internals: the state layout and the argument
  digest (sha256 of the RFC 8785 form), the size bound as `serde_json` writes the state (`jsonx.Ryu`,
  `jsonx.SerdeText`), serde's reading of `null` as an absent member (`withoutNulls` in `script.go`), and Rust's
  `Debug` escaping in the determinism and validation messages, Grapheme_Extend characters included
  (`jsonx.RustDebug`). Messages still differ for a character that only one of Go's and Rust's Unicode versions
  assigns. Evidence whose `workspace` and `revision` are not both present was read by Rust and dropped by Go,
  until `reins_protocol::common::BoundEvidence` refused it as the schema does (step 5).
* **Proposed fix:** either specify the journal in the protocol (state layout, entry shapes, the argument digest,
  the size measure) with fixtures, and make the error messages non-normative (compare the code and a structured
  `data.reason`, not `Debug`-formatted text); or declare journals private to the language that wrote them and drop
  the promise.

## Step 5: `examples/port`

Found while building the Go-to-Rust migration harness: a Go host whose controller is a Go script
served on its connection, a scripted editor model served by the same host, the Python parity worker
started by the runtime from `config.workers`, `verify.require ["parity"]`, and the two-process exit
test on SQLite. The exit test needed no change to `protocol/` or `core/`. Every entry below is
worked around in the example, and its README states the limits.

### Status of the earlier entries

Each entry was checked against the code as it stands after step 5, and against what the example needed.

| Entry | Status | What step 5 showed |
|---|---|---|
| 1. Tool specifications | Open, confirmed | The Go controller calls `capture_go`, `parity` and the `workspace.*` tools by name. The decide request still carries no tool specifications, and the capabilities of version 1 include none for them. Controller and composition share Go constants (`harness.CaptureTool`, `harness.ParityTool`) as the workaround. A worker controller would have no workaround at all. |
| 2. `verify.require` | Open, confirmed | The host writes `coding.Require(harness.ParityTool)` and the controller runs the same constant. The controller cannot read the requirement it must meet. |
| 3. Per-run options in `Agent` | Open, confirmed (Rust) | `reins_core::agent::Agent` is unchanged. The Go binding has a public path, `Agent.RunConfig` then `Client.Start` with an adjusted configuration; the example needs only a host-chosen run ID, which `Agent.StartWith` gives (P4, resolved). |
| 4. `Agent::shutdown` | Resolved in step 5 | The exit test's `closed` variant ends process A cleanly. B resumes at once with the same result as after a `SIGKILL`: a run that awaits approval holds no lease. |
| 5. Listing and read at a revision | Open, confirmed | The controller reads the base sources from the task's workspace before it forks a trial. It relies on nothing writing there, and `apply_patch`'s base hashes catch a change if one happens. |
| 6. Factory errors and `data.path` | Resolved in step 5 | Not exercised by the example. |
| 7. Read-only tool set | Open, confirmed | `Toolbox::read_only_tools` is unchanged. The Go binding names built-in tools one by one (`tools.Builtin(tools.Read, tools.List, ...)`), which avoids the problem for its hosts. |
| 8. Revisions per run | Open, confirmed | The state directory keeps one object store per run (`<state>/workspaces/runs/<run>/`). The example delivers the verified diff, not a revision, so it is not affected. |
| 9. Listing with metadata | Open, confirmed | `workspace.list` is bounded (`max_entries`) but returns paths only. The controller reads every file under `go/` and `rust/` (at most 1 MiB each, refusing a truncated one) because it cannot learn sizes first. |
| R1, R2, R4 | Open | Not exercised, except the default of R4: the example uses no host policy and no live adapter in its tests. |
| R3 | Partly resolved in step 5 | The controller receives `unknown_outcome` as it is (`Tool::restricts_errors`); the effect is still recorded as failed, not reconciled. Not exercised by the example. |
| R5 | Resolved in step 5 | The harness passes `--allow-env-from` for the toolchain variables its parity worker copies (`GOCACHE`, `GOPATH`, `GOMODCACHE`, `CARGO_HOME`, `RUSTUP_HOME`). |
| G1 | Open, confirmed | `harness.Options.Store` reaches the runtime as `--store`. The two processes share the store file, not a setting of the run. |
| G3 | Open, confirmed | The host serves only a script and offers `reins.ScriptCapabilities` (set by hand in the harness; `Connect` now offers it by default for a connection that serves only scripts). |
| G2, G4-G8 | Open | Not exercised (the example's script runs in Go only, so G8 does not arise). |

### P1. Workers cannot read or create artifacts

* **Needed:** `parity` compares against the baseline that `capture_go` produced: 22 cases here,
  thousands in a real corpus. The protocol's own example passes it as an artifact reference
  (`fixtures/valid/adapter/InvokeRequest/tool-with-workspace.json`: `"baseline": "art_12"`;
  `fixtures/valid/common/ToolSpec/parity.json` types it as a string). A worker has no operation to
  read `art_12`. Section 5.4 says only the runtime and linked adapters create artifacts.
* **Who:** tool workers whose results feed later calls (baselines, corpora, build outputs).
* **Workaround:** the baseline travels inline. The controller passes the whole `capture_go` value
  to every `parity` call. It appears in the arguments of each call and in its `tool.started` event,
  where the runtime replaces payloads over 64 KiB with `args_ref`. The 16 MiB line limit bounds the
  corpus. The worker recomputes the baseline's digest to make sure it is the capture.
* **Proposed fix:** a negotiated worker capability `artifacts`. With it, a worker may send
  `artifact.put` (content of kind `json` or `text`, scoped to the run of the call) and `artifact.get`
  (by reference, for artifacts of that run) on its connection while a call is in flight. Arguments
  then carry references, as the fixtures already show. Until then, the fixtures should say that a
  worker cannot dereference `art_12`, or use an inline value.

### P2. A worker tool's isolation is the worker's own claim

* **Needed:** `isolation` (section 10.12) is the isolation a tool requires, and the runtime disables
  what it cannot provide. For a worker tool, the commands run in the worker, which the runtime
  starts as a plain process with a cleared environment (`runtime/src/worker.rs`).
* **Who:** runtimes that host workers running untrusted code. The parity worker runs model-written
  Rust.
* **Workaround:** the parity worker declares `process` and provides it itself: its own process
  group, an empty environment, a time limit and an output cap per program under test. A worker that
  declared `sandbox` would pass the engine's isolation check wherever `unshare` works, but nothing
  would contain it.
* **Proposed fix:** the runtime starts a worker through the executor at the strictest isolation its
  tools declare (`sandbox` means the worker itself runs in the sandbox), or refuses a worker tool
  whose isolation it does not enforce with `isolation_unavailable`. Section 10.12 should say which.

### P3. Only Rust can apply a verified diff

* **Needed:** the plan's "the host receives the verified diff and chooses whether to apply it". The
  Go host applies the run's diff to a copy of the project.
* **Who:** hosts in every language but Rust.
* **Workaround:** `examples/port/harness/apply.go` reimplements the text part of the verified-diff
  format: the `reins-diff` and `reins-file` lines, base digests checked before anything is written,
  result digests checked before files are renamed into place, paths confined, links refused. Rust
  hosts have `reins_tools::VerifiedDiff::apply_to`. The format is specified only in
  `adapters/tools/README.md`, not in the protocol.
* **Proposed fix:** specify the verified-diff format in the protocol, with fixtures, and give each
  binding an applier (`reins.ApplyVerifiedDiff(dir, content)` in Go), tested against the same
  fixtures.

### P4. The Go `Agent` cannot start a run with a host-chosen ID (resolved in step 5)

* **Needed:** `start` with `run` (section 8.3). The exit test needs one run ID in both variants and
  in both processes, and a host that retries a lost `start` reply needs it too.
* **Who:** Go hosts that use the `Agent` layer.
* **Resolution:** an omission of the binding, not a missing primitive: `Agent.StartWith(ctx, task,
  StartOptions{Run: id})` starts a run with the host's ID (`agent_test.go`,
  `TestAgentStartsARunWithTheHostsID`), and `harness.Start` uses it instead of repeating
  `Agent.Start` with `Agent.RunConfig`, `Agent.Connect` and `Client.Start`.

### P5. Effect records are visible only in the store

* **Needed:** the exit test's check that each patch was applied exactly once uses the effect
  records' started mark (section 10.3) as well as the events.
* **Who:** tests and operators who audit exactly-once execution.
* **Workaround:** the test reads the `effects` table of the store file with Python's `sqlite3`,
  read-only, using the layout that `adapters/sqlite/README.md` documents. Rust hosts can call
  `SqliteStore::effects`.
* **Proposed fix:** none in the protocol. The events carry the same facts (`tool.started`,
  `tool.completed`, `effect.reconciled`), and the store layout is documented.

### P6. A process cannot take over a run whose owner is known to be dead

* **Needed:** `-resume` after a host was killed while its run was running. The dead process's runtime holds the
  run's ownership lease until it expires (60 s by default), and nothing tells a new process that the owner is
  gone.
* **Who:** hosts that recover runs after a crash, and supervisors that restart them.
* **Workaround:** `examples/port/main.go` `resumeWhenFree` calls `resume` again every 250 ms while the answer is
  `conflict` with `run_owned`, within `-timeout`, and the command has a `-lease-ms` flag so that tests can shorten
  the runtime's lease (`TestKillTheHostAtOtherPoints` uses 3 s). Entry 4 covers the lease of a clean shutdown,
  which is now released at once; a killed process cannot release anything.
* **Proposed fix:** a forced `resume` (with `data.reason` naming why the caller knows the owner is dead), or a
  short heartbeat lease that live owners renew, so that recovery after a crash takes seconds without polling.

### P7. A trial workspace cannot be discarded, and a finished run's workspaces are never reclaimed

* **Needed:** the plan's `async with ctx.workspace.trial(patch) as trial:` (section 2), a fork that lives only as
  long as one attempt, and the reclaiming of a run's workspaces once its result is delivered.
* **Who:** controllers that try several candidates (the migration harness forks once per attempt), and
  operators of long-lived runtimes.
* **Workaround:** the example lives with it. The controller forks the base for every attempt with
  `workspace.fork` and never discards the fork: after the example run `ws_1`, `ws_2` and `ws_3` remain under `<state>/workspaces/runs/port-ini/`, and
  the exit test relies on both trials' files staying there. Nothing removes a finished run's workspaces or its
  store records (the `Store` trait has no delete or retention operation either).
* **Proposed fix:** a `workspace.discard` tool (or a trial-scoped fork that ends with its controller step), and a
  retention setting of the runtime for the workspaces and records of final runs.

### P8. Context builders, verifiers, observers and stores cannot be served by a host or a worker

* **Needed:** plan section 3 lists the context builder, the verifier, the session store and the observer among
  the building blocks developers can replace, and section 4 says other languages reach the engine through the
  runtime.
* **Who:** hosts and workers in every language but Rust.
* **Workaround:** a host serves only controllers, tools, models and policies (`HostProvides` in
  `protocol/schema/host.schema.json`, closed), and a worker only controllers, tools and models; the names
  `context:`, `verifier:` and `observer:` are reserved for extension points inside the runtime (protocol
  section 7), and the store is a setting of the runtime process (G1). A Go host builds its context inside its
  controller (the port's controller assembles the editor's chat request itself), checks results with a served
  tool whose evidence the built-in gate reads (`parity`), reads events with `subscribe` instead of observing, and
  chooses between the runtime's `memory` and `sqlite:` stores.
* **Proposed fix:** negotiated capabilities that let a host or a worker serve a context builder and an observer
  (a verifier is already reachable as a tool plus `verify.require`); a store served over the wire is better left
  to the HTTP transport of step 7, since every operation of the engine depends on it.
