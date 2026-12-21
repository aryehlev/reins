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
Step 6 is the Python and TypeScript bindings, workers in several languages, the MCP adapter
(`adapters/mcp/`) and the conformance suite (`conformance/`); it rechecked the binding entries in two
more languages (see "Step 6" below). Step 7 is the HTTP binding and remote workers, the clients of the three
bindings over HTTP, a controller and tools written in Ruby from the specification alone (`examples/raw/`), the
release tests and the benchmarks (see "Step 7" below). None of the open entries blocks an exit test of the plan
through week 12. Step 8 closes the roadmap in four phases, which together make protocol revision 1.4; its first
phase (contracts, deadlines and the lease plane) resolved R1, R3, R4, G4, G8, H2, H4, H5, H6 and H7, and recorded
P5, S2 and S3 as by design (see "Step 8, phase 1"); its second phase (workspaces across runs, verified diffs,
retention and ownership) resolved 5, 7, 8, 9, G1, P3, P6, P7, H1 and H3 (see "Step 8, phase 2"); its third
phase (child runs and contained processes) resolved P2, S7 and G7 (see "Step 8, phase 3"); its fourth phase
(what peers see and serve) resolved 1, 2, 3, G2, G3, P1, P8, S1, S4 and S5 (see "Step 8, phase 4" at the end).
No entry is open. What stands between the code and a release are steps only the owner can take, listed in
[`docs/releasing.md`](releasing.md).

## Step 4: `reins-coding`

### 1. Controllers cannot learn the run's tool specifications (resolved in step 8)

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
* **Resolved in step 8** (phase 4, protocol revision 1.4, sections 3.3, 6.1 and 6.8): a controller that
  negotiates the capability `run_info` finds `run_info` in every decide request of its run: the specifications
  of the run's tools as the runtime resolved them, in the order of `config.tools`, the chat features of each
  model role, `verify`, `grants` and the controller's `options`. It carries no credential, is bounded by the
  runtime setting `controllers.run_info_bytes` (2 MiB by default; a `start` whose `run_info` would be larger
  fails with `validation_failed`, `data.reason` `too_large`), is never stored, and a script does not journal
  it. In Rust, `DecideCall::run_info` carries it, and a run-aware factory (`RunControllerFactory`, registered
  with `EngineBuilder::run_controller_factory`) builds a run's controller from a `ControllerSetup` (the
  options, the run, the tools the engine resolved and the role features), after the tools are resolved;
  `reins_coding::register_run_aware` registers `coding.repair` and `coding.review` that way, so a tool that
  exists for one run only becomes a check of that run. The Rust script reads it with `ScriptContext::run_info`
  and `tools`; the bindings with Go `DecideCall.RunInfo` and `ScriptContext.RunInfo()`, Python `call.run_info`
  and TypeScript `call.runInfo`. Tested by `core/tests/run_info.rs` (`run_info_lists_exactly_the_runs_tools`,
  `run_aware_factory_sees_per_run_tools`, `the_store_never_holds_run_info`,
  `run_info_after_recovery_describes_the_new_resolution`),
  `coding/tests/adversarial.rs::run_aware_repair_uses_the_runs_check_tool`,
  `runtime/tests/provide.rs::run_info_describes_the_run_to_a_controller_that_negotiated_it`,
  `core/tests/script.rs::a_script_served_by_the_engine_reads_the_runs_run_info`, and the scenarios
  `host-extensions-run-info`, `host-extensions-run-info-not-negotiated` and `workers-run-info` in all four
  runners.

### 2. Controllers cannot see the run's verification requirement (resolved in step 8)

* **Needed:** the loop runs checks after each attempt and should run exactly the checks whose evidence
  the engine's gate (`config.verify.require`) will demand.
* **Who:** in-process and worker controllers that finish runs with `verify.require`.
* **Workaround:** the loop's checks and `verify.require` are written from one list (`Repair::configure`,
  `CodingAgent`); per-task checks travel in the controller input (`checks`). When the gate still
  rejects a `finish`, the loop reads the names from `data.missing` of the `verification_failed`
  event (capability `verify`), runs those checks once and finishes again.
* **Proposed fix:** include `verify.require` in the `start` event (or in a capability-gated member of
  the decide request), so a controller can plan its checks instead of learning them from a rejection.
* **Resolved in step 8** (phase 4, with entry 1): `run_info.verify` is the run's `config.verify`, so a
  controller that negotiated `run_info` plans its checks from the requirement. `ControllerSetup::verify_require`
  gives it to a run-aware factory: `coding.repair` built by `register_run_aware` adds each name of the gate
  whose evidence one of the run's tools produces to its checks. The Rust script reads it with
  `ScriptContext::verify_require`, Go with `RunInfo.VerifyRequire`, Python with `RunInfo.verify_require()` and
  TypeScript with `runInfoVerifyRequire`. The `verification_failed` event (capability `verify`) still names
  what is missing when a `finish` is rejected. Tested by
  `coding/tests/adversarial.rs::run_aware_repair_uses_the_runs_check_tool` and the run-info scenarios above.

### 3. The `Agent` layer has no per-run controller options (resolved in step 8)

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
* **Resolved in step 8** (phase 4, Rust API, no protocol change): `AgentConfig::controller_factory` (a
  `RunControllerFactory` registered under the agent's name) and `AgentConfig::controller_options`;
  `Agent::start_with(task, StartOptions)` starts one run with its own ID, its own controller options and
  evidence names added to the agent's `verify.require`; `Agent::start_config` takes a whole `RunConfig` of
  the agent's own controller and refuses any other (`validation_failed`, `data.path` `/config/controller`).
  `CodingAgent::start` now passes the detected checks through `start_with` instead of starting the run
  itself. Tested by `core/tests/agent.rs` (`start_with_passes_per_run_options_to_the_factory`,
  `start_with_require_extends_the_gate`, `start_config_refuses_another_controller`).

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

### 5. No listing or read of a workspace at a revision (resolved in step 8)

* **Needed:** `RepoContext` would describe the repository at the run's base revision, so the system
  prompt stays the same for the whole run (stable prompts keep a provider's prompt cache valid).
* **Who:** context builders (in process; they run in the host).
* **Workaround:** the map and the rules files are read from the workspace as it is at each model call
  (`Workspace::list` and `read_limited`). The section changes when the model adds, removes or resizes
  files.
* **Proposed fix:** `Workspace::list_at(revision)` and `Workspace::read_at(revision, path)`, with a
  default that fails with `not_found` for implementations that keep no history. Directory workspaces
  already keep content-addressed revisions, so both are cheap there.
* **Resolved in step 8** (phase 2): `Workspace::read_at(revision, path, limit)` and
  `Workspace::list_entries(at, prefix, limit)` (see entry 9), whose defaults serve the current revision only;
  `MemoryWorkspace` and `reins-tools`' `DirWorkspace` serve every revision they stored. The tools
  `workspace.read` and `workspace.list` take a `revision` argument. `RepoContext` builds its map and reads the
  rules files at the run's base revision, so its section of the system prompt stays the same while the model edits
  files (`coding/README.md`; `adapters/tools/tests/across_runs.rs::read_at_past_revision_after_the_file_changed`).

### 6. Controller factory errors lost `data.path` (resolved in step 5)

* **Needed:** a factory that validates `config.controller.options` against a schema reports where the
  options are wrong (`data.path`, as every other `validation_failed` does).
* **Who:** in-process controllers registered with `EngineBuilder::controller_factory`.
* **Was:** the engine wrapped the factory's error into a new `validation_failed` (`data.stage`
  `config`) whose `data` held only `stage` and `reason`.
* **Resolved:** the engine's error keeps the factory's JSON pointer, made relative to the params
  of `start` (`/max_repairs` becomes `data.path` `/config/controller/options/max_repairs`, and `""`
  becomes `/config/controller/options`; protocol 1.3 states that base, section 4.3), and carries the factory's whole error as `data.cause`; a factory
  error without a pointer gives no `data.path` (`core/tests/extensions.rs`,
  `coding/tests/adversarial_options.rs`). `reins-coding` still names the option in its messages
  ("option /max_repairs: ..."), not as a workaround but so that a message reads on its own: many
  reasons (a name that is not valid, say) do not name the option.

### 7. No read-only tool set in `reins-tools` (resolved in step 8)

* **Needed:** the reviewer's toolbox: tools whose only effect is `fs.read`.
* **Who:** hosts assembling read-only agents from `reins-tools`.
* **Workaround:** `Toolbox::read_only_tools()` also returns the git tools and `check`, which declare
  `exec`, so `ReviewAgent` takes `Toolbox::workspace_tools()` and keeps `workspace.read`,
  `workspace.list`, `workspace.search` and `workspace.diff` by name (and the reviewer refuses any
  offered tool that declares more than `fs.read`).
* **Proposed fix:** a `Toolbox::fs_read_tools()` (or a filter by effect class), and a note on
  `read_only_tools` that it means "does not change the workspace", not "effect `fs.read` only".
* **Resolved in step 8** (phase 2): `Toolbox::fs_read_tools()` returns the four tools that only read the
  workspace's content (`workspace.read`, `list`, `search`, `diff`), and `Toolbox::tools_declaring_only(&classes)`
  the tools whose declared effects are all among the given classes. `ReviewAgent` takes `fs_read_tools()`
  instead of picking tools by name ([`adapters/tools/README.md`](../adapters/tools/README.md)).

### 8. Revisions belong to one run (resolved in step 8)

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
* **Resolved in step 8** (phase 2, protocol revision 1.4, section 10.10), with the shared object store: a
  revision names content (`reins_core::workspace::tree_revision`, the same in every run and in `reins-tools`),
  and `DirWorkspaces` keeps one object store per root (`<state>/roots/<key>/`) shared by the runs of that root,
  each run keeping markers of the revisions it uses. A run can diff, read and list a revision of another run of
  the same root; a revision of another root is `not_found` with `data.revision`
  (`adapters/tools/tests/across_runs.rs`), and a review `from` the base revision of a coding run succeeds
  (`coding/tests/review.rs::a_review_from_the_base_revision_of_another_run_shows_its_change`). With
  `OpenWorkspace.source` (`RevisionSource { run, workspace, revision }`) a provider opens a workspace from a
  revision of another run (`DirWorkspaces` and `MemoryWorkspaces`; `reins_core::testing::workspace_suite`
  checks it, and recovery reopens it from `WorkspaceRecord.source`). A `start` cannot name a source yet: it is
  a Rust API of the workspace provider, with no member on the wire.

### 9. No listing with metadata, and no bounded listing (resolved in step 8)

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
* **Resolved in step 8** (phase 2): `Workspace::list_entries(at, prefix, limit)` returns a `Listing` of
  `EntryInfo` (path, `EntryKind`, size) and `truncated`, at most `limit` entries (1 to 100 000), read from
  metadata or the manifest without opening a file (`adapters/tools/tests/across_runs.rs::list_entries_reads_no_file`,
  `::listing_100k_files_stops_at_limit`); `workspace.list` takes `details` and returns each file's `kind` and
  `size`. `RepoContext`'s map uses it.

## Step 5: `reins-runtime`

Found while building the runtime process on the public API of `reins-core` and `reins-protocol`. None of them
blocks the runtime; each is worked around as described, and `runtime/README.md` documents the behaviour.

### R1. No error for "the runtime's settings forbid this configuration" at `start` (resolved in step 8)

* **Needed:** refusing a run configuration whose model binding sets `base_url` to an endpoint the runtime's
  settings do not list (`models.allow_endpoints`), with an error a host can act on.
* **Who:** `reins-runtime`, and any runtime that guards its own credentials.
* **Workaround:** `start` fails with `denied`, `data.path` at the option (for example
  `/config/models/coder/options/base_url`) and `data.reason` `endpoint_not_allowed`, without `data.source`: the closed
  registry has no `permission_denied`, `denied` documents only the sources `policy`, `host`, `grants` and
  `previous`, and section 8.3 does not list `denied` among the errors of `start`.
  The same holds for the other refusals of the runtime's allowlists (R5): `data.reason` `key_env_not_allowed`
  (a credential variable a binding may not send where it points) and `env_not_allowed` (a worker's
  `{"from": NAME}` that `workers.allow_env_from` does not list).
* **Proposed fix:** list `denied` among the errors of `start` with a new `data.source` value `settings` (additive
  in the specification and the error data table), or a dedicated code.
* **Resolved in step 8** (protocol revision 1.4, sections 4.3 and 8.3): `denied` at `start` carries
  `data.source` `settings`, `data.reason` and `data.path`, a pointer into the params of `start`, and no run is
  created; the description of `start` in `openapi.yaml` says so. The runtime produces the reasons
  `endpoint_not_allowed`, `key_env_not_allowed`, `env_not_allowed` and `process_workers_not_allowed`; the fifth
  that the specification lists, `remote_worker_not_allowed`, came with the per-principal worker scopes of H3 in
  phase 2 (`runtime/tests/http_tenants.rs::remote_workers_outside_the_list_are_denied_by_settings`). Tested by
  `runtime/tests/http.rs::a_start_the_settings_do_not_allow_is_denied_naming_the_settings_as_its_source`,
  `runtime/tests/allowlist.rs`, the fixture `valid/common/ErrorReply/denied-settings.json` and the conformance
  scenario `http-start-denied-settings` (all four runners).

### R2. Call IDs are unique per run, but a host connection serves many runs (resolved in step 7)

* **Needed:** an `invoke` `id` that is unique on a connection that carries the calls of several runs, and that a
  host can match with the `call` of events and evidence.
* **Who:** every host that serves tools, models or policies (section 8.12).
* **Workaround:** the engine numbers calls per run (`call_1`, `call_2`, ...), so the runtime sends
  `<run>/<call>` as the `id` on the host connection (with `~<n>` appended should it ever repeat) and the bare
  call ID on worker connections, which serve one run. Events and evidence carry the bare call ID; a host
  correlates by the run prefix or by `effect`.
* **Proposed fix:** state in section 7 that the `id` of an `invoke` on a connection that serves several runs is
  `<run>/<call>`, or have the engine issue call IDs that are unique per store.
* **Resolved in step 7** (protocol revision 1.3): sections 7.3, 8.12 and 11.6 and `CallId` say that call IDs are
  unique within a run only, that the host connection's `invoke` ids are not call IDs and are not parsed, and that
  a leased `invoke` carries the bare call ID, the lease telling runs apart (see "Step 7" below, D1).

### R3. A tool cannot report `unknown_outcome` from `invoke` (partly resolved in step 5, resolved in step 8)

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
* **Resolved in step 8** (protocol revision 1.4, sections 8.14 and 10.3), without a new result type: when a call
  of a tool that is not idempotent fails during the call with `unknown_outcome`, the engine reconciles at once,
  as after a restart, within what is left of the call's deadline (`Tool::reconcile_within`, whose token says
  why the engine stopped waiting), and records `effect.reconciled`. `applied` completes the call with the
  output reconciliation found, checked like a returned one; `not_applied` ends it with a retryable
  `tool_failed` and does not execute it again; `unknown` gives `unknown_outcome` with `data.effect` and
  `data.cause`, the error that interrupted the call. The reconcile commit replaces the `tool.failed` commit.
  Idempotent tools and recovery after a restart are unchanged. Tested by `core/tests/recovery.rs`
  (`a_tool_that_loses_its_process_is_reconciled_at_once` and five more), the crash-matrix case `unknown_in_call`
  (`core/tests/crash_matrix.rs`), `runtime/tests/workers.rs::a_worker_that_exits_mid_call_reconciles_unknown_in_call`,
  `runtime/tests/remote_workers.rs::an_expired_lease_reconciles_unknown_in_call`,
  `adapters/mcp/tests/engine.rs::a_server_that_dies_during_a_call_is_reconciled_as_unknown`, and the tool
  `text.crash` (a Python worker that exits during the call) in the conformance scenarios `workers-tool-workers`
  and `workers-remote-tools`.

### R4. `Policy::decide` has no deadline and no cancellation (resolved in step 8)

* **Needed:** the `deadline_ms` of a policy query sent to the host should be the time the engine actually waits.
* **Who:** host-served policies (`config.policy` of kind `host`).
* **Workaround:** the runtime sends `config.deadlines.decide_ms` (default 30000) as the query's `deadline_ms`;
  the engine races the call against its own deadline and the run's cancellation and drops it, which the runtime
  turns into a `cancel` notification.
* **Proposed fix:** pass the deadline (and a `CancelToken`) to `Policy::decide`, as `ToolCall` and `ModelCall`
  do.
* **Resolved in step 8** (protocol revision 1.4, section 7.8): `Policy::decide_within(query, deadline_ms,
  cancel)` in `core/src/policy.rs` (the default calls `decide`). The engine always calls it, with the time it
  waits (the decide deadline, or less when `max_elapsed_ms` has less left) and a token cancelled with the run.
  The runtime sends that time as the query's `deadline_ms` and sends `cancel` for the query when the engine
  stops waiting; a late reply is discarded and the query denies. Tested by
  `core/tests/deadlines.rs::a_policy_is_given_the_time_the_engine_waits`, `::a_policy_query_is_cancelled_with_its_run`
  and `runtime/tests/served.rs::a_host_policy_is_told_the_time_the_engine_waits_and_a_query_given_up_is_cancelled`.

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

