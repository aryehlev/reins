# Missing public primitives

The plan asks that the default coding loop, the reviewer and every later built-in be ordinary
consumers of the SDK: they may use only the public API that any host, binding or worker can use, and
every primitive they needed and did not find is documented here rather than added as a private hook.
Each entry says what was needed, who needs it (an in-process controller in Rust, a controller in a
worker process speaking the wire protocol, a host, or a context builder), how the crate works around
it today, and the fix we propose. Nothing here was changed in `protocol/` or `core/`; the fixes are
proposals for a later version.

Entries are grouped by the step that found them. Step 4 is `reins-coding` (`coding/`).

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

### 4. `Agent` has no `shutdown`

* **Needed:** a process that stops cleanly releases the leases of its runs and stops their tasks, so
  that another process can take over at once.
* **Who:** hosts that use the `Agent` layer (`CodingAgent`, `ReviewAgent`).
* **Workaround:** this is a gap in ergonomics only. `Engine::shutdown` takes the engine by value and
  `Agent` and every `Run` hold it in an `Arc`; once the host drops its runs and its agent after
  cloning `agent.engine()`, `Arc::try_unwrap` gives the engine back and `shutdown().await` releases
  the leases. A run that waits for the host (an approval, an input) holds no lease at all (the
  lease is held only while a run is `running`), so an answer can go to another process at once even
  when the first one just dies: `tests/exit.rs` shuts the first engine down that way and answers the
  approval in a second engine without moving its clock. Only a run that was `running` when its
  process died keeps its lease until it expires (60 s).
* **Proposed fix:** `Agent::shutdown(self)` (failing, or waiting, while `Run` handles are held), or
  `Engine::shutdown(&self)`, so a host does not need to know that the engine sits in an `Arc`.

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

### 6. Controller factory errors lose `data.path`

* **Needed:** a factory that validates `config.controller.options` against a schema reports where the
  options are wrong (`data.path`, as every other `validation_failed` does).
* **Who:** in-process controllers registered with `EngineBuilder::controller_factory`.
* **Workaround:** the engine wraps the factory's error into a new `validation_failed` (`data.stage`
  `config`) whose `data` holds only `stage` and `reason`; `reins-coding` therefore writes the JSON
  pointer into the message as well ("repair-options.schema.json does not accept /max_repairs: ...").
* **Proposed fix:** keep the factory's `data.path`, and the factory's error as `data.cause`.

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
  file: for a large repository the whole list is built to show a few hundred entries, and a special
  file (a named pipe) can block the read (a `reins-tools` issue reported separately).
* **Proposed fix:** `Workspace::list_entries(prefix, limit)` returning `path`, `size` and `kind`
  (file, directory, link, other) from metadata, with a default built on `list` for existing
  implementations.