### G1. The store is a setting of the runtime process, not of a run (resolved in step 8)

* **Needed:** the plan's `reins.New(reins.Config{..., Store: ...})`: an agent that chooses where its runs are kept.
* **Who:** every binding's composition layer.
* **Workaround:** `start` (section 8.3) and the run configuration (`config.schema.json#RunConfig`) have no store;
  the runtime opens one store per process (`--store`, `runtime/README.md`, Settings). `reins.Config.Store` is
  therefore passed as `--store` to the runtime the agent starts, and an agent given an existing `Config.Client`
  together with a `Store` refuses to start runs instead of ignoring the setting.
* **Proposed fix:** none in the protocol: state in the plan that `Store` configures the runtime process, and keep
  one runtime per store.
* **Resolved in step 8** (phase 2, by specification): sections 8.3 and 9 of the protocol (revision 1.4) say that
  where runs are kept is a setting of the runtime process, not part of a run. The bindings keep passing
  `Config.Store` as `--store`.

### G2. What a host serves is fixed by its `hello` (resolved in step 8)

* **Needed:** an agent composed after its connection exists (`Config.Client`) whose loop, tools, models or policy
  are served by the host.
* **Who:** bindings that share one connection among several agents.
* **Workaround:** `provides` exists only in `hello` (section 3.2; section 8.12), and a second `hello` fails with
  `conflict` (`hello_repeated`). An agent that starts its own runtime registers everything it needs; an agent given
  a client checks that the client already serves its controllers, tools, models and policies and refuses
  otherwise, naming what is missing.
* **Proposed fix:** an additive host request (for example `provide`, with the members of `provides`) that adds
  named items to the connection, with the same duplicate checks as `hello`.
* **Resolved in step 8** (phase 4, protocol revision 1.4, section 8.15): with the host capability `provide`, the
  request `provide` adds, replaces and withdraws controllers, tools, models, policies, context builders and
  observers on a live pipe connection, all or nothing (`invalid_message` at the item, nothing changed), within
  the runtime's `host.max_*` bounds (the items of `hello` count). Later runs resolve what the connection then
  provides; a withdrawn item is missing for an active run (no request is sent for it), and a replaced tool keeps
  its earlier specification for a run that already resolved it. A remote worker changes what it serves by
  announcing again (section 11.6). The bindings: Go `Client.Provide` and `Client.Update`, Python and
  TypeScript `provide` and `serve`; an agent given a client that lacks its loop's controller or tools adds them
  when the client can, and refuses naming them otherwise. Tested by `runtime/tests/provide.rs`
  (`provide_is_atomic`, `withdrawn_tool_is_missing_for_an_active_run`, the `host.max_tools` bound, `provide`
  requests racing a `start`), `runtime/tests/remote_workers.rs::a_remote_worker_updates_what_it_serves_by_announcing_again`,
  the scenarios `host-extensions-provide` and `host-extensions-provide-not-negotiated`, and the bindings'
  end-to-end tests (`bindings/go/phase4_test.go::TestUpdateAddsAndWithdraws`,
  `bindings/python/tests/test_extensions_runtime.py`, `bindings/typescript/test/extensions-runtime.test.ts`),
  over pipes and over HTTP.

### G3. Capabilities are negotiated per connection, not per served controller (resolved in step 8)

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
* **Resolved in step 8** (phase 4, protocol revision 1.4, section 3.2): a served controller may declare the
  capabilities it handles (`ProvidedController.capabilities`) in a host's `provide`, a process worker's `hello`
  result or a remote worker's announcement, and the runs of that controller are governed by base ∪ (what it
  declares ∩ what the runtime listed), at resolution, at a lease and at recovery; a controller that declares
  nothing keeps the connection's set. A script next to a controller that uses `signal` therefore no longer takes
  `signal` away from it. The bindings send the declared sets of their `CapabilityDeclarer` controllers (Go) and
  of their scripts (all three) and check an agent's loop against `ControllerCapabilities(name)`
  (`controller_capabilities` in Python, `controllerCapabilities` in TypeScript). Tested by
  `runtime/tests/provide.rs::per_controller_sets_govern_their_runs`,
  `runtime/tests/workers.rs::a_process_worker_governs_each_controller_by_its_own_set`,
  `runtime/tests/remote_workers.rs::a_lease_checks_the_controllers_own_set`, the scenarios
  `host-extensions-controller-capabilities` and `workers-controller-capabilities`, and
  `bindings/go/phase4_test.go::TestPerControllerCapabilitiesAndRunInfo` with its Python and TypeScript twins.

### G4. A decide request does not carry its deadline (resolved in step 8)

* **Needed:** a `context.Context` for `Controller.Decide` that ends when the runtime stops waiting, as the context
  of a tool, model or policy invoke does (section 7.3, `deadline_ms`).
* **Who:** every host or worker that serves controllers.
* **Workaround:** the decide request (section 6.1) has no `deadline_ms`; the deadline is
  `config.deadlines.decide_ms` of the run, which the host does not see. The binding gives `Decide` a context
  without a deadline and cancels it when the runtime's `cancel` notification arrives (sections 2.2 and 7.5), which the
  runtime sends when the deadline passes.
* **Proposed fix:** an optional `deadline_ms` in the decide request, measured as in section 7.3.
* **Resolved in step 8** (protocol revision 1.4, sections 3.3, 6.1, 6.5, 10.3 and 11.6): the optional capability
  `deadline` permits `DecideRequest.deadline_ms`, the time the runtime waits for the reply; it is sent only when
  `deadline` was negotiated, and a request sent again differs from the first only in it. The engine computes it
  (`Controller::decide_within`, `DecideCall::to_request_within`); the runtime sends it to controllers served by
  the host, by a worker process (a resent request carries what is left) and by a remote worker (rewritten when
  the lease is granted). The three bindings offer `deadline` by default and end a served `decide` at it: Go
  `CapDeadline`, `DecideCall.DeadlineMS` and `Deadline`, with the handler's context deadline; Python
  `Capability.DEADLINE`, `DecideCall.deadline_ms`, `deadline` and `remaining()`; TypeScript
  `Capability.Deadline`, `DecideCall.deadlineMs` and `deadline`, with the handler's abort signal. Tested by
  `core/tests/deadlines.rs` (`decide_requests_carry_the_remaining_deadline`, `without_the_capability_no_deadline_is_sent`,
  `a_resent_request_differs_only_in_deadline_ms`),
  `runtime/tests/served.rs::a_host_controller_that_negotiated_deadline_is_told_the_time_the_engine_waits`,
  `runtime/tests/workers.rs::a_decide_resent_to_a_restarted_worker_carries_less_time`,
  `runtime/tests/remote_workers.rs::a_leased_decide_carries_the_time_left`, Go
  `TestServedControllerContextHasTheDecideDeadline`, Python `test_served_controller_is_cancelled_at_its_deadline`,
  TypeScript "served controller signal aborts at deadline", and the conformance scenarios
  `controller-decide-deadline` and `controller-decide-no-deadline`.

### G5. The specification's example `args_hash` is not the digest of its arguments (resolved in step 6)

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
* **Resolution (step 6, protocol revision 1.2):** the four examples now carry the real digest and quote new
  fixtures, `<name>-hashed.json`, that differ from the seven illustrative ones (the six above and
  `valid/adapter/PolicyQuery/command.json`, whose `args_hash` was not its digest either) in the digest alone; the
  seven stay, since a valid fixture never changes, and section 14 of the protocol lists them as illustrative.
  `protocol/tools/validate.py` now checks every `args_hash` next to an object `args` in the valid fixtures and the
  specification's examples (11 digests), and each language tests its digest against the hashed fixtures:
  `core/tests/digests.rs`, `bindings/go/internal/jsonx/jsonx_test.go`, `bindings/python/tests/test_json.py` and
  `bindings/typescript/test/json.test.ts`. The invalid fixtures that copy the old digest are invalid for another
  reason and were left as they are.

### G6. `unsubscribe` of a subscription that is over is not specified (resolved in step 7)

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
* **Resolved in step 7** (protocol revision 1.3): section 8.5 says so, and the HTTP clients of the three bindings
  answer `unsubscribe` of their ended event streams by the same rules (see "Step 7" below, client gap b).

### G7. Go cannot tell that a script waits on something other than its context (resolved in step 8)

* **Needed:** the Rust script controller's check that a script awaited only its context
  ("the script awaited something other than its context", `core/src/script.rs`), which turns a script that
  waits on the outside world into an immediate `internal` error.
* **Who:** the Go script controller (a limit of the language, not of the protocol).
* **Workaround (before step 8):** none that is reliable: a Go script runs on a goroutine that the controller cannot
  inspect, so a script that blocks on a channel, a lock or the network holds its decide request until the
  runtime's decide deadline cancels it (see G4), and the run fails with `controller_failed` (`deadline_exceeded`).
* **Proposed fix:** none in the protocol.
* **Resolution (step 8, phase 3; Go binding only, a heuristic):** `ScriptController.WithBlockedLimit(d)`
  (`bindings/go/script.go`, `bindings/go/scriptwatch.go`). While a decision runs longer than 10 ms, a watcher
  samples the goroutine dump (`runtime.Stack`); when the script's goroutine and every live goroutine it created
  stay parked for the limit, the decide call fails with `internal` and `data.reason` `awaited_outside`
  (`ScriptAwaitedOutside`), naming the wait ("it was blocked in `chan receive` for 1s"). The limit is bounded:
  `DefaultBlockedLimit` 1 s, clamped into `MinBlockedLimit` 10 ms to `MaxBlockedLimit` 10 min, and 0 turns the
  detection off. It is a heuristic over the dump, not the Rust check: a goroutine whose creator has ended is no
  longer known as the script's, a dump over 16 MiB or in a format the binding cannot read detects nothing (the
  decide deadline applies as before), and the parked goroutine is not stopped (Go cannot stop one). Tests:
  `bindings/go/script_blocked_test.go` (`TestBlockedScriptFailsPromptly`, `TestComputingScriptIsNotBlocked`,
  `TestWaitingOnAComputingChildIsNotBlocked`, `TestBlockedAfterJournaledSteps`, `TestZeroLimitDisables`,
  `TestDumpParser`, `TestDumpFormatOfThisToolchain`).

### G8. The script journal is a cross-language contract that only `core/src/script.rs` specifies (resolved in step 8)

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
  (since step 9 one ASCII-only quoting rule in every language, `jsonx.Quote` in Go, because `Debug` changed between
  two Rust toolchains). Evidence whose `workspace` and `revision` are not both present was read by Rust and dropped by Go,
  until `reins_protocol::common::BoundEvidence` refused it as the schema does (step 5).
* **Proposed fix:** either specify the journal in the protocol (state layout, entry shapes, the argument digest,
  the size measure) with fixtures, and make the error messages non-normative (compare the code and a structured
  `data.reason`, not `Debug`-formatted text); or declare journals private to the language that wrote them and drop
  the promise.
* **Resolved in step 8** (protocol revision 1.4, section 6.8, new), the first of the two proposals: the
  specification defines the layout of a script's `state` (`journal`, `pending`; schemas `ScriptState`,
  `JournalEntry`, `JournalPending`), the `args` digest (RFC 8785 and SHA-256; an `input` hashes `{"prompt"}`
  and its `"schema"` when it has one), replay from the start, custom events of the last step only, errors with
  code `internal` and a structured `data.reason` (`not_deterministic` with `step`, `unexpected_event`,
  `bad_journal`, `bad_arguments`, `awaited_outside`, `journal_limit` with `limit` and `size`), and a bound on
  the RFC 8785 length of the state (1 MiB by default, clamped into 1 KiB to 8 MiB). Messages are for people;
  programs compare the code and `data.reason`. `protocol/fixtures/journal/` holds 20 conversations of the
  reference script `journal-echo` and 14 digest cases (manifest member `journal`), checked by
  `protocol/tools/validate.py`. `core/src/script.rs` is the reference implementation, and every script
  controller replays every conversation: `core/tests/script_fixtures.rs`, `bindings/go/script_fixtures_test.go`,
  `bindings/python/tests/test_script_fixtures.py` and `bindings/typescript/test/script-fixtures.test.ts`. Each
  binding gained `input` with a schema (Go `ScriptContext.InputWith`) and a configurable journal limit. The
  journal entries of `spawn` and `join` (section 6.8.9) are reserved for phase 3.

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
| Step 8 | Every entry of this table resolved or settled | R1, R3, R4, G4 and G8 in phase 1; 5, 7, 8, 9 and G1 in phase 2; G7 in phase 3; 1, 2, 3, G2 and G3 in phase 4. For the example: P3 (phase 2) gave it the Go binding's verified-diff applier, P6 (phase 2) ends `run_owned` at once after a kill on the same machine, and P1 (phase 4) lets its parity worker read the baseline by reference (`baseline_ref`) when the runtime negotiates `artifacts`. |

### P1. Workers cannot read or create artifacts (resolved in step 8)

* **Needed:** `parity` compares against the baseline that `capture_go` produced: 22 cases here,
  thousands in a real corpus. The protocol's own example passes it as an artifact reference
  (`fixtures/valid/adapter/InvokeRequest/tool-with-workspace.json`: `"baseline": "art_12"`;
  `fixtures/valid/common/ToolSpec/parity.json` types it as a string). A worker has no operation to
  read `art_12`. Section 5.4 says only the runtime and linked adapters create artifacts.
* **Who:** tool workers whose results feed later calls (baselines, corpora, build outputs).
* **Workaround** (until phase 4 of step 8, and still when `artifacts` is not negotiated): the baseline
  travels inline. The controller passes the whole `capture_go` value
  to every `parity` call. It appears in the arguments of each call and in its `tool.started` event,
  where the runtime replaces payloads over 64 KiB with `args_ref`. The 16 MiB line limit bounds the
  corpus. The worker recomputes the baseline's digest to make sure it is the capture.
* **Proposed fix:** a negotiated worker capability `artifacts`. With it, a worker may send
  `artifact.put` (content of kind `json` or `text`, scoped to the run of the call) and `artifact.get`
  (by reference, for artifacts of that run) on its connection while a call is in flight. Arguments
  then carry references, as the fixtures already show. Until then, the fixtures should say that a
  worker cannot dereference `art_12`, or use an inline value.
* **Resolved in step 8** (phase 4, protocol revision 1.4, sections 7.10, 8.11, 8.16 and 11.6): with the capability
  `artifacts`, a call in flight reads artifacts (`artifact`, in pages) and creates them (`put_artifact`, kinds
  `json`, `text`, `log` and `binary`): a process worker with worker requests on its pipe, a remote worker with
  the lease steps `artifact_read` and `artifact_put`, a host-served tool with the host operations. A call may
  read the references its request carries (at most `artifacts.call_reads` of them) and what it put; a decide
  request's references can be read, never put. Puts are bounded by the runtime's `artifacts.*` settings, and a
  worker connection has at most 16 artifact requests served at once. The bindings expose the call's artifacts
  (Go `ArtifactsFrom(ctx)` with `Put`, `PutArtifact`, `Read` and `ReadAll`; Python and TypeScript
  `call.artifacts`). `examples/port`'s parity worker now puts the baseline once and passes `baseline_ref`
  when the runtime negotiates `artifacts`, and still passes it inline otherwise
  (`examples/port/harness/worker_test.go::TestParityWorkerBaselineByReference`). Tested by
  `runtime/tests/workers.rs::worker_artifact_requests_follow_the_call_in_flight`,
  `runtime/tests/remote_workers.rs::a_leased_tool_call_puts_and_reads_artifacts_and_a_decide_lease_only_reads`,
  `runtime/tests/served.rs::a_host_tool_puts_an_artifact_during_its_call`,
  `runtime/tests/lease_restart.rs::a_crash_at_the_artifact_put_of_a_leased_call_loses_nothing_the_worker_was_told`,
  and the scenarios `host-extensions-put-artifact` and `workers-artifacts`.

### P2. A worker tool's isolation is the worker's own claim (resolved in step 8)

* **Needed:** `isolation` (section 10.12) is the isolation a tool requires, and the runtime disables
  what it cannot provide. For a worker tool, the commands run in the worker, which the runtime
  starts as a plain process with a cleared environment (`runtime/src/worker.rs`).
* **Who:** runtimes that host workers running untrusted code. The parity worker runs model-written
  Rust.
* **Workaround (before step 8):** the parity worker declares `process` and provides it itself: its own process
  group, an empty environment, a time limit and an output cap per program under test. A worker that
  declared `sandbox` would pass the engine's isolation check wherever `unshare` works, but nothing
  would contain it.
* **Proposed fix:** the runtime starts a worker through the executor at the strictest isolation its
  tools declare (`sandbox` means the worker itself runs in the sandbox), or refuses a worker tool
  whose isolation it does not enforce with `isolation_unavailable`. Section 10.12 should say which.
* **Resolution (step 8, phase 3):** both halves of the proposal, and section 10.12 says which applies where.
  * *Process workers are contained by the runtime.* `reins_tools::launch` is a resident launcher (the runtime's
    own binary, which calls `reins_tools::launch::dispatch()` first): every worker, MCP server and command of a
    built-in tool is started through it, in a process group of its own that ends when the runtime ends, with
    `workers.limits` and `tools.limits` (`memory_mb`, `cpu_seconds`, `open_files`, `file_size_mb`, applied before
    the program runs). A worker whose tools declare `sandbox`, where the launcher's sandbox works (Linux, user
    namespaces), answers `hello` at `process`, is started again in the sandbox and must answer `hello` the same
    way; the runtime remembers it (`SANDBOX_MEMO`, 256 command lines) and starts it there at once next time. The
    sandbox (`reins_tools::sandbox`, `--sandbox-exec`) has no network, its own PID namespace, a file system
    read-only outside the call's workspaces (for a worker: the workspace directory of its own run and that run's
    local root), a private temporary directory, the home directory and the session sockets under `/run`,
    `/var/run` and `XDG_RUNTIME_DIR` hidden, the session variables removed, and no gain of privileges. The whole
    worker is sandboxed, so it loses the network for all of its tools.
  * *Tools of the host and of remote workers are the peer's claim.* `Tool::contained` (`reins-core`) says which
    levels a tool's own process provides; with `isolation.peer_claims` `refuse` (`--isolation-claims refuse`) a
    host or remote tool that declares `process` or `sandbox` is disabled with `isolation_unavailable` and
    `data.reason` `not_contained` (the default `accept` keeps revision 1.3's behaviour). The reasons `machine` and
    `workspace` tell the other causes apart (section 4.3).
  * Tests: `runtime/tests/containment.rs` (the sandbox restart and its memo, a changed `hello`, a sandboxed
    worker writing only its own run's workspaces and reaching no runtime socket, the limits of workers and MCP
    servers, limits without a launcher refused), `adapters/tools/tests/launch.rs` and `tests/sandbox.rs`
    (custom harnesses; the sandbox tests skip, saying so, where user namespaces are not available, and fail
    instead under `REINS_REQUIRE_SANDBOX=1`), `core/tests/permissions.rs`
    (`a_tool_that_is_not_contained_is_disabled_with_reason_not_contained`,
    `machine_reason_is_kept_for_unavailable_levels`, `a_start_with_an_unavailable_workspace_kind_says_workspace`),
    `runtime/tests/served.rs::refused_peer_claims_disable_host_tools_that_declare_isolation`,
    `runtime/tests/remote_workers.rs::refused_peer_claims_disable_remote_tools_that_declare_isolation`, and the
    conformance scenario `permissions-isolation-not-contained` in all four runners.
  * Limits of the resolution: the sandbox is Linux only; at `process`, a descendant that calls `setsid` leaves the
    group. Since phase 4 the Linux launcher is a child subreaper and ends every descendant whose parent chain
    reaches it, in its group or not, when the command ends, at the deadline and at cancellation
    (`adapters/tools/tests/launch.rs::children_in_a_new_session_die_when_the_command_ends`, `..._die_at_the_deadline`,
    `..._die_with_the_parent`; the runtime does the same when it kills a worker,
    `runtime/tests/adversarial_workers.rs::a_killed_worker_takes_along_what_it_started_in_a_session_of_its_own`);
    without a launcher, or on macOS, which has no subreaper, such a descendant can outlive the command
    (`adapters/tools/tests/exec.rs::children_in_a_new_session_outlive_a_command_without_a_launcher`), and
    `sandbox` ends it in any case (section 10.12). On Windows the runtime contains its processes with job objects
    but enforces no limits (see "Platforms and adapters in phase 3").

### P3. Only Rust can apply a verified diff (resolved in step 8)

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
* **Resolved in step 8** (phase 2, protocol revision 1.4): section 5.6 specifies the format and the apply
  algorithm, with 69 self-describing fixtures under `protocol/fixtures/vdiff/` that `tools/validate.py` plays
  through an applier of its own. `reins-tools` (`VerifiedDiff`, `adapters/tools/tests/vdiff_fixtures.rs`, with no
  tolerated deviation), Go (`reins.ParseVerifiedDiff`, `Run.VerifiedDiff`, `ApplyTo`), Python
  (`reins.VerifiedDiff`, `verified_diff`) and TypeScript (`VerifiedDiff`, `verifiedDiff`) play every fixture and
  give exactly its outcome. `examples/port/harness/apply.go` is deleted: the port applies the run's diff with the
  Go binding.

### P4. The Go `Agent` cannot start a run with a host-chosen ID (resolved in step 5)

* **Needed:** `start` with `run` (section 8.3). The exit test needs one run ID in both variants and
  in both processes, and a host that retries a lost `start` reply needs it too.
* **Who:** Go hosts that use the `Agent` layer.
* **Resolution:** an omission of the binding, not a missing primitive: `Agent.StartWith(ctx, task,
  StartOptions{Run: id})` starts a run with the host's ID (`agent_test.go`,
  `TestAgentStartsARunWithTheHostsID`), and `harness.Start` uses it instead of repeating
  `Agent.Start` with `Agent.RunConfig`, `Agent.Connect` and `Client.Start`.

### P5. Effect records are visible only in the store (by design, documented in step 8)

* **Needed:** the exit test's check that each patch was applied exactly once uses the effect
  records' started mark (section 10.3) as well as the events.
* **Who:** tests and operators who audit exactly-once execution.
* **Workaround:** the test reads the `effects` table of the store file with Python's `sqlite3`,
  read-only, using the layout that `adapters/sqlite/README.md` documents. Rust hosts can call
  `SqliteStore::effects`.
* **Proposed fix:** none in the protocol. The events carry the same facts (`tool.started`,
  `tool.completed`, `effect.reconciled`), and the store layout is documented.
* **Step 8: by design, and the audit is now specified.** Section 10.3 (revision 1.4) says how to audit
  exactly-once execution from the durable event log alone: for each `effect` at most one result, at most one
  `effect.reconciled` with outcome `applied` or `unknown`, and every repeated `tool.started` of a tool that is not
  idempotent preceded by an `effect.reconciled` `not_applied`. `core/tests/crash_matrix.rs::effect_records_can_be_rebuilt_from_events`
  checks at every write of the crash matrix, with `Fail` and `Crash`, that the effect records can be rebuilt
  from the events. The port's exit tests no longer open the store: they audit the event log
  (`examples/port/audit_test.go`, `TestEffectAudit` with one good log and six broken ones), and the Python
  `sqlite3` reader is gone.

### P6. A process cannot take over a run whose owner is known to be dead (resolved in step 8)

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
* **Resolved in step 8** (phase 2, protocol revision 1.4, sections 8.9 and 10.3), on SQLite, by proof rather than
  by force: each process holds a lock on a file of its own next to the store (`<store>.owners/<owner>.lock`, std
  `File::try_lock`, no unsafe code); when that lock can be taken, the operating system has ended the owner, and
  its lease is taken over at once (`adapters/sqlite/tests/owners.rs`, with real processes). A lease whose owner's
  state cannot be determined (no lock file, a lock that cannot be taken or opened) is honoured until it expires,
  as before. `conflict` `run_owned` carries `data.retry_after_ms`, which the runtime adds from the run's head
  (`runtime/tests/recovery_takeover.rs::run_owned_carries_retry_after_ms`; an embedder of `reins-core` without
  the runtime does not get it), and the runtime's startup recovery retries, once each, the runs another process
  held when their leases lapse. A runtime killed with `SIGKILL` has its run resumed at once by a second process
  (`runtime/tests/recovery_takeover.rs`, the conformance scenario `recovery-kill-takeover`). `MemoryStore` lives
  in one process and has no owner locks. The port still polls `resume` while `run_owned` lasts, which now ends at
  once after a kill on the same machine.

### P7. A trial workspace cannot be discarded, and a finished run's workspaces are never reclaimed (resolved in step 8)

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
* **Resolved in step 8** (phase 2, protocol revision 1.4, sections 10.3 and 10.10). **Discard:** the linked tool
  `workspace.discard` (effects `fs.write`, idempotent, arguments `{}`, output `{"discarded": id}`) discards the
  workspace a call addresses through `ToolCall::discards`; the default workspace is refused (`validation_failed`,
  `data.reason` `default_workspace`), the provider writes a tombstone before it removes the content, recovery
  does not reopen a discarded workspace, a `tool` action that names it fails with `not_found` and
  `data.workspace`, and a `finish` whose candidate it is is rejected by the gate (conformance scenario
  `workspaces-discard-fork`; `adapters/tools/tests/retention.rs`, with every write interrupted). The bindings
  name the tool (`tools.Discard`, `tools.DISCARD`). Their trial helpers discard the fork they made since phase 4:
  a Python or TypeScript trial at the end of its block (or its `Symbol.asyncDispose`) and a Go `Trial` at
  `Close`, when `run_info` lists `workspace.discard`, the trial's workspace was not selected by `success` and was
  not discarded already; without `run_info` the fork stays, as before. **Retention:** the runtime settings `retention.*`
  (`workspaces_after_ms`, `runs_after_ms`, `sweep_interval_ms`, `sweep_batch`, `reclaim_pages`, all absent or
  bounded by default) run a sweeper that releases the workspaces of final runs (`WorkspaceProvider::release_run`),
  then deletes the runs (`Store::final_runs`, `Store::delete_run`; a deleted run is `not_found`), collects the
  object store's garbage one partition at a time under a lock, and gives SQLite pages back (`Store::reclaim`)
  (`runtime/tests/retention.rs`, the store suite of `reins-core`, `adapters/sqlite/tests/crash_matrix.rs`).

### P8. Context builders, verifiers, observers and stores cannot be served by a host or a worker (resolved in step 8)

* **Needed:** plan section 3 lists the context builder, the verifier, the session store and the observer among
  the building blocks developers can replace, and section 4 says other languages reach the engine through the
  runtime.
* **Who:** hosts and workers in every language but Rust.
* **Workaround:** a host serves only controllers, tools, models and policies (`HostProvides` in
  `protocol/schema/host.schema.json`, closed), and a worker only controllers, tools, models and, since step 8
  (H1), policies; the names
  `context:`, `verifier:` and `observer:` are reserved for extension points inside the runtime (protocol
  section 7), and the store is a setting of the runtime process (G1). A Go host builds its context inside its
  controller (the port's controller assembles the editor's chat request itself), checks results with a served
  tool whose evidence the built-in gate reads (`parity`), reads events with `subscribe` instead of observing, and
  chooses between the runtime's `memory` and `sqlite:` stores.
* **Proposed fix:** negotiated capabilities that let a host or a worker serve a context builder and an observer
  (a verifier is already reachable as a tool plus `verify.require`). A store served over the wire was left for
  the HTTP transport of step 7, since every operation of the engine depends on it; step 7 did not add one (the
  HTTP binding is for hosts and remote workers; the store stays a setting of the runtime process, G1).
* **Resolved in step 8** (phase 4, protocol revision 1.4, section 7.9) for context builders and observers: a
  host (with `provide`), a process worker (worker capability `provide`) or a remote worker (in its second
  announcement) provides them, and the runtime invokes `context:<name>` once per model attempt (with the
  run's default workspace, read-only, when the run holds `fs.read`; its items bounded by `context.items`) and
  sends `observer:<name>` batches of redacted, committed events, bounded by `observers.*`, that cannot change
  the run. In Rust, `Extensions::observers` gives a run its observers. **By design:** verifiers stay reserved
  (`verifier:<name>`): a verifier is a tool whose evidence the gate reads through `verify.require`, and one the
  runtime invoked at `finish` would give `finish` effects outside the policy and approvals (section 15). The
  store stays a setting of the runtime process (G1). Tested by `runtime/tests/served.rs`
  (`a_host_context_builder_assembles_the_model_input`, `host_observers_receive_events_and_cannot_change_the_run`),
  `runtime/tests/workers.rs::worker_context_builders_and_observers_serve_their_run`,
  `core/tests/context.rs::observers_of_one_run_never_receive_deltas`, the scenarios
  `host-extensions-context-builder`, `host-extensions-observer` and `workers-context-builder`, and
  `bindings/go/phase4_test.go::TestServedContextBuilderAndObserver` with its Python and TypeScript twins.

## Step 6: Python and TypeScript bindings, workers, MCP and the conformance suite

Found while building the Python (`bindings/python/`) and TypeScript (`bindings/typescript/`) bindings, the MCP
adapter (`adapters/mcp/`), the conformance suite (`conformance/`) with a runner per binding, the mixed-language
worker tests and the exit tests of weeks 6 to 8 (`bindings/python/tests/test_exit.py`,
`bindings/typescript/test/exit.test.ts`). The exit tests and the mixed-language runs needed no change to the
protocol or the runtime. What step 6 changed is listed under S6 to S10 and G5; everything else is a workaround the
bindings describe in their READMEs.

### Status of the earlier entries

| Entry | Status | What step 6 showed |
|---|---|---|
| 1. Tool specifications | Open, confirmed in Python and TypeScript | The built-in `coding.repair` and `coding.review` get the run's tool specifications from the runtime, but a host's or a worker's controller still does not: a Python or TypeScript script names its tools itself, and `coding.repair` in both bindings checks, when the agent composes the run, that every tool the loop offers or checks with is a tool of the run (`validation_failed` otherwise). |
| 2. `verify.require` | Open, confirmed in Python and TypeScript | `coding.repair` in both bindings writes its checks and the gate from one list, as Rust's `Repair::configure` and Go's `coding.Repair` do: a gate name whose check tool is a tool of the run becomes a check, and every check's evidence joins the gate. A script cannot read the requirement it must meet. |
| G1 | Open, confirmed in Python and TypeScript | `reins.Agent(store=...)` and `new Agent({store})` pass the store to the runtime they start (`--store`); both refuse a store together with an existing client, and the TypeScript agent also refuses a `runtime.store` that disagrees. |
| G2 | Open, confirmed | Both agents check that a given client already serves their controllers, tools, models and policies (`Client.serves` in TypeScript) and name what is missing. The exit tests therefore connect once with everything the five agents need. |
| G3 | Open, confirmed | `reins.aio.connect` and `Client.connect` narrow the offer to what the served controllers declare (a script declares no `signal`, `verify`, `budget` or `children`), and both agents refuse a connection that negotiated more than a script of their loop handles. On the narrowed connection of the exit tests the built-in `coding.repair` and `coding.review` run with their gates: the narrowing concerns only the host's controllers. |
| G4 | Open, confirmed | Python and TypeScript give `decide` no deadline and end it on the runtime's `cancel`, as Go does. |
| G5 | Resolved in step 6 | See G5. |
| G6 | Open | Both bindings treat `{}` and `not_found` alike when they close a subscription, as Go does. |
| G7 | Open for Go only | Python and TypeScript detect a script that awaits something other than its context and fail the decision with `internal` ("the script awaited something other than its context"). |
| G8 | Open, confirmed | Python and TypeScript reimplement the journal from `core/src/script.rs`, as Go does, and test it across languages: Rust, Go and Python continue each other's journals (`tests/test_script_journal.py`), and Rust, Go and TypeScript (`test/journal.test.ts`); each of those two tests also runs the other binding's helper (`tests/journal_helper.py`, `test/journal-helper.ts`), so Python and TypeScript continue each other's journals directly, including an action created before and awaited after another (actions are lazy in Rust, Python and TypeScript). The format is still not in the protocol. |
| P1 | Open, confirmed | Python and TypeScript workers cannot read or create artifacts either; the worker SDKs serve controllers, tools and models only (`WorkerProvides` has no policies). The exit tests pass the migration baseline inline, as `examples/port` does. See also S4. |
| P2 | Open, clarified | The specification now says what the runtime does (section 10.12, see S7): it checks the declared level against the machine but does not contain a host's or a worker's tool. The proposed fix stands. |
| P3 | Open, confirmed in Python and TypeScript | Neither binding has a verified-diff applier. The exit tests read the run's diff as an artifact and check its text; a Python or TypeScript host that wants to apply it to a checkout must reimplement the format of `adapters/tools/README.md`, as `examples/port/harness/apply.go` does in Go. |
| P7 | Open, confirmed | `ctx.workspace.trial(patch)` (Python, with `async with`; TypeScript, `await ctx.workspace.trial(patch)`, since Node 22 does not run `await using`) forks and patches; leaving the block, or the TypeScript `Symbol.asyncDispose`, discards nothing. A runtime-wide `workspace.discard` touches the workspace store, the engine's workspace table and every binding's trial, so it is left for a later step. |
| P8 | Open, confirmed | A Python or TypeScript host can choose `coding.repo_context()` / `coding.repoContext()` and a gate, but serves no context builder, verifier or observer. |
| Step 8 | Every entry of this table resolved or settled | G4 and G8 in phase 1; G1, P3 and P7 in phase 2 (the Python and TypeScript trials discard their forks since phase 4); G7 and P2 in phase 3; 1, 2, G2, G3, P1 and P8 in phase 4, and S1, S4 and S5 below. Python and TypeScript read `run_info`, `provide` and `serve` on a live client, declare per-controller sets, serve context builders and observers (hosts and worker SDKs) and read and create artifacts during a call, over pipes and over HTTP. |

### S1. No structured model call (resolved in step 8)

* **Needed:** the plan's `ctx.model("editor").propose_patch(package=..., baseline=..., feedback=...)`: a model call
  that returns named fields, not a chat turn.
* **Who:** script controllers in every language.
* **Workaround:** section 7.7 defines only the canonical chat request. Python (`ctx.model(role).<method>(**fields)`)
  and TypeScript (`ctx.ask(role, method, fields)`) send the same request: one user message holding the RFC 8785
  JSON of the fields, and one offered tool named after the method. The answer is the arguments of the model's call
  of that tool; a model that does not call it fails the action with `validation_failed`. Any provider that
  supports tools can answer it, the scripted editors of the exit tests included.
* **Proposed fix:** none required. If more bindings adopt the convention, describe it in section 7.7 as the
  recommended form of a structured request, so that recordings are portable between languages.
* **Resolved in step 8** (phase 4, protocol revision 1.4, section 7.7), in two ways. **Structured output:** a
  `ChatRequest` may carry `structured` (`name`, `description`, `schema`), answered in `ChatOutput.structured`,
  for a model role whose bindings all declare the chat feature `structured` (`validation_failed`,
  `data.reason` `unsupported_feature` otherwise); a missing or `null` value is `model_failed`, `data.reason`
  `no_structured_output`. The Anthropic and OpenAI adapters send it as `output_format` and `response_format`;
  the scripts call it with `ctx.structured` (Rust, Python, TypeScript) and `ScriptContext.Structured` (Go),
  journaled as an ordinary `model` action (the journal fixture `echo-structured`). **The tool convention** of
  the ask helpers is now in section 7.7, and Go has it too (`ScriptContext.Ask`): the three bindings send the
  same bytes (the journal fixture `echo-trial-ask` and cases 20 to 24 of `args-digests.json`). Media: image and
  document blocks (`base64`, `text` or artifact sources, bounded by `media.*`) for roles that declare `image`
  or `document`. Tested by `core/tests/models.rs` (`structured_output_is_validated`,
  `missing_structured_output_tries_the_fallback`, `structured_with_tools_is_refused_before_the_call`,
  `media_bounds`), `adapters/models/tests/anthropic.rs::structured_request_uses_output_format`,
  `adapters/models/tests/openai.rs::structured_request_uses_response_format`, the scenarios
  `host-extensions-structured-model` and `host-extensions-image-content`, and the journal fixtures that every
  binding plays.

### S2. A controller cannot put a diff into its output (by design, documented in step 8)

* **Needed:** the plan's `ctx.success(diff=trial.diff, evidence=report)`: an output that holds the change.
* **Who:** script controllers that finish in a trial workspace.
* **Workaround:** the diff is produced by the engine when the run finishes (sections 5.4 and 8.10); a controller
  names the workspace to finish in, not the diff. `trial.diff` is `{"workspace": <id>}` in the output, finishing
  selects that workspace, and the host reads the change from `RunResult.diffs` (an artifact). The exit tests read
  it that way.
* **Proposed fix:** none: the result's `diffs` are the verified change, and an output copy would be a second,
  unverified one.
* **Step 8: by design, now in the specification.** Section 8.10 (revision 1.4) says that the change a run made is
  `diffs`, that a controller's `output` does not carry it, and that a host applies `diffs`, never a diff found in
  `output`.

### S3. A worker's environment is cleared (by design)

* **Needed:** a Python worker that imports `reins` from a checkout (`PYTHONPATH`), or a worker that needs a
  toolchain variable.
* **Who:** worker processes in any language.
* **Workaround:** by design (R5): the runtime gives a worker `PATH`, `HOME`, `LANG`, `LC_ALL`, `TZ` and `TMPDIR`
  plus its configured `env`. The tests set a literal `env={"PYTHONPATH": ...}`; a credential needs `env_from`
  and the runtime's `--allow-env-from`. An installed package needs nothing.
* **Proposed fix:** none.
* **Step 8: by design (R5), confirmed.** Inheriting the runtime's environment would reopen the credential leak
  that R5 closed, and the allowlist covers every need of the entry by configuration: `PYTHONPATH` (or any other
  path a worker needs) is a literal value of the worker's `env`; a toolchain variable is a literal, or
  `{"from": NAME}` with the runtime's `--allow-env-from NAME`; an installed package needs nothing. An option to
  inherit everything, or to inherit names that do not look like credentials, was rejected: the first is a
  footgun, the second a heuristic, not an allowlist. Section 9 of the specification already states the baseline;
  no specification change. Tested by `runtime/tests/workers.rs::a_worker_gets_the_baseline_environment_and_its_env_only`.

### S4. In-process tools have no artifact API in `reins-core` (resolved in step 8)

* **Needed:** `reins-mcp` stores large MCP results as artifacts (section 5.4), as the built-in tools store logs
  and diffs.
* **Who:** in-process tools written against `reins_core::tool::Tool`.
* **Workaround:** the `Tool` trait's call carries no artifact sink. `reins-mcp` takes the store at construction
  (`McpOptions::artifacts`) and calls `put_artifact` for the run of the call; the runtime passes its own store.
  This works because the run already exists in the store when its tools are called. Workers have nothing (P1).
* **Proposed fix:** an artifact sink on the tool call (put, scoped to the run and the call), which the engine
  backs with its store; the same operation would back P1's worker capability.
* **Resolved in step 8** (phase 4): `ToolCall::artifacts` is an `Artifacts` handle scoped to the run and the
  call (`put`, `read`, `read_all`; `DecideCall::artifacts` reads only), bounded by `ArtifactLimits` (the
  runtime's `artifacts.*`), and it backs P1's worker and host requests. A handle kept after its call holds no
  store. `reins-mcp` stores large results through it; `McpOptions::artifacts` is deprecated and ignored when the
  call has a handle. Tested by `core/tests/artifacts.rs`
  (`in_process_tool_puts_and_the_result_references_it`, `a_handle_kept_after_its_call_holds_no_store`,
  `a_put_the_store_refuses_fails_the_tool_and_leaves_no_ref`),
  `core/tests/crash_matrix.rs::the_case_artifacts_survives_a_fault_at_every_write_and_in_recovery` and
  `adapters/mcp/tests/client.rs::large_result_spills_through_the_call_handle`.

### S5. `ToolSpec.output_schema` cannot describe an MCP tool's structured output (resolved in step 8)

* **Needed:** MCP's `outputSchema`, which describes a tool's `structuredContent`.
* **Who:** `reins-mcp`.
* **Workaround:** an MCP tool's value is its content blocks with `structuredContent` as one member, so the MCP
  schema describes a member of the value, not the value. The adapter validates `structuredContent` against the
  server's schema itself and leaves `ToolSpec.output_schema` empty.
* **Proposed fix:** none in the protocol until a consumer needs the schema; a `ToolSpec` could otherwise carry it
  under an `x_mcp` member.
* **Resolved in step 8** (phase 4, in `reins-mcp`, no protocol change): the adapter declares an
  `output_schema` that describes the whole value: an object whose `structured` member refers to the server's
  schema, kept under `$defs.mcp_output` (its root `$id` dropped, its references retargeted to
  `#/$defs/mcp_output`, `$schema` moved to the root). A schema that does not compile, or would be too costly to
  check, is not declared. Controllers that negotiated `run_info` see it in the tool's specification. Tested by
  `adapters/mcp/tests/client.rs::output_schema_wraps_the_servers_schema`, the unit tests of
  `adapters/mcp/src/server.rs` (`references_are_retargeted_but_values_are_not`,
  `uncompilable_output_schema_leaves_it_empty`, `costly_output_schema_is_not_declared`) and
  `runtime/tests/mcp.rs::run_info_carries_the_mcp_output_schema`.

### S6. `events` with `wait_ms` waited on a run that had already ended (resolved in step 6)

* **Needed:** a poller that reads the last events of a finished run without waiting.
* **Who:** hosts that poll with `events` (the conformance runners do).
* **Resolution:** `Engine::events` (`core/src/engine/mod.rs`) now answers at once when the run is in a final
  state, since no event can follow its last one, and section 8.4 says the runtime SHOULD (an additive
  clarification of revision 1.2: waiting was allowed and still is). `core/tests/resilience.rs`
  (`reads_of_a_final_run_do_not_wait`) asserts that a 30 s wait returns at once with `done`.

### S7. Host- and worker-served tools declare an isolation level the runtime does not provide (clarified in step 6, resolved in step 8)

* **Needed:** knowing whether the runtime enforces the `isolation` a host-served tool declares.
* **Who:** hosts and workers that serve tools, and the conformance suite's permission scenarios.
* **Resolution:** section 10.12 now says it: the runtime checks the declared level against the machine (a level
  it cannot provide disables the tool with `isolation_unavailable`), but such a tool runs in the serving peer,
  which is responsible for the level it declares. Containing it is P2's proposed fix.
* **Resolution (step 8, phase 3):** process workers are now contained by the runtime (P2). A tool of the host or
  of a remote worker still runs where the runtime cannot reach it, so section 10.12 lets a runtime refuse such
  claims, and section 4.3 gives the refusal its own reason: with `isolation.peer_claims` `refuse`
  (`--isolation-claims refuse`), a host or remote tool that declares `process` or `sandbox` is disabled with
  `isolation_unavailable`, `data.reason` `not_contained`, `data.tool` and `data.isolation`; the default `accept`
  keeps the peer's claim, as in revision 1.3. Played by the scenario `permissions-isolation-not-contained` in all
  four runners, and tested over a pipe and over HTTP
  (`runtime/tests/served.rs::refused_peer_claims_disable_host_tools_that_declare_isolation`,
  `runtime/tests/remote_workers.rs::refused_peer_claims_disable_remote_tools_that_declare_isolation`).

### S8. Whether `cancel` follows a connection fault was unspecified (clarified in step 6)

* **Needed:** a conformance scenario for a malformed line from a host that has a `decide` in flight.
* **Who:** conformance runners and hosts.
* **Resolution:** section 2.7 now says the runtime MAY send `cancel` for its in-flight requests before it closes
  a faulted connection and a peer MUST NOT rely on it; the runtime's behaviour (a race) is within that, and the
  scenarios do not check it.

### S9. The Rust and Go scripts differed on a rejected `finish` (resolved in step 6)

* **Needed:** one behaviour for a script that receives a `finish` event with an error and has nothing pending (the
  gate rejected its finish), which a script sees only on a connection that negotiated `verify`.
* **Who:** script controllers in every language (the journal is shared, G8).
* **Resolution:** Go, Python and TypeScript failed the run with the gate's error; `core/src/script.rs` had no
  branch for it. Rust now does the same (`a_finish_the_gate_rejected_fails_with_the_gates_error`).

### S10. Reporting why a value fails a party's schema could take exponential time (resolved in step 6)

* **Needed:** refusing, in bounded time, a tool call whose arguments fail the tool's `input_schema` (and a value
  that fails an `output_schema` or an `input` action's `schema`), whatever schema the serving host or worker
  declared.
* **Who:** the engine, for every host-, worker- and MCP-served tool; arguments come from a model.
* **Problem:** deciding validity is cheap (the validator memoizes the subschemas it reaches twice), but
  `CompiledSchema::validate` collected the errors of every `anyOf`/`oneOf` branch, so a schema of a few kilobytes
  whose branches lead to the same subschema at every level (`a_i = anyOf[$ref a_{i+1}, $ref a_{i+1}]`) made one
  wrong argument cost 2^levels: 0.2 s at 14 levels, 3 s at 18, hours at 30. The MCP adapter refused such schemas
  in step 6; host- and worker-served tools went through the engine unchecked.
* **Resolution:** the MCP adapter's cost walk moved to `reins-protocol` as `reins_protocol::schema::check_cost`
  (additive: a public function and `MAX_SCHEMA_VISITS`). `CompiledSchema::compile` runs it; `validate` decides
  validity first, and for a schema that does not pass the walk it reports a failing value as one issue about the
  whole value (empty `path`, a message that says why where is not reported) instead of collecting branch errors.
  Such schemas are still accepted and checked exactly (`CompiledSchema::reports_details` says which kind a schema
  is); the MCP adapter still refuses them. The tests: `reins-protocol`
  (`a_schema_whose_report_would_be_exponential_is_still_checked_exactly_and_answered_at_once`, 40 levels) and the
  engine (`core/tests/adversarial.rs`, `arguments_that_fail_a_schema_too_costly_to_explain_are_refused_at_once`:
  `validation_failed` at once, and valid arguments still reach the tool). Without the change the engine test does
  not finish within a minute.

### Binding defects fixed in step 6

Not missing primitives, but found by the conformance suite and the TypeScript work, and fixed in
`bindings/go`: the handshake accepted a protocol version outside the offered range (now `unsupported_version`
with `data.received` and `data.supported`, and the scenario `version-hello-out-of-range` no longer expects Go to
fail); `PendingRequest` dropped an empty `effects`, `paths` or `base_hashes` (now `omitzero`, keeping the wire
form); a failed `Attach` waited the whole shutdown timeout before returning; and `coding.Repair` panicked on a nil
map when its only option was a check (`coding.Checks`, or a gate whose check tool is in the run). Each has a test.

The review of step 6 found more, fixed with a test each:

* **Go:** `errorFor` called a handler error's `Error` method outside panic protection, so an error type whose
  `Error` panics crashed the host process; it is now described by its type (`TestAnErrorWhoseErrorMethodPanicsIsAnswered`).
  A subscription queued durable events without bound; it now holds at most 4096 events or 32 MiB, as Python and
  TypeScript do, and a consumer that falls behind is resubscribed after the last event it holds, losing nothing
  (`TestASlowConsumerOfDurableEventsIsBounded`). A `deadline_ms` beyond what a `time.Duration` holds wrapped into
  the past; it is clamped (`TestDeadlinesBeyondADurationAreKept`).
* **TypeScript:** a `deadline_ms` (or a `wait` timeout) beyond 2^31 − 1 ms made Node's timer fire at once, so a
  call with a deadline of a month failed immediately; timers now wait in steps (`src/internal/timer.ts`,
  `served.test.ts`). The actions of a script took their step when created rather than when awaited, unlike Rust
  and Python, so a script that created two actions and awaited them in the other order recorded a journal that
  Rust and Python did not replay; actions are now lazy (the `deferred` journal scenario, run against Rust, Go and
  Python).
* **Python:** `decide_now` swallowed only `RuntimeError` from closing a suspended script's coroutine, so another
  exception of its cleanup escaped as the script's outcome; any exception is now discarded, and only
  `KeyboardInterrupt` and `SystemExit` propagate (`test_script.py`).
* **Go and TypeScript** refused a composition (an agent's or a loop's configuration) with plain errors (Go `error`
  values, TypeScript `Error` and `TypeError`) where Python raised `reins.Error` with `validation_failed`; all three
  now give their protocol error with `validation_failed` (`agent_test.go`, `capabilities_test.go`,
  `agent.test.ts`).
* **All three:** a reply from the runtime without `v` was reported as `unsupported_version`; it is now
  `invalid_message` with `data.path` `/v`, as the Rust codec and the error registry say (a missing member), while a
  reply framed with another integer version stays `unsupported_version` (the conformance scenario
  `malformed-runtime-replies`, which the fake runtime plays to every binding).
* **`reins-mcp`:** a modern-era session (2026-07-28) answered requests from the server, which that revision forbids
  ("the client MUST NOT write JSON-RPC responses"); it now ignores them and reports the first eight. `stop` waited
  for a start in progress, and defining the tools of a listing could run past `init_ms`; both are bounded now, and
  listings of more than 1024 tools or 16 MiB are refused (`tests/adversarial.rs`).

## Step 7: HTTP binding, remote workers, raw integrations, release tests

Found while building the HTTP endpoint and remote workers of `reins-runtime`, the HTTP clients and remote-worker
transports of the Go, Python and TypeScript bindings, the conformance runs over HTTP, and, above all, a
controller, tools and a model in Ruby, which has no binding, written from `protocol/` and the runtime README
alone, with a host in POSIX `sh` and `curl` ([`examples/raw/`](../examples/raw)). That attempt is the exit test of
weeks 9 to 12 ([`docs/release-tests.md`](release-tests.md#the-exit-test-of-weeks-912)); it found one runtime
defect and nine places where the specification said too little, all resolved in protocol revision 1.3
([`protocol/VERSIONING.md`](../protocol/VERSIONING.md)). The clients found two more.

### Status of the earlier entries

| Entry | Status | What step 7 showed |
|---|---|---|
| R2 | Resolved in step 7 (specified) | Sections 7.3, 8.12 and 11.6 and `CallId` now say that a call ID is unique within a run only, that the host connection's `invoke` ids are not call IDs (the host keys its state by `id` and finds the run in `run`), and that a leased `invoke` carries the bare call ID, as a worker pipe does: the lease, not the `id`, tells two runs apart. The runtime had sent `<run>/<call>` on leases too (D1 below). |
| G2 | Open, confirmed over HTTP | A client over HTTP announces what it serves as a remote worker when it connects (`ConnectHTTP`, `connect_http`, `Client.connectHTTP` with a worker name); what it serves is fixed until it announces again. |
| G6 | Resolved in step 7 | Section 8.5 now says that `unsubscribe` of a subscription that already ended succeeds with `{}`, for a bounded number of recent ones, and that a host treats `not_found` for one it saw end as success; over HTTP the client answers by the same rules (client gap b below). |
| P1 | Open | Remote workers cannot read or create artifacts either; a host over HTTP can read one (`GET /v1/runs/{run}/artifacts/{ref}`). |
| P8 | Open | Over HTTP a host serves even less: no policies (a remote worker cannot provide one, section 11.6), see H1. |
| Entries 1, 2, G1, G3, G4, G7, G8, P2, P3, P5 to P7, S1 to S5 | Open, unchanged | Step 7 did not touch them. |
| Step 8 | Every entry of this table resolved or settled | Over HTTP: a client changes what it serves by announcing again (G2, phase 4), remote workers serve policies (H1, phase 2), context builders and observers in their second announcement (P8, phase 4), and read and create artifacts through the lease steps `artifact_read` and `artifact_put` (P1, phase 4). The entries of the last row were resolved in phases 1 to 4 or recorded as by design (P5, S2, S3); see the status tables of step 8 below. |

### Resolved in step 7

| Item | What was missing or wrong | What changed | Tested by |
|---|---|---|---|
| D1 (runtime defect), F6 | A leased `invoke` carried `<run>/<call>` while the run's events and bound evidence said `call_<n>`, and the runtime README claimed the pipe did the same. | The runtime leases an `invoke` with the bare call ID; the bindings route a leased request by its lease and hand their handlers the call ID. Sections 7.3, 8.12, 11.6, `CallId`. | `runtime/tests/remote_workers.rs::a_leased_invoke_carries_the_call_id_of_the_events_and_its_lease_keeps_runs_apart`; `TestHTTPLeasesOfTwoRunsWithTheSameCallIDStayApart` (Go), `test_leases_of_two_runs_with_the_same_call_id_stay_apart` (Python), "the leases of two runs with the same call ID stay apart" (TypeScript) |
| F1 | No offline model a specification-only implementer could configure; the replay format was defined only by Rust code. | Section 9: which providers are built in is implementation-defined, and a model worker is enough for a deterministic test. The replay file format is in the runtime README (`models.replay`). | `examples/raw/test_raw.py` (the Ruby model worker) |
| F2 | A tool the runtime does not know could not say which paths a call touches, so `paths` rules never matched it and its approvals carried no `paths`. | New optional `ToolSpec.path_args` (section 5.2), JSON Pointers into the arguments; `ToolSpec::paths_in` in `reins-protocol`, the default of `Tool::paths` in `reins-core`; `PathArgs` / `path_args` in the bindings. A path that leaves the workspace fails with `validation_failed`. | `runtime/tests/remote_workers.rs::path_args_give_a_remote_tool_the_paths_policy_and_approvals_are_bound_to`, `protocol/src/common.rs::path_args_name_the_paths_of_a_call`, `TestPathArgsBindAServedToolsPaths` (Go), `test_path_args_bind_a_served_tools_paths` (Python), "path_args bind a served tool's paths" (TypeScript), `examples/raw/test_raw.py`; fixtures `valid/common/ToolSpec/path-args.json` and five `invalid/common/ToolSpec/path-args-*` |
| F3 | No code for a `decide` naming a controller the worker does not provide. | Section 13 and the `not_found` row of section 4.3: `not_found` with `data.controller`. | `handlers_test.go` (Go), `tests/test_worker.py` (Python), `test/served.test.ts` (TypeScript) |
| F4 | Model adapters could not use `x_` codes, a tool worker's allowed error codes left out protocol errors, and there was no code for a missing grant or handle. | Sections 4.4, 7.6 (obligation 3: `tool_failed` with `data.missing`) and 13. | `examples/raw/test_raw.py` (the Ruby tool worker alone) |
| F5 | The remote loop did not say what to do with 400, 401 or 404 to an announcement or lease, a 500 with `Retry-After`, or other answers to a reply. | Section 11.6, "Answers to a worker", and the remote loop of section 13. | the HTTP tests of the three bindings (an announcement refused with `not_permitted`, a 500 with `Retry-After`) |
| F7 | A remote model's delta with an extra member reached the event log as a `model.delta`. | Section 7.4; the runtime validates the deltas of a model call whose `args` are a `ChatRequest` as `ChatDelta`s and drops and logs one that is not. | `runtime/tests/remote_workers.rs::the_deltas_of_a_canonical_model_call_are_chat_deltas_and_others_are_free` |
| F8 | A worker gets no locale, so a language's default text encoding may not be UTF-8. | Section 13: read the pipe as bytes and decode UTF-8 yourself. | `examples/raw/ruby/wire.rb` |
| F9 | A host that re-reads events from an earlier cursor met approval requests that were no longer pending. | Section 8.7: skip them, or answer and treat `already_resolved` and `request_not_pending` as done. | `examples/raw/test_raw.py` (`host.sh` run twice) |
| Client gap a | `reins_protocol::http::encode_path_segment("..")` returned `..`, a dot segment that clients and intermediaries remove, so a run ID `..` reached another route. The bindings already encoded it. | Section 11.3: a path parameter made only of dots is percent-encoded completely; `encode_path_segment` does so, and `validate.py` checks it of the HTTP fixtures. | `protocol/src/http.rs::tests::routes_decode_each_segment_once`, fixture `http/cancel/dot-segment-run.json`, `runtime/tests/http.rs::paths_queries_and_versions_are_examined_in_order` |
| Client gap b | Over HTTP `unsubscribe` is local to the client, and nothing said how it answers for a stream that already ended; the three clients answered `not_found`, where the runtime answers `{}` on a pipe (G6). | Section 8.5; the clients remember their last 4096 ended streams and answer `{}` for them. | `TestHTTPServedControllerToolAndModel` (Go), `test_served_controller_tool_and_model` (Python, `tests/test_http.py`), "a served controller, tool and model" (TypeScript, `test/http.test.ts`) |
| Review 1 (runtime defect) | A runtime serving a pipe host and HTTP at once offered the pipe host's tools, models and policies to runs started over HTTP, and a resume over HTTP could recover a run whose controller the pipe host served. | The pipe host's extensions serve only runs a pipe operation starts or recovers; a run started over HTTP is marked in the store (`x-origin`) and is never served by the pipe host, whoever recovers it; when the mark cannot be stored the run is cancelled. Section 11.4. | `runtime/tests/mixed_mode.rs` (three tests) |
| Review 2, 4, 8 | Remote-worker steps ignored query parameters; a `delta` or `reply` body that was a request (`op`) failed the leased request, where a pipe answers such a line and leaves the request pending; a `Lease` granted to a principal whose waits were full carried `Retry-After`. | Sections 11.3 and 11.6: no query on worker steps, a request-shaped body refused as on a pipe without effect (`unsupported_op` listed for `stream` and `reply` in `openapi.yaml`), `Retry-After` with a 204 only. Fixtures `http/lease/query-parameter.json`, `http/reply/request-shaped.json`. | `runtime/tests/remote_workers.rs::a_step_whose_body_is_a_request_has_no_effect`, `::remote_worker_steps_take_no_query_and_a_granted_lease_has_no_retry_after`, `runtime/tests/http_fixtures.rs` |
| Review 5, 12 | A message nested exactly 128 levels, which section 12 says is enough, was refused: over HTTP as `not_json`, on a pipe as a line that is not JSON, closing the connection. | `reins-protocol` reads 128 levels; a deeper message is a JSON text that fails step 7 with `invalid_message` and `data.path` at the first value nested too deeply (a connection fault only without a readable `id`), on both transports; the SQLite store keeps documents up to 160 levels. Sections 11.3, 11.7 and 12 (rule 8). | `protocol/src/codec.rs::tests::a_text_nests_128_levels_and_no_more`, `runtime/tests/adversarial_host.rs::a_message_nests_128_levels_and_a_deeper_request_fails_alone`, `runtime/tests/http_hardening.rs::a_body_nests_128_levels_and_a_deeper_one_fails_at_its_value`, `adapters/sqlite/src/lib.rs::tests::the_depth_limit_is_the_one_the_store_reads` |
| Review 9 | `data.path` of a `validation_failed` at stage `config` had three bases: `/controller/options/...` (core), `/workers/<name>` (process workers) and `/config/workers/<name>` (remote workers). | Every such path points into the params of `start` and starts with `/config`; section 4.3 says so. | `core/tests/extensions.rs::a_factory_that_refuses_its_options_points_at_the_member`, `coding/tests/adversarial_options.rs`, `runtime/tests/workers.rs::workers_that_cannot_be_started_refuse_start` |
| Review 11 | A `finish` whose output filled a decide reply completed the run, but its `result` and final event, which carry the output inline, no longer fit in a message: `result` answered `internal` for ever. | The runtime refuses at the decision a `finish` output larger than 15 MiB of JSON (1 MiB short of a line): the run fails with `controller_failed`, `data.cause` `internal`, and its result can be read. What remains is H6. | `runtime/tests/adversarial_host.rs::a_finish_whose_result_could_not_be_written_fails_the_run_at_the_decision` |
| Review 13 | The Python and TypeScript worker SDKs read a token from `REINS_TOKEN` and left it in the environment, so every process a handler started inherited it. | `serve_http` and `serveHTTP` remove `REINS_TOKEN` from the environment once they have read their settings, whether they used it or not (as `host.sh` does); `REINS_TOKEN_FILE` stays the better choice. | `bindings/python/tests/test_http.py::test_serve_http_takes_the_token_out_of_the_environment`, `bindings/typescript/test/http.test.ts::"serveHTTP takes the token out of the environment"` |
| Clients, renewals and `Retry-After` | A renewal answered with a tiny `expires_in_ms` made a tight renew loop (hundreds a second) in every client; a renewal that got no answer was bounded by the request timeout (120 s) rather than by the lease, so the handler of an expired lease ran on; a `Retry-After` of up to 2^31 - 1 s on a refused request was waited for, bounded only by the caller's deadline. | The clients renew at most every 100 ms; a renewal takes no longer than the lease has left, at least a second; a refusal whose `Retry-After` is longer than the request timeout is returned at once instead of waited for (section 11.7 forbids sending the request sooner, so waiting or giving up are the only choices). A worker's lease loop still waits out a `Retry-After` until it is stopped. No change to the protocol. | `bindings/go/http_faults_test.go::TestHTTPFaultsRenewalsAreBounded`, `::TestHTTPFaultsStatusesRetryAfterAndTheToken`, `bindings/python/tests/test_http_faults.py::test_renewals_are_bounded`, `::test_statuses_retry_after_and_the_token`, `bindings/typescript/test/http-faults.test.ts::"renewals are bounded"`, `::"statuses, Retry-After and the token"`, `examples/raw/test_raw_http_faults.py::test_ruby_worker_renews_a_tiny_lease_at_most_ten_times_a_second` |

### H1. Host-served policies are not available over HTTP (resolved in step 8)

* **Needed:** a policy of kind `host` for a run started over HTTP.
* **Who:** hosts over HTTP that decide permissions in code.
* **Workaround:** a remote worker provides controllers, tools and models only (section 11.6), so the runtime
  refuses a policy of kind `host` over HTTP. A host uses a static policy whose `defer` rules it answers with
  `resolve`; the conformance scenarios `permissions-static-*` check the same decisions as the host-policy
  scenarios, over pipes and over HTTP.
* **Proposed fix:** let a remote worker provide policies (`provides.policies` in the announcement) and lease policy
  queries like the other requests, with the deadline rules of R4.
* **Resolved in step 8** (phase 2, protocol revision 1.4, sections 3.3, 7.2, 7.8, 9, 11.4 and 11.6): a worker
  that negotiates the worker capability `policies` provides policies, and a run names one with a policy of kind
  `worker` (`{"kind": "worker", "worker", "name"}`, host capability `worker_policies`). Over pipes the runtime
  sends the query to the process worker; over HTTP it leases it as an `invoke` with `capability` `policy:<name>`, with the deadline
  and cancellation of R4, and a query that is not answered in time denies. A remote worker announces first
  without `provides.policies` and again with them once the response lists `policies`. The Go (`worker`,
  `HTTPOptions.Policies`), Python (`reins.worker`, `connect_http`) and TypeScript (`reins/worker`,
  `Client.connectHTTP`) workers and HTTP clients serve them, with `WorkerPolicy`, `worker_policy` and
  `workerPolicy` to configure a run, and each binding has end-to-end tests against the runtime over both
  transports (Go `bindings/go/worker/policies_runtime_test.go`, Python `tests/test_worker_policies_runtime.py`,
  TypeScript `test/worker-policies-runtime.test.ts`); the conformance scenarios `permissions-worker-policy` and
  `permissions-worker-policy-cancelled`. A host policy of kind `host` is still refused over HTTP: an HTTP host
  serves its policy as its remote worker's. An announcement that negotiates `policies` but leaves out
  `provides.policies` keeps the policies of the announcement it replaces when that one negotiated `policies` too
  (rule K of section 11.6), so that the first announcement of a restarting instance does not withdraw them from
  the other instances of its name; an empty list withdraws them, and so does an announcement without the
  capability (`runtime/src/lease.rs`, tests
  `runtime/tests/remote_workers.rs::a_restarting_instance_does_not_withdraw_the_policy_of_the_others` and the
  unit tests of `lease.rs`).

### H2. Remote workers are not durable across a runtime restart (resolved in step 8)

* **Needed:** a remote worker that keeps its leases when the runtime restarts.
* **Who:** remote workers and the runs that use them.
* **Workaround:** announcements and leases live in the runtime process. After a restart every earlier lease is
  unknown (`410`), and `lease` answers `409 conflict` with `data.reason` `hello_required` until the worker
  announces again; the remote-worker loops of the bindings announce again by themselves (tested across a runtime
  killed and restarted on its SQLite file in each binding's HTTP tests). The fate of a call to a tool that is not
  idempotent is known after the restart from the mark stored before its lease was sent.
* **Proposed fix:** store announcements with the runs that use them, so that a recovered run can be leased
  before its worker announces again.
* **Resolved in step 8** (protocol revision 1.4, sections 3.3, 10.3 and 11.6), for the case that mattered, a
  call that is not idempotent, rather than by storing announcements: a remote worker that lists the worker
  capability `durable_leases` in its announcement gets durable leases for the calls of tools that are not
  idempotent. Before the `Lease` response the runtime stores the mark `x-lease/<call>` (worker, principal, the
  SHA-256 of the lease ID, `durable`); when it starts again on the same store it restores those leases before
  its endpoint serves, bounded by `http.limits.leases_total`. The worker keeps the work through the restart and
  renews and replies with the old lease ID; its reply decides the reconciliation (a value is `applied`, an error,
  a reply that fails its checks or expiry is `unknown`). A restored lease closes when its run ends, its renewals
  are capped by the call's tool deadline, and a worker without the capability is answered as in 1.3. The
  three bindings' remote workers announce `durable_leases` and resend replies, renewals and deltas after a
  transport failure with a pause of 50 ms doubling to 1 s, never past the lease's expiry, and bound the deltas
  that wait. Announcements themselves still live in memory: a worker announces again after a restart
  (`hello_required`), as before. Tested by `runtime/tests/lease_restart.rs` (two processes on one SQLite file,
  including a crash at the mark and between an acknowledged reply and its commit), Go
  `bindings/go/durable_leases_test.go`, Python `test_the_lease_loop_keeps_working_through_a_transport_failure_of_renew`,
  TypeScript "the lease loop keeps working through a transport failure of renew", the HTTP fixtures
  `http/renew/after-restart-durable.json` and `after-restart-not-durable.json`, and the conformance scenario
  `workers-remote-durable-lease`.

### H3. Principals are not scoped to runs (resolved in step 8)

* **Needed:** a host principal that may act only on its own runs, and a worker principal that sees only some
  runs' requests.
* **Who:** deployments where several hosts or several teams share one runtime.
* **Workaround:** a host principal has the authority of a pipe host over the whole store, and a worker principal
  receives every request of every run that names its worker (sections 11.2 and 11.6). Separate runtimes and
  stores keep tenants apart.
* **Proposed fix:** an owner recorded with each run at `start` and checked by every host operation, and worker
  names scoped per principal.
* **Resolved in step 8** (phase 2, protocol revision 1.4, section 11.2), for host principals: a run started over
  HTTP records its principal in the mark `x-owner`, stored in the commit that creates the run
  (`Engine::start_marked`, M1, so the run never exists without it). With `http.principals.<p>.runs` `"own"`
  every other run is missing for that principal, answered exactly as an unknown run on every route, and
  `http.principals.<p>.remote_workers` lists the remote workers its runs may name (`denied`, `data.reason`
  `remote_worker_not_allowed`, otherwise) (`runtime/tests/http_tenants.rs`, the conformance scenario
  `http-run-scope`, the HTTP fixture `http/events/not-own-run.json`). Without these settings a principal reaches
  every run, as before. A worker principal still receives every request of every run that names its worker; a
  deployment keeps tenants' workers apart by giving them different worker names.

### H4. A closed lease tells `cancelled` from `deadline_exceeded` by timing (resolved in step 8)

* **Needed:** a definite reason when a renewal or reply finds its lease closed.
* **Who:** remote workers that report why they stopped.
* **Workaround:** the runtime answers `409 cancelled` or `504 deadline_exceeded` with `data.lease`; a lease
  closed within 250 ms of its request's deadline counts as closed by the deadline (`DEADLINE_MARGIN` in
  `runtime/src/lease.rs`), since the engine drops a call at its deadline measured from just before the request
  was queued. A worker treats both answers alike: it stops and sends nothing more.
* **Proposed fix:** record the reason with the lease when it closes, and answer from the record.
* **Resolved in step 8** (no protocol change): every stop has a reason. `reins_core::call::StopReason`
  (`Cancelled`, `DeadlineExceeded`) is set on the call's `CancelToken` (`cancel_because`, `reason`) before the
  engine drops a call, and the lease registry closes a lease by that reason: 504 `deadline_exceeded` only when the
  engine stopped for the deadline, 409 `cancelled` otherwise. `DEADLINE_MARGIN` is gone. A reconciliation is told
  the reason too (`Tool::reconcile_within`), so a restored lease closed at the reconciliation's deadline answers
  `deadline_exceeded`. Tested by `core/tests/deadlines.rs::a_deadline_sets_the_reason_before_the_call_is_dropped`,
  `::a_run_cancel_reaches_every_call_with_reason_cancelled`, the unit tests of `runtime/src/lease.rs`
  (`a_cancel_just_before_the_deadline_closes_as_cancelled`,
  `an_engine_deadline_shorter_than_the_request_closes_as_deadline_exceeded`) and
  `runtime/tests/lease_restart.rs::a_restored_lease_closed_at_the_reconciliation_deadline_says_deadline_exceeded`.

### H5. Go has no worker SDK (resolved in step 8)

* **Needed:** a Go program that serves only a worker, on a pipe or as a remote worker.
* **Who:** worker authors in Go.
* **Workaround:** a Go program serves handlers as a host (`Connect`, or `ConnectHTTP` with `HTTPOptions.Worker`
  and no run); a Go process worker speaks the protocol itself (section 13). Python (`reins.worker.serve`,
  `serve_http`) and TypeScript (`serve`, `serveHTTP`) have one.
* **Proposed fix:** a `worker` package in the Go binding with the same surface as the other two.
* **Resolved in step 8:** the package `worker` of the Go binding (`github.com/aryehlev/reins/bindings/go/worker`):
  `Serve` (a process worker on its pipe, with standard output protected from stray writes) and `ServeHTTP` (a
  remote worker over leases, with `durable_leases`, the `deadline` capability and the same retry pauses as
  Python and TypeScript). It serves controllers, tools and models; it refuses policies, which a worker cannot
  provide in 1.4 (H1). Tested by `bindings/go/worker/runtime_test.go` against the real runtime over pipes and
  HTTP (`TestGoToolWorkerServesARun`, `TestGoControllerWorkerDrivesARun`, `TestGoRemoteWorkerOverHTTP`),
  `worker_test.go` and `http_test.go`, and by the conformance scenarios `workers-go-workers` and
  `workers-remote-go`, whose Go test workers every runner builds. The Go script helpers for trial workspaces and
  structured model calls came in phase 4 (`ScriptContext.Trial`, `Ask` and `Structured`).

### H6. A result whose diffs and evidence fill a message cannot be returned (resolved in step 8)

* **Needed:** a `result` (and a final event) that can always be written, whatever a run accumulated.
* **Who:** hosts of runs with very large outputs, many diffs or much evidence.
* **Workaround:** the runtime refuses a `finish` output larger than 15 MiB of JSON at the decision, which leaves
  1 MiB for the run's ID, diffs, evidence and usage. A run whose diffs and evidence fill that room still completes
  with a `result` that is `internal` ("the reply cannot be written") on both transports. Large outputs belong in
  artifacts, which are read in chunks (section 8.11); workers could not create artifacts then (P1).
* **Proposed fix:** a result that refers to an artifact for what does not fit (an `output_ref`, as `value_ref`
  does for tool values), checked by the engine when the run completes.
* **Resolved in step 8** (protocol revision 1.4, sections 4.3, 5.3, 5.4, 8.4 and 8.10), by bounding the parts of
  a result where they enter instead of adding references. Evidence is bounded per item and per revision
  (`validation_failed`, `data.reason` `evidence_limit`, `data.bound`, path `/evidence/<index>`); `DiffRef.files`
  is left out when its list is longer than the limit; a `finish`, a `fail` or a controller's error reply whose
  result or final event would not fit fails the run with `controller_failed`, `data.reason` `result_too_large`,
  `data.limit`, `data.bound` `results.result_bytes` and `data.size`, checked after the gate; an `events` page
  holds fewer events when more would not fit. The bounds are runtime settings (`results.evidence_item_bytes`
  262 144, `results.revision_evidence_bytes` 4 194 304, `results.diff_files_bytes` 262 144,
  `results.result_bytes` 16 711 680, each with bounds; out of bounds is refused when the settings are read) and
  `reins_core::engine::ResultLimits`, which clamps into the same bounds. Error data follows one convention:
  `limit` is a number, `bound` names the bound, `size` is the measured value. Tested by `core/tests/results.rs`,
  `runtime/src/settings.rs::result_bounds_are_checked_naming_the_setting` and `runtime/tests/adversarial_host.rs`
  (`a_result_always_fits_the_line_limit_on_both_transports`, `a_failure_always_fits_the_line_limit_on_both_transports`,
  `the_result_bound_of_the_settings_reaches_the_engine`). Large outputs still belong in artifacts, which workers
  and host tools can create since phase 4 (P1).

### H7. A value near the nesting limit can make a derived message too deep (resolved in step 8)

* **Needed:** every message the runtime derives from an accepted one within the 128 levels of section 12.
* **Who:** receivers that enforce the limit, such as `reins-protocol`'s codec in a Rust host.
* **Workaround:** a free-form value (task input, a tool's value, an output) that nests nearly 128 levels in the
  message that brought it can be wrapped deeper elsewhere: an `event` notification wraps an event, a `Lease`
  wraps a request, an `events` page wraps events. A receiver that enforces 128 levels fails such a message at
  step 7 (a notification is discarded, a reply fails its request). Section 12 says so; the Go, Python and
  TypeScript bindings parse deeper values. Keep free-form values a few levels below the limit.
* **Proposed fix:** a limit on the nesting of free-form values, a few levels below that of messages, checked
  where they enter.
* **Resolved in step 8** (protocol revision 1.4, sections 2.5, 4.3 and 12 rule 8), as proposed. A runtime accepts
  free-form values of at least 100 levels (controller `state` 112) and delivers them in every message it derives,
  which wraps a value in at most 16 further levels, so every message stays within 128. A deeper value is refused
  where it enters: `start`, `signal` and `resolve` with `invalid_message` (`data.reason` `too_deep`, `data.limit`,
  `data.path`); a decision, including the `schema` of an `input` action, with `controller_failed`; a tool's or
  model's value or evidence with `validation_failed` (stage `output`); an adapter's error whose `data` is too deep
  with `tool_failed` or `model_failed` and the error without its `data` as `data.cause`. A stream delta deeper than
  100 levels is dropped. `reins_protocol::depth` holds the constants and the iterative measure. **Borderline:** a
  value of 101 to 124 levels that used to get through is now refused; `protocol/VERSIONING.md` and `CHANGELOG.md`
  say so, and the owner chose to ship it. Tested by `core/tests/nesting.rs` (among them
  `a_100_level_value_survives_every_derived_message`), `protocol/src/depth.rs` and the conformance scenario
  `payloads-nesting`.

## Step 8, phase 1: contracts, deadlines and the lease plane

Step 8 closes the roadmap ([`docs/roadmap.md`](roadmap.md)) in four phases, which together make protocol revision
1.4 ([`protocol/VERSIONING.md`](../protocol/VERSIONING.md), unreleased). Phase 1 settled the contracts every later
phase builds on: the script journal, the nesting floor, result bounds and the convention for limits in error
`data`, a reason for every stop, a deadline for every decide request and policy query, a structured refusal by the
runtime's settings, durable leases, the Go worker SDK, and the platform work that needs no new process model. All
four conformance runners pass every scenario over pipes and over HTTP where it applies (90 passed and 24 not
applicable each, [`conformance/MATRIX.md`](../conformance/MATRIX.md)).

### Status of the entries

| Entry | Status | Where |
|---|---|---|
| R1 | Resolved in step 8 | [R1](#r1-no-error-for-the-runtimes-settings-forbid-this-configuration-at-start-resolved-in-step-8); `remote_worker_not_allowed` comes with H3 (phase 2) |
| R3 | Resolved in step 8 | [R3](#r3-a-tool-cannot-report-unknown_outcome-from-invoke-partly-resolved-in-step-5-resolved-in-step-8) |
| R4 | Resolved in step 8 | [R4](#r4-policydecide-has-no-deadline-and-no-cancellation-resolved-in-step-8) |
| G4 | Resolved in step 8 | [G4](#g4-a-decide-request-does-not-carry-its-deadline-resolved-in-step-8) |
| G8 | Resolved in step 8 | [G8](#g8-the-script-journal-is-a-cross-language-contract-that-only-coresrcscriptrs-specifies-resolved-in-step-8); the journal entries of `spawn` and `join` (6.8.9) come with child runs (phase 3) |
| H2 | Resolved in step 8 | [H2](#h2-remote-workers-are-not-durable-across-a-runtime-restart-resolved-in-step-8) |
| H4 | Resolved in step 8 | [H4](#h4-a-closed-lease-tells-cancelled-from-deadline_exceeded-by-timing-resolved-in-step-8) |
| H5 | Resolved in step 8 | [H5](#h5-go-has-no-worker-sdk-resolved-in-step-8); the Go script helpers for trials and structured calls came in phase 4 |
| H6 | Resolved in step 8 | [H6](#h6-a-result-whose-diffs-and-evidence-fill-a-message-cannot-be-returned-resolved-in-step-8) |
| H7 | Resolved in step 8 (borderline reading, shipped) | [H7](#h7-a-value-near-the-nesting-limit-can-make-a-derived-message-too-deep-resolved-in-step-8) |
| P5 | By design; the audit is specified and tested | [P5](#p5-effect-records-are-visible-only-in-the-store-by-design-documented-in-step-8) |
| S2 | By design; now in section 8.10 | [S2](#s2-a-controller-cannot-put-a-diff-into-its-output-by-design-documented-in-step-8) |
| S3 | By design (R5) | [S3](#s3-a-workers-environment-is-cleared-by-design) |
| 1, 2, 3, 5, 7, 8, 9, G1, G2, G3, G7, P1, P2, P3, P6, P7, P8, S1, S4, S5, S7, H1, H3 | Open after phase 1; phase 2 closed 5, 7, 8, 9, G1, P3, P6, P7, H1 and H3, phase 3 closed G7, P2 and S7, and phase 4 closed 1, 2, 3, G2, G3, P1, P8, S1, S4 and S5 (see below) | [Step 8, phase 4](#step-8-phase-4-what-peers-see-and-serve) |

### Platforms and adapters in phase 1 (not entries of this file)

* **Windows build (WIN-BUILD).** Every crate and every test target builds and links for `x86_64-pc-windows-gnu`
  and passes clippy for it with `-D warnings`; tests that need `python3` or a POSIX shell are marked
  `#[cfg_attr(windows, ignore = …)]` or `#[cfg(unix)]` (57 in the adapters and `coding/`, 30 in the runtime), and
  `tests/platform_gates.rs` fails when such a test is not marked. `ci/cross-check.sh` runs the Windows and macOS
  builds and the Go `GOOS=windows` and `GOOS=darwin` vets with a scratch target directory. **Windows tests cannot
  run in this container**: Wine is installed but aborts at start for every program, so Windows support is verified
  by cross-compiling and linking, plus the Windows rules that can be exercised on Linux. Running
  `cargo test --workspace` on a Windows machine is a release step for the owner.
* **macOS (MACOS, recipe and `fullfsync`).** `cargo check` and clippy for `x86_64-apple-darwin` with header shims
  under `ci/macos-check/include` (there is no SDK here, so nothing links and no test runs: **macOS is type-checked
  only**). `Durability::Full` of `reins-sqlite` also sets `PRAGMA fullfsync` and `checkpoint_fullfsync`, which make
  SQLite flush with `F_FULLFSYNC` on macOS (`adapters/sqlite/tests/store.rs::durability_full_sets_fullfsync`).
  Workers dying with the runtime on macOS is phase 3.
* **`reins-tools`, the portable part of Windows support (WIN-TOOLS).** Aliases of `.git` are refused on every
  platform; name folding is detected and a path that collides with another spelling on disk is refused
  (`name_collision`); with the Windows rules, names Windows cannot hold are refused (`windows_name`), programs are
  looked up with `.exe` and `.com`, batch files are refused, the environment baseline adds the Windows variables,
  modes come from the manifests, links are refused (`links_unsupported`), renames are retried and read-only trees
  removed. These rules are tested on Linux through a test seam; see the "Platforms" section of
  [`adapters/tools/README.md`](../adapters/tools/README.md). The garbage-collection lock came in phase 2 (see
  below), and killing a command's children on Windows (job objects) is phase 3.
* **MCP revision (MCP-REV).** The targeted MCP revision was checked against the specification index on
  2026-12-16 ([`adapters/mcp/README.md`](../adapters/mcp/README.md)); `draft` is not targeted until it is
  released.

### Found and fixed during phase 1

The review of phase 1 found gaps in the new contracts themselves; each was fixed with a test that fails without
the fix:

* a `fail` action or a controller's error reply whose failed result would not fit a message is bounded like a
  `finish` (`core/tests/results.rs::a_failure_that_would_not_fit_fails_the_run_with_result_too_large`, and on both
  transports `runtime/tests/adversarial_host.rs::a_failure_always_fits_the_line_limit_on_both_transports`);
* the `schema` of an `input` action is depth-checked (`core/tests/nesting.rs::every_value_of_a_decision_is_checked_with_its_path`),
  and a delta deeper than 100 levels is dropped
  (`core/tests/nesting.rs::a_delta_too_deep_is_dropped_and_its_events_stay_within_the_limit`);
* a restored lease follows its run: it closes when the run ended, its renewals are capped, ended entries are
  forgotten, and at the reconciliation's deadline it answers `deadline_exceeded`; a crash at the `x-lease` mark or
  between an acknowledged reply and its commit leaves the call `unknown` or applied once, never executed again
  (`runtime/tests/lease_restart.rs`);
* the remote workers of the three bindings bound the deltas that wait during a transport failure, and count a
  lease's time from its answer, not from after reading the request (Go `TestHTTPLeaseDeltaBacklogIsBounded`,
  `TestHTTPLeaseTimeCountsFromItsAnswer`, and their Python and TypeScript twins).

## Step 8, phase 2: workspaces across runs, verified diffs, retention and ownership

Phase 2 added to protocol revision 1.4 (unreleased; [`protocol/VERSIONING.md`](../protocol/VERSIONING.md) says
why each change is not breaking). A revision now names content in every run, so a run can read, list and diff a
revision of another run of the same root; a workspace can be discarded; the runtime reclaims the workspaces and
records of final runs it is told to; the verified-diff format is specified, with fixtures that four appliers
play; a process takes over at once a run whose owner the operating system has ended; a host principal can be
limited to its own runs; and a remote worker can serve policies. All four conformance runners pass every scenario
over pipes and over HTTP where it applies (98 passed and 28 not applicable each,
[`conformance/MATRIX.md`](../conformance/MATRIX.md)).

### Status of the entries

| Entry | Status | Where |
|---|---|---|
| 5 | Resolved in step 8 | [5](#5-no-listing-or-read-of-a-workspace-at-a-revision-resolved-in-step-8) |
| 7 | Resolved in step 8 | [7](#7-no-read-only-tool-set-in-reins-tools-resolved-in-step-8) |
| 8 | Resolved in step 8; `OpenWorkspace.source` (`RevisionSource`) is a Rust API, with no member of `start` | [8](#8-revisions-belong-to-one-run-resolved-in-step-8) |
| 9 | Resolved in step 8 | [9](#9-no-listing-with-metadata-and-no-bounded-listing-resolved-in-step-8) |
| G1 | Resolved in step 8 (by specification) | [G1](#g1-the-store-is-a-setting-of-the-runtime-process-not-of-a-run-resolved-in-step-8) |
| P3 | Resolved in step 8 | [P3](#p3-only-rust-can-apply-a-verified-diff-resolved-in-step-8) |
| P6 | Resolved in step 8, on SQLite and on one machine | [P6](#p6-a-process-cannot-take-over-a-run-whose-owner-is-known-to-be-dead-resolved-in-step-8) |
| P7 | Resolved in step 8; the bindings' trial helpers discard their forks since phase 4 | [P7](#p7-a-trial-workspace-cannot-be-discarded-and-a-finished-runs-workspaces-are-never-reclaimed-resolved-in-step-8) |
| H1 | Resolved in step 8, with rule K of section 11.6 (a repeated announcement that negotiates `policies` but leaves out `provides.policies` keeps the policies of the one it replaces, when that one negotiated `policies` too) | [H1](#h1-host-served-policies-are-not-available-over-http-resolved-in-step-8) |
| H3 | Resolved in step 8, for host principals | [H3](#h3-principals-are-not-scoped-to-runs-resolved-in-step-8) |
| 1, 2, 3, G2, G3, G7, P1, P2, P8, S1, S4, S5, S7 | Open after phase 2; phase 3 closed G7, P2 and S7, and phase 4 closed the rest (see below) | [Step 8, phase 4](#step-8-phase-4-what-peers-see-and-serve) |

### Platforms and adapters in phase 2 (not entries of this file)

* **SQLite retention and space (SQLITE-RETENTION).** `delete_run` removes a final run in one transaction and
  `final_runs` lists the candidates from an index (migration 2 adds `ended_ms`). New files use
  `auto_vacuum = INCREMENTAL`, and `reclaim(pages)` gives free pages back so the file shrinks; every connection
  sets `journal_size_limit` (64 MiB). A file created before revision 1.4 keeps its size until
  `SqliteStore::compact` (offline, refused while another process holds an owner lock; `reins-runtime --compact`)
  converts it. See "Retention and space" in [`adapters/sqlite/README.md`](../adapters/sqlite/README.md#limits);
  every new write is in `adapters/sqlite/tests/crash_matrix.rs`.
* **SQLite on one machine (SQLITE-MULTIHOST).** Opening refuses a store whose file (after following links) is on a
  network or FUSE file system (`network_filesystem`): by `statfs` magic number on Linux, by type name on macOS and
  the BSDs, UNC paths on Windows; what cannot be identified is allowed, and `allow_network_filesystem`
  (`sqlite.allow_network_filesystem` in the runtime) opens it anyway for a setup where one host ever opens it.
  Several machines use one store through one runtime's HTTP transport; failover is moving the file, cold, to the
  next host. Only the Linux detection is tested here ([`docs/release-tests.md`](release-tests.md)).
* **Long names in the state directory (C21).** A name whose percent encoding would exceed 255 bytes is `%%` and the
  SHA-256 of the identifier, so long identifiers never collide with short ones
  ([`adapters/tools/README.md`](../adapters/tools/README.md)).
* **The garbage-collection lock (WIN-TOOLS).** The object store's partition lock `<state>/roots/<key>/lock` is
  taken with `File::try_lock_shared`/`File::try_lock` on Unix and with `share_mode` on Windows, from the standard
  library (Rust 1.89), without unsafe code. A collection takes one partition at a time and skips a partition in
  use.
* **A run created with its marks (M1).** `Engine::start_marked` stores the run's marks in the commit that creates
  it, so the runtime's `x-owner` (H3) is never missing after a crash (`core/tests/marks.rs`, and the crash rows
  of `core/tests/crash_matrix.rs`).
* **Platforms.** Windows: built and linked (`x86_64-pc-windows-gnu`) plus clippy, no test run (Wine does not
  start); macOS: `cargo check` plus clippy only. The Windows branches above (the partition lock, UNC detection,
  `-wal` and `-shm` next to a link) are compiled, not run.

### Found and fixed during phase 2

The review of phase 2 found these; each was fixed with a test that fails without the fix:

* a root file named like a drive (`c:notes.txt`) entered verified diffs that every applier refuses; the walk now
  leaves it out and reports it as skipped (`adapters/tools/src/path.rs::drive_like_first_segments_are_not_representable`,
  `adapters/tools/tests/tools.rs::names_like_drive_prefixes_stay_out_of_the_run_diff`);
* the bindings' appliers accepted aliases of `.git` (`GIT~1`, `.git.`, `.git:x`, `.g\u200cit`) and a link target
  holding a NUL byte, and wrote through a directory replaced by a link after the check; they now refuse the first
  two as `bad_path` and check the directories above a path again before each write (Go
  `TestVerifiedDiffRefusesGitAliases`, `TestVerifiedDiffRefusesANulInALinkTarget`,
  `TestVerifiedDiffWriteRechecksTheDirectories`, and their Python and TypeScript twins); section 5.6 now says it,
  with fixtures (`git-short-name-path`, `git-ignorable-path`, `git-trailing-dot-path`, `git-stream-path`,
  `link-to-git-alias`, `link-target-nul`), and `tools/validate.py` refuses a string member holding an unpaired
  surrogate escape (`surrogate-path`) and a mode that is not a string (`mode-not-string`);
* garbage collection held every partition lock while it read every marker, at every sweep; it now reads the
  markers without a lock, then locks and sweeps one partition at a time, and only after a release
  (`adapters/tools/tests/retention.rs::gc_locks_one_partition_at_a_time`,
  `::gc_keeps_what_a_snapshot_stored_after_the_markers_were_read`, `::gc_runs_only_when_something_may_be_garbage`);
* the network file system check looked at the directory of a link, not of the file SQLite uses
  (`adapters/sqlite/tests/adversarial.rs::a_link_to_a_file_on_a_network_filesystem_is_refused`);
* an owner registered without its lock could leave an unlocked lock file, which another process read as a dead
  owner (`adapters/sqlite/src/owners.rs::an_owner_registered_without_its_lock_never_reads_as_ended`);
* the retention sweep counted and logged repeated releases for ever, and the default `Store::final_runs` read
  every run per call (`runtime/src/retention.rs::a_released_run_is_not_counted_or_logged_again`,
  `core/src/store.rs::the_default_final_runs_reads_a_bounded_number_of_runs_per_page`);
* in the specification: a `finish` whose candidate workspace was discarded is rejected by the gate (sections 10.9
  and 10.10; now played by `workspaces-discard-fork` in all four runners), an applier may refuse what it or its platform cannot apply with a reason of its own (section 5.6), and
  five conformance scenarios and an HTTP fixture gave a reason that no longer held after H1;
  `adapters/tools/tests/vdiff_fixtures.rs` no longer tolerates any deviation of `reins-tools` from a fixture;
* the runtime replaced the policies of a remote worker with every announcement, so while a restarting instance
  announced twice, a policy query leased in between was denied; it now follows rule K of section 11.6 (H1;
  `runtime/tests/remote_workers.rs::a_restarting_instance_does_not_withdraw_the_policy_of_the_others`, and
  `runtime/src/lease.rs::an_announcement_that_leaves_out_the_policies_keeps_those_in_effect`,
  `::an_empty_list_of_policies_withdraws_them`, `::an_announcement_without_the_capability_replaces_the_policies`);
* `reins-tools` refused aliases of `.git` and a NUL in a link target only in its writer, after reading the state
  of the paths, so a diff with such a path and a stale base gave `stale_revision`; its step 2 check now refuses
  such a path before the state of any path is read, and its step 8 check refuses such a link target before
  anything is written, both with `bad_path` and `data.file`
  (`adapters/tools/tests/vdiff_strict.rs::a_path_with_a_git_alias_is_refused_before_its_base_is_read`,
  `adapters/tools/src/verified/strict.rs::paths_with_a_git_alias_break_step_2`,
  `::a_path_with_a_git_alias_is_refused_while_the_diff_is_read`,
  `::link_targets_with_a_git_alias_or_a_nul_break_step_8`,
  `::a_link_into_a_git_alias_or_with_a_nul_is_refused_at_step_8`).

The manifests of `reins-coding`, `reins-bench` and the facade declared Rust 1.88, below the 1.89 that
`reins-tools` needs (`File::try_lock`); they now declare 1.89 ([`docs/releasing.md`](releasing.md), section 1).

### Left open by phase 2, settled in phase 4

* **`retry_after_ms`** (P6): the bindings read it since phase 4 (Go `reins.RetryAfter` and `reins.IsRunOwned`,
  Python `retry_after` and `is_run_owned`, TypeScript `retryAfterMs` and `isRunOwned`, each clamped to an hour),
  and `examples/port` waits for it before it resumes a run another process owns. By design, an embedder of
  `reins-core` without the runtime does not get it: the runtime computes it from the owner's lease in the store
  (`Store::head`), which such an embedder can read itself.
* **`RevisionSource`** (8): by design a Rust API of the workspace provider, with no member of `start` and no
  binding part. A child run's workspace is opened from its parent's revision by the engine (C10); a host has no
  reason to name one.
* **Trial helpers** (P7): done in phase 4. The trials of Python, TypeScript and Go discard their fork when
  `run_info` lists `workspace.discard` (see P7).

## Step 8, phase 3: child runs and contained processes

Phase 3 added to protocol revision 1.4 (unreleased; [`protocol/VERSIONING.md`](../protocol/VERSIONING.md) says
why each change is not breaking). A controller that negotiated `children` can `spawn` child runs and `join` them
(sections 6.4 and 10.11), in Rust and in the script controllers of Go, Python and TypeScript, over pipes and over
HTTP; a child can apply its diff to the parent's workspace through `workspace.apply_patch` with `diff_ref`, which
is resolved and checked for conflicts before the policy is asked; the runtime contains every process it starts
(a resident launcher with limits on Linux and macOS, a sandbox on Linux, job objects on Windows) and can refuse
the isolation claims of its peers; MCP servers can be reached over Streamable HTTP and can ask for input; and the
Go script controller detects a script that blocks. All four conformance runners pass every scenario over pipes
and over HTTP where it applies (115 passed and 25 not applicable each, plus the 3 `raw` scenarios;
[`conformance/MATRIX.md`](../conformance/MATRIX.md)). [`docs/roadmap.md`](roadmap.md), section 1, records how
child runs were built and the answers to their eight open questions.

### Status of the entries

| Entry | Status | Where |
|---|---|---|
| P2 | Resolved in step 8: process workers are contained by the runtime (launcher, limits, sandbox on Linux); on Windows they are contained by job objects, without limits | [P2](#p2-a-worker-tools-isolation-is-the-workers-own-claim-resolved-in-step-8) |
| S7 | Resolved in step 8: `isolation.peer_claims` `refuse` disables the claims of host and remote tools with `not_contained` | [S7](#s7-host--and-worker-served-tools-declare-an-isolation-level-the-runtime-does-not-provide-clarified-in-step-6-resolved-in-step-8) |
| G7 | Resolved in step 8, in the Go binding, as a heuristic over goroutine dumps (`WithBlockedLimit`) | [G7](#g7-go-cannot-tell-that-a-script-waits-on-something-other-than-its-context-resolved-in-step-8) |
| 1, 2, 3, G2, G3, P1, P8, S1, S4, S5 | Open after phase 3; phase 4 closed them all (see below) | [Step 8, phase 4](#step-8-phase-4-what-peers-see-and-serve) |

Child runs themselves (items C1 to C21 of the design) were never an entry of this file; they depended on entries
8 and P7 (phase 2) and G8 (phase 1), which are resolved. Where each item landed:

| Item | What was built | Where |
|---|---|---|
| C1 | The capability `children`, offered unless `children.enabled` is `false` | `core/src/engine/children.rs`; `runtime/tests/host.rs::children_are_not_offered_when_the_settings_turn_them_off`; scenario `children-not-negotiated` |
| C2 | `spawn` as an effect: checks in a fixed order (`fan_out`, `duplicate_key`, `grant_not_held`, `unknown_controller`, `budget`, `run_exists`), all children or none, child run IDs `<effect>/<key>` (above 179 characters: the first 100 characters of the effect, `/~` and 16 hex digits of a SHA-256) | `core/src/ids.rs::child_run_id`, `core/src/engine/children.rs`; `core/tests/spawn.rs` |
| C3 | `ChildSettings` and the runtime's `children.*`: `per_spawn` 8 (1 to 64), `per_run` 32 (1 to 256), `depth` 2 (1 to 8), `concurrency` 4 (1 to 64), `engine_active` 64 (1 to 1024), `output_bytes` 1 MiB (1024 to 8 MiB), `join_bytes` 8 MiB (64 KiB to 12 MiB) | `core/src/engine/children.rs`; `runtime/src/settings.rs` (an out-of-bounds value is refused at load, naming the path) |
| C4 | Budget shares and reservations; `budget_exceeded.reserved` | `children.rs::integer_shares`, `::cost_shares`; section 10.8 |
| C5 | A child's configuration and controller (any controller of the parent's source, `unknown_controller` otherwise) | `core/tests/spawn.rs`; scenario `children-validation` |
| C6 | `Phase::Join`, the join errors (`not_a_child`, `already_joined`, `too_large`), no join deadline | `core/tests/spawn.rs`; fixture `join-error-not-a-child.json` |
| C7 | Admission under `max_concurrency` and `children.engine_active`; a supervisor on the engine's watch tick | `core/tests/children.rs`; scenario `children-concurrency` |
| C8 | The cancellation cascade, with the reason "the parent run <id> ended", also for children created while the parent ends | `core/tests/children.rs::a_cancel_while_children_are_created_reaches_every_child`; scenario `children-cancel-cascade` |
| C9 | Recovery of every phase; crash coverage of every new write | `core/tests/crash_matrix.rs`, `adapters/sqlite/tests/crash_matrix.rs`, `core/tests/races.rs::two_engines_share_a_parent_and_its_children`, `adapters/sqlite/tests/multiprocess.rs::a_killed_process_during_a_join_is_completed_by_another`; scenario `children-recovery-kill-during-join` |
| C10 | A child's default workspace opened from the parent's revision (`RevisionSource`), with the same identifier | `core/tests/children.rs`; scenario `children-child-approval` |
| C11 | `workspace.apply_patch` with `diff_ref: {run, ref}`, resolved before the policy: its paths, `base_hashes` and a `patch_ref` reach the policy and the approval; a conflict with what the parent changed since the child's base is `stale_revision` with `data.paths` | `core/src/engine/diff_ref.rs`, `adapters/tools/src/tools/files.rs`; `adapters/tools/tests/diff_ref.rs`, `core/tests/children.rs::a_diff_ref_is_resolved_and_checked_before_the_policy_is_asked`; scenario `children-conflict` |
| C12 | Joined evidence at the parent's gate, with its original binding, within `results.evidence_item_bytes` and `results.revision_evidence_bytes` | `core/src/engine/bounds.rs::joined_evidence_over`; `core/tests/children.rs::joined_evidence_counts_against_the_evidence_bound_of_its_revision` |
| C13 | The runtime resolves a child's extensions and workers: inherited marks (`x-origin`, `x-owner`, `x-remote-worker/<w>`, never `x-lease/*`), `host_serves` from the run's own `x-origin` | `runtime/src/ops.rs`, `runtime/src/resolver.rs`; `runtime/tests/mixed_mode.rs::a_child_of_an_http_run_does_not_use_pipe_host_extensions` |
| C14 | `child.started` and `child.finished` in the parent's log, `run.started.parent` in the child's, `RunInfo.parent`; `result` unchanged | scenario `children-spawn-join` |
| C15 | Retention of trees: a child is never reclaimed alone; a root with all its descendants, children first | `runtime/src/retention.rs` (`a_tree_is_reclaimed_together_children_first`, `a_tree_interrupted_before_its_root_is_finished_by_the_next_sweep`) |
| C16 | `spawn` and `join` in the four script controllers, journaled (section 6.8.9) | `core/src/script.rs`, `bindings/go/script_children.go`, `bindings/python/src/reins/script.py`, `bindings/typescript/src/script.ts`; the journal fixtures |
| C17 | The category `children` and its nine scenarios, in all four runners | `conformance/scenarios/children-*.json` |
| C18 | The plan's exit test: five children of a planner, a conflict resolved by the controller, a merge whose evidence counts at the parent's gate | `adapters/tools/tests/exit.rs::children_produce_checked_patches_and_the_controller_resolves_a_conflict`, and its twin on memory workspaces, `core/tests/children.rs::exit_test_on_memory_workspaces` |
| C19 | The specification of revision 1.4 for child runs (4.3, 6.2, 6.4, 6.8.9, 8.14, 10.8 to 10.11, section 15), fixtures and `VERSIONING.md` | `protocol/` |
| C20 | This documentation: [`docs/roadmap.md`](roadmap.md) section 1, `core/README.md` ("Child runs"), `runtime/README.md` ("Child runs"), `adapters/tools/README.md` (`diff_ref`), the bindings' READMEs, `conformance/README.md`, [`docs/release-tests.md`](release-tests.md), `CHANGELOG.md` | |
| C21 | Long names in the state directory hashed | phase 2 (see above) |

### Platforms and adapters in phase 3 (not entries of this file)

* **Platforms.** Windows: built and linked (x86_64-pc-windows-gnu) plus clippy, no test run (Wine does not start);
  macOS: cargo check plus clippy only. Everything below that is specific to Windows or macOS is compiled, not run;
  the tests that only Windows runs are listed in [`docs/releasing.md`](releasing.md), section 3, as a step for the
  owner.
* **Windows supervision (WIN-SUPERVISION), as the owner decided it.** A new crate, `reins-sys` (`sys/`), wraps
  Windows job objects in safe code over `win32job` 2.1 (which brings `windows` 0.62 and `thiserror` 1.0): a
  kill-on-close job (`KillOnCloseJob`) and `contain_current_process()`. The runtime puts itself in such a job at
  start (`RuntimeOptions::with_kill_on_exit_job`), so every launcher, worker, MCP server and command it started
  ends with it however it ends; if an outer job forbids it, it writes one line to standard error and workers end
  when their input closes. The launcher creates a nested job for the tree it starts. Ctrl-C, Ctrl-Break, closing
  the console, log-off and shutdown stop the runtime as SIGTERM does on Unix. **There are no resource limits on
  Windows:** `win32job` has no memory or CPU-time limit, so `workers.limits` and `tools.limits` are refused when
  the settings are loaded, naming the member, and point 5 of section 10.2 of the build plan (limits through a job
  object) is not done. The sandbox is Linux only. See [`sys/README.md`](../sys/README.md).
* **Killing a command's children on Windows (WIN-TOOLS `kill_group`).** With a launcher, the executor ends the
  launcher, whose job ends the command's tree; without one, each command is put in a job of its own right after
  it starts and the job is closed when the command ends, is cancelled or times out (a process the command starts
  before the assignment escapes it; the launcher has no such window). MCP servers are contained the same way.
* **Workers dying with the runtime on macOS (MACOS).** The launcher polls `getppid` every 100 ms and ends its
  group when its parent is gone; this is the one Unix code path (Linux runs it in the tests). `memory_mb` is
  refused on macOS, naming the member. Type-checked only.
* **MCP over Streamable HTTP (MCP-HTTP).** `reins-mcp` reaches a server by `url` with a bearer token read from a
  file or a variable at start (sent to that URL only, never in an event, error or log line), with the legacy
  Streamable HTTP fallback and bounds on every answer (`mcp.http.max_response_bytes`, `max_notifications`,
  `max_concurrent`, `connect_ms`); redirects are not followed, and the 2024-11-05 HTTP+SSE transport is refused.
  `reins-mcp` needs Rust 1.88. Tests run offline against `adapters/mcp/tests/fixtures/http_server.py`.
* **MCP servers that ask for input (MCP-INPUT).** Elicitation and sampling requests of a modern server reach the
  run as a `tool_failed` with `data.reason` `input_required` (section 6.8.8); the controller answers with `input`
  or `model` actions and the companion tool `mcp.<server>`, and the script helpers `mcp_call` (Rust, Python),
  `MCPCall` (Go) and `mcpCall` (TypeScript) run that loop. Roots are answered by the client itself
  (`input_rounds`). Continuations are bounded (`mcp.continuations`, `mcp.continuation_ms`), single-use and bound to
  their run.

### Found and fixed during phase 3

The review of phase 3 found these; each was fixed with a test that fails without the fix:

* a `workspace.apply_patch` with `diff_ref` reached the policy with no paths, no `base_hashes` and no `patch_ref`,
  so path rules and path-bound approvals did not apply to it; the reference is now resolved before the policy is
  asked (`core/src/engine/diff_ref.rs`; `core/tests/children.rs::a_diff_ref_is_resolved_and_checked_before_the_policy_is_asked`),
  and the scenario `children-conflict` now defers `workspace.apply_patch` and checks that the merge's approval
  carries the child's `patch_ref` and that the second merge is refused with `stale_revision`;
* a sandboxed worker could write the workspace copies of every run; it now writes only its own run's directory and
  local root (`runtime/tests/containment.rs::a_sandboxed_worker_writes_only_its_own_runs_workspaces`; the
  directory created ahead of the start is covered by
  `adapters/tools/tests/retention.rs::a_run_directory_created_ahead_is_used_as_it_is`);
* the sandbox left the session sockets reachable; `/run`, `/var/run` and `XDG_RUNTIME_DIR` are now hidden and the
  session variables removed (`adapters/tools/tests/sandbox.rs::sandbox_hides_the_runtime_sockets`,
  `runtime/tests/containment.rs::a_sandboxed_worker_reaches_no_runtime_socket`);
* children created while their parent was being cancelled could outlive it
  (`core/tests/children.rs::a_cancel_while_children_are_created_reaches_every_child`);
* joined evidence did not count against the evidence bounds of the parent's revision
  (`core/tests/children.rs::joined_evidence_counts_against_the_evidence_bound_of_its_revision`);
* answers to a legacy MCP server's requests were posted by unbounded tasks
  (`adapters/mcp/tests/http.rs::answers_to_a_legacy_server_are_bounded`);
* the crash matrices of trees now apply the children's diffs through `diff_ref` and give children inherited marks,
  and check both after every fault (`core/tests/crash_matrix.rs`, `adapters/sqlite/tests/crash_matrix.rs`);
* new tests that run `python3` had no Windows gate (`tests/platform_gates.rs`);
* the Rust script's `spawn` accepted child specifications the schema refuses (a budget member out of range, a
  grant given twice), so the four script controllers disagreed; it now refuses them with `bad_arguments`, naming
  the child (`core/tests/script.rs::a_child_the_schema_refuses_fails_the_decide_call`, and the journal fixture
  `echo-spawn-join-bad-arguments`, which every binding plays);
* in the specification: section 10.12 promised that `process` ends everything a tool starts, which a descendant
  that calls `setsid` escapes (now qualified; `sandbox` does end it), and section 10.8 now gives the share rule
  the engine applies (the parent keeps two steps; a cost share of 0 refuses the spawn); the lib test of
  `core/src/script.rs` that used a `spawn` entry as an example of a foreign state was wrong once `spawn` became an
  entry type.

### Left open by phase 3, settled in phase 4

* **Windows limits.** Owner-only: there are no resource limits on Windows (`workers.limits` and `tools.limits`
  are refused there), and whether a release on Windows ships without them is a decision for the owner
  ([`docs/releasing.md`](releasing.md)).
* **Windows and macOS tests.** Owner-only: the Windows and macOS code is compiled, not run here;
  [`docs/releasing.md`](releasing.md) lists the test runs, phase 4's Windows branches of the bindings included.
* **`setsid` at the level `process`.** Done on Linux in phase 4: the resident launcher is a child subreaper and
  ends every descendant whose parent chain reaches it, in its group or not, when the command ends, at its
  deadline and when it is cancelled, and the runtime does the same for the processes a killed worker started in
  a session of their own (see P2). By design elsewhere: macOS has no subreaper, a command run without a launcher
  is not followed, and `sandbox` (its own PID namespace) ends everything on Linux in any case.
* **The sandbox hides only the usual socket directories** (`/run`, `/var/run` and `XDG_RUNTIME_DIR`). By design:
  a socket bound on another readable path stays reachable, as section 10.12 says.
* **A sandboxed worker whose run fails to start** no longer leaves an empty directory: the runtime removes it
  (`runtime/tests/containment.rs::a_run_whose_start_fails_after_its_workers_started_leaves_no_directory`).
* **The cascade under two processes.** Tested on SQLite since phase 4
  (`adapters/sqlite/tests/multiprocess.rs::two_processes_cascade_one_tree_at_once`).

## Step 8, phase 4: what peers see and serve

Phase 4 completed protocol revision 1.4, which is still unreleased
([`protocol/VERSIONING.md`](../protocol/VERSIONING.md) says why each change is not breaking). A controller that
negotiates `run_info` learns its run's tools, model features, verification requirement, grants and options;
hosts and workers declare a capability set per controller and change what they serve on a live connection;
context builders and observers can be served by hosts and workers; workers, host tools and in-process tools read
and create artifacts during a call; models answer structured requests and read images and documents; the Go
script helpers reach parity (`Trial`, `Ask`, `Structured`); the bindings stop runtimes in a way that also works
on Windows; and offline wire recordings stand in for live model APIs. All four conformance runners pass every
scenario over pipes and over HTTP where it applies (136 passed and 38 not applicable each, plus the 3 `raw`
scenarios; [`conformance/MATRIX.md`](../conformance/MATRIX.md)). No entry of this file is open.

### Status of the entries

| Entry | Status | Where |
|---|---|---|
| 1 | Resolved in step 8 (capability `run_info`; run-aware factories in Rust) | [1](#1-controllers-cannot-learn-the-runs-tool-specifications-resolved-in-step-8) |
| 2 | Resolved in step 8 (`run_info.verify`) | [2](#2-controllers-cannot-see-the-runs-verification-requirement-resolved-in-step-8) |
| 3 | Resolved in step 8 (Rust API) | [3](#3-the-agent-layer-has-no-per-run-controller-options-resolved-in-step-8) |
| G2 | Resolved in step 8 (`provide`, section 8.15; a new announcement over HTTP) | [G2](#g2-what-a-host-serves-is-fixed-by-its-hello-resolved-in-step-8) |
| G3 | Resolved in step 8 (per-controller capability sets, section 3.2) | [G3](#g3-capabilities-are-negotiated-per-connection-not-per-served-controller-resolved-in-step-8) |
| P1 | Resolved in step 8 (capability `artifacts`, sections 7.10, 8.11 and 8.16, lease steps) | [P1](#p1-workers-cannot-read-or-create-artifacts-resolved-in-step-8) |
| P8 | Resolved in step 8 for context builders and observers (section 7.9); verifiers stay reserved and the store stays a setting of the runtime, by design | [P8](#p8-context-builders-verifiers-observers-and-stores-cannot-be-served-by-a-host-or-a-worker-resolved-in-step-8) |
| S1 | Resolved in step 8 (structured output and media, section 7.7; the tool convention specified) | [S1](#s1-no-structured-model-call-resolved-in-step-8) |
| S4 | Resolved in step 8 (`ToolCall::artifacts`) | [S4](#s4-in-process-tools-have-no-artifact-api-in-reins-core-resolved-in-step-8) |
| S5 | Resolved in step 8 (in `reins-mcp`) | [S5](#s5-toolspecoutput_schema-cannot-describe-an-mcp-tools-structured-output-resolved-in-step-8) |
| Every other entry | Resolved in steps 5 to 8, or by design (P5, S2, S3) | the entries and the status tables above |

Where each item of the phase landed (the rows of the design, E1 to E12, are the specification's; the rest are
the code's):

| Item | What was built | Where |
|---|---|---|
| Run information | `run_info` in decide requests, bounded by `controllers.run_info_bytes` (2 MiB; with `children.join_bytes` at most 14 MiB together), resolved again at recovery, never stored or journaled | `core/src/controller.rs`, `runtime/src/resolver.rs`; `core/tests/run_info.rs`, `runtime/tests/provide.rs` |
| Per-controller sets | `ProvidedController.capabilities` in `provide`, a worker's `hello` result and an announcement; applied at resolution, lease and recovery | `runtime/tests/provide.rs`, `runtime/tests/workers.rs`, `runtime/tests/remote_workers.rs` |
| `provide` | Add, replace and withdraw on a live pipe connection, all or nothing, within `host.max_*` (controllers 256, tools 1024, models 256, policies 64, context builders 64, observers 16) | `runtime/tests/provide.rs` |
| Served context builders and observers | `context:<name>` per model attempt (items bounded by `context.items`, 4096); `observer:<name>` batches bounded by `observers.*`, flushed until one instant when a run ends | `runtime/src/observe.rs`; `runtime/tests/served.rs`, `runtime/tests/workers.rs` |
| Artifacts of a call | `artifact` and `put_artifact` for hosts and workers, the lease steps `artifact_read` and `artifact_put`, bounded by `artifacts.*` (4 MiB a put, 64 puts and 32 MiB a call, 1024 reads a call, 256 MiB a run) and by 16 requests at once per worker connection; crash coverage of every new write | `core/src/artifacts.rs`, `runtime/src/worker.rs`; `core/tests/artifacts.rs`, `core/tests/crash_matrix.rs`, `runtime/tests/lease_restart.rs` |
| Structured output and media | `ChatRequest.structured`, `ChatOutput.structured`, the chat features `structured`, `image` and `document`, image and document blocks bounded by `media.*` (5 MiB a block, 8 MiB a call) | `core/src/engine/media.rs`, `adapters/models/`; `core/tests/models.rs` |
| Script helpers | `ctx.structured` in the four scripts; the tool convention of the ask helpers in Go, Python and TypeScript, one byte sequence; Go `Trial` with `Close` | `core/src/script.rs`, `bindings/go/script_helpers.go`; the journal fixtures `echo-structured` and `echo-trial-ask` |
| MCP | Large results through the call's handle; the output schema wrapper; sampling with images for a provider with the `image` feature | `adapters/mcp/`; `adapters/mcp/tests/client.rs`, `adapters/mcp/tests/input.rs`, `runtime/tests/mcp.rs` |
| Conformance | The category `host-extensions` (ten scenarios) and seven more `workers-*` scenarios, in all four runners | `conformance/scenarios/` |

### Platforms and adapters in phase 4 (not entries of this file)

* **Platforms.** Windows: built and linked (x86_64-pc-windows-gnu) plus clippy, no test run (Wine does not start);
  macOS: cargo check plus clippy only. The Windows branches this phase added to the bindings were run on Linux
  with the platform injected, not on Windows; [`docs/releasing.md`](releasing.md) lists them among the owner's
  test runs.
* **Stopping runtimes on Windows (WIN-BINDINGS).** Go starts a runtime it owns with `--stdio` on Windows and stops
  it by closing that input (`internal/httpruntime/stop.go`; the previous draft's console control event needed a
  foreign call and was removed), and `worker.ServeHTTP` stops on `os.Interrupt` and SIGTERM, which cover Ctrl-C,
  Ctrl-Break, closing the console, log-off and shutdown. Python handles SIGBREAK with `signal.signal` and, on
  Windows, only checks that the standard output handle is not shared, warning when it is (redirecting it would
  need a foreign call, which the rules exclude). TypeScript handles SIGBREAK and starts children with standard
  output sent to standard error (`childStdio`).
* **Model adapters.** Anthropic and OpenAI answer structured requests (`output_format`, `response_format`) and send
  image and document blocks; each declares its chat features, and an answer without the structured value is
  `model_failed` `no_structured_output`.
* **Wire recordings (LIVE-TESTS).** `adapters/models/tests/wire/{anthropic,openai}/` hold eight cases per
  provider (text, tool call, structured, image, refusal, `max_tokens`, stop sequence, unknown event), 48 files
  with `source` `synthetic` and the model name `recorded-model`. The tests replay them through local servers,
  check both the request sent and the parse (`wire_recordings_replay`), and check that they are scrubbed and hold
  no secret and no model identifier (`wire_recordings_are_scrubbed`); `coding/tests/recorded.rs` replays a repair
  (`a_recorded_model_fixes_the_failing_test`). They were written, not recorded from a live API: no model provider
  was called and no key was available. The recorder mode (`REINS_LIVE_RECORD_DIR`, in the ignored live tests)
  is for the owner ([`docs/releasing.md`](releasing.md)).
* **Child processes that start a new session (Linux).** The resident launcher is a child subreaper and ends every
  descendant of the command, in its group or not, when the command ends, at its deadline and when it is
  cancelled; the runtime does the same for a killed worker (see P2). macOS has no subreaper.

### Found and fixed during phase 4

The review of phase 4 and its end-to-end tests found these; each was fixed with a test that fails without the
fix:

* a process worker's `artifact` and `put_artifact` requests were served without a bound, each in a task of its
  own; at most 16 of a connection's requests are now served or answered at once, and the connection is not read
  while none is free (`runtime/src/worker.rs`, with tests in `runtime/tests/workers.rs`);
* a run's observers were flushed one after another, each with its own deadline, so a run with many observers
  kept its workers up longer than `observers.flush_ms`; they now share one deadline (`runtime/src/observe.rs`);
* a wire recording could hold a model identifier outside the member `model`; the scrubber and the recorders now
  refuse any model name but `recorded-model` (`adapters/models/tests/support/wire.rs`);
* a Go `Trial` whose script discarded the fork itself asked to discard it again at `Close`; it now records every
  `workspace.discard` it asked for, as Python and TypeScript do;
* the Go HTTP client did not route runs to controllers added with `Update`, and a client connected with no served
  items never did; found by the end-to-end tests of phase 4 and fixed there;
* the Rust `ScriptController` declared `run_info` but dropped it when the engine served it, so a Rust script read
  no run information (`core/tests/script.rs::a_script_served_by_the_engine_reads_the_runs_run_info`);
* five `put_artifact` answer fixtures stated byte counts that did not match their content; `validate.py` now
  checks the length and digest of every put answer and the offsets of every read chunk (check 17);
* the three bindings' ask and trial helpers had no shared fixture; the journal fixture `echo-trial-ask` and
  cases 20 to 24 of `args-digests.json` now pin their requests, and `core/tests/script_fixtures.rs` checks them;
* in the specification: section 10.12 understated what the launcher ends on Linux and now says what it reaches
  and what it does not; section 7.7 and 6.8.3 say that a `null` structured value is no answer, as every helper
  treats it.

### Release steps only the owner can take

What is left is not an entry of this file; [`docs/releasing.md`](releasing.md) lists each step:

* `cargo test --workspace` and the bindings' tests on real Windows and macOS hosts, the Windows branches of the
  bindings included;
* live wire recordings with the owner's keys through `REINS_LIVE_RECORD_DIR`, replacing or confirming the
  synthetic ones;
* the sign-off of `reins-sys`, the one crate that calls the Win32 API, through `win32job`;
* the decision whether a release on Windows ships without resource limits;
* the decision on the one foreign call of the bindings, `SetStdHandle` in the Go worker SDK on Windows;
* package names and publishing.
