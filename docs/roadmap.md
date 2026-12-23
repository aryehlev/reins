# Roadmap

What Reins does not do yet, and how the known gaps were closed. Section 1 records how the first item of the
plan's "Later" row, parallel workers (child runs), was built in step 8, phase 3, with the answers to its open
questions. Section 2 covers the rest of that row. Section 3 lists what is left before a release: steps only the
owner can take. Section 4 lists what step 8 closed. Nothing here is a commitment to a date.

Step 8 closed this roadmap in four phases, which together make protocol revision 1.4, complete and still
unreleased: phase 1, contracts, deadlines and the lease plane; phase 2, workspaces across runs, verified diffs,
retention and ownership; phase 3, child runs (section 1) and contained processes; phase 4, what peers see and
serve (all in section 4). Every entry of [`missing-primitives.md`](missing-primitives.md) is resolved, or
recorded as by design with its reason. Package names, publishing and the other release steps stay with the owner
(section 3), and container or remote-sandbox workspaces and learning stay in section 2.

The plan's row:

> Later: Parallel workers, remote execution, richer retrieval, language-specific tooling and optional learning.
> Exit test: Independent workers produce checked patches. Overlapping edits trigger explicit conflict handling.

and its section 5: "Add child tasks with inherited restrictions, smaller budgets, bounded fan-out and explicit
joins after single-run recovery works. Return child evidence to the parent for conflict resolution and
verification."

## 1. Parallel workers: child runs (done in step 8, phase 3)

### 1.1 What was built

Child runs are implemented end to end in protocol revision 1.4 (unreleased): the specification (sections 4.3,
6.2, 6.4, 6.8.9, 8.14, 10.8 to 10.12 and 15, with fixtures), the engine (`reins-core`, on memory and SQLite
stores), the runtime, the tools, the script controllers of Rust, Go, Python and TypeScript, and the conformance
category `children`, which all four runners pass over pipes and over HTTP
([`conformance/MATRIX.md`](../conformance/MATRIX.md)). The plan's exit test passes:
`adapters/tools/tests/exit.rs::children_produce_checked_patches_and_the_controller_resolves_a_conflict` (five
children of a planner produce checked patches, the second of two overlapping diffs is refused with
`stale_revision` and the controller resolves the conflict, the merge's evidence counts at the parent's gate), with
a twin on memory workspaces in `core/tests/children.rs::exit_test_on_memory_workspaces`. Where each item of the
design landed is in [missing-primitives.md, "Step 8, phase 3"](missing-primitives.md#step-8-phase-3-child-runs-and-contained-processes);
how the engine does it is in [`docs/reference/core.md`](reference/core.md#child-runs), and the runtime's
settings and workers of children are in [`docs/reference/runtime.md`](reference/runtime.md#child-runs).

What the protocol had reserved since revision 1.0 (the capability `children`, the actions `spawn` and `join`,
their controller events, the host events `child.started` and `child.finished`, `run.started.parent`,
`budget.max_concurrency`, and the rules of sections 10.8, 10.9 and 10.11) is unchanged in shape; revision 1.4
fills in what it left open (the answers below) and adds `budget_exceeded.reserved`, the `spawn` and `join` entries
of the script journal, and the argument `diff_ref` of `workspace.apply_patch`.

### 1.2 The design as built

The design keeps the engine's model: one record per run, one compare-and-swap commit per step, durable intent
before effects, recovery from the record alone. It adds no store operation, and no write spans two records.

* **Negotiation.** The engine offers `children` unless `children.enabled` is `false`; the script controllers of
  the four languages declare it.
* **`spawn` is an effect** (`<run>/<revision>`) in three writes on the parent and one `create` per child: the
  parent commits a *plan* (each child's configuration, budget share, grants, controller and the parent's
  revision R, with the children's budgets reserved), then each child is created under a deterministic run ID,
  `<effect>/<key>` (above 179 characters: the first 100 characters of the effect, `/~` and 16 hex digits of the
  SHA-256 of the plain form), then the parent commits the *outcome* (`child.started` for each child and the
  `spawn` event). A crash anywhere repeats only idempotent work: a run found under a derived ID with the same
  parent link counts as created, and any other run there is left untouched and refuses the `spawn` with
  `run_exists`. The checks run
  before anything is written, in a fixed order: `fan_out`, `duplicate_key`, `grant_not_held`,
  `unknown_controller`, `budget`, `run_exists` (section 10.11).
* **Bounded fan-out.** Settings of the engine and the runtime (`children.*`), each with a default and bounds:
  `per_spawn` 8, `per_run` 32, `depth` 2, `concurrency` 4 (when the parent has no `max_concurrency`),
  `engine_active` 64, `output_bytes` 1 MiB and `join_bytes` 8 MiB. A `spawn` beyond a limit is refused with
  `validation_failed`, `data.reason` `fan_out`, `data.bound`, `data.limit` and `data.size`.
* **Smaller budgets, by reservation.** Each child's limits are reserved out of the parent's until the child ends,
  when its actual usage replaces the reservation. Steps can never be overspent; tokens and cost can exceed a
  limit by at most the last model call of each run, because those limits are checked after each call, as for any
  run. The parent's `usage` includes its ended children's.
* **Admission.** All children are created at once, but only `max_concurrency` of them (or
  `children.concurrency`) are *admitted* and driven; the others are `running` with only `run.started` in their
  log until a slot frees. The parent's record says which are admitted, and it is the only authority, so no other
  engine drives a waiting child. Each engine drives at most `children.engine_active` admitted children.
* **A supervisor** in the parent's timer watches the store heads of the admitted children every `watch_ms`. When
  a child ends, it commits `child.finished` on the parent, replaces the child's reservation with its usage and
  admits the next waiting child, in one commit.
* **Explicit joins.** `join` puts the parent in a durable phase, `Phase::Join`, which the supervisor completes
  with one commit built entirely from the children's final records once every child it names has ended: the
  `join` event with one `ChildResult` per child (output, diffs, evidence, error) and the joined evidence in the
  ledger with its original binding, within `children.join_bytes` and the evidence bounds of the parent's revision.
* **Cancellation** cascades three ways: the engine that ends a parent cancels its children (with the reason "the
  parent run <id> ended"), every active child watches its parent's head, and every recovery of a child checks its
  parent first. A failed or cancelled child does not fail its parent: it is a result of the join.
* **Conflicts.** Children start from the parent's revision R and work in separate workspaces. The parent combines
  them through `workspace.apply_patch` with `diff_ref: {run, ref}` (a diff of a joined child); the engine
  resolves the reference before the policy is asked, so the policy and an approval see its paths, `base_hashes`
  and a `patch_ref`, and a diff that overlaps what the parent changed since R is refused with `stale_revision`
  and `data.paths` without an approval being asked. The controller decides what follows.
* **Runtime and bindings.** The runtime resolves a child's extensions like any run's, with inherited marks
  (`x-origin`, `x-owner`, `x-remote-worker/<w>`, never `x-lease/*`), and starts process workers per child. The
  script controllers get `spawn` and `join` as journal entries (section 6.8.9).

**Deviations from the sketch of revision 1.3, and why.**

* *The plan commit.* The sketch created the children straight after the intent; the plan is committed first, so
  that recovery recreates exactly the same children with the same shares, even if the parent's remainder changed.
* *`child.finished` at observation.* The sketch recorded `child.finished` in the join commit; it is recorded when
  the supervisor sees the child end, so the host sees each child end when it happens and the reservation is
  replaced at once.
* *Admission records.* The sketch did not say which engine drives a child; the parent's record names the admitted
  children, so a waiting child is never driven by another engine.
* *No recording while the parent decides.* A child's end and an admission are not committed while the parent
  waits for a decision; the supervisor records them once the decision is accepted, so a decide request sent again
  after a recovery has the same content (section 10.3).
* *`diff_ref` before the policy.* The sketch left the conflict check to the tool; the engine resolves the
  reference and checks the overlap before the policy, so no approval is asked for a patch that cannot apply.

**What proves it**: the crash matrix extended to every write of a `spawn`, an admission, a child's end and a
`join`, in memory and on SQLite files (`core/tests/crash_matrix.rs::the_trees_survive_a_fault_at_every_write`,
`::the_trees_survive_an_interrupted_recovery`, and their SQLite twins in `adapters/sqlite/tests/crash_matrix.rs`);
two engines sharing a parent and its children (`core/tests/races.rs`); a process killed during a join
(`adapters/sqlite/tests/multiprocess.rs`); `core/tests/children.rs` and `core/tests/spawn.rs`; the nine
conformance scenarios of the category `children`, in every binding and over both transports; and the exit test
above.

### 1.3 The open questions, answered

The eight questions of revision 1.3, as revision 1.4 answers them:

1. **Fan-out limits** are settings of the engine and the runtime only (`children.*`), not `budget` members:
   `Budget` is closed, and nothing needs them per run. Defaults: 8 children per `spawn`, 32 per run, depth 2,
   4 at once without `max_concurrency`, 64 admitted children per engine.
2. **Budgets without a child spec are split.** For each limit the parent has, a child that names no value gets an
   equal share of what the parent has left after its own use, its ended children and the reserves of the others:
   `floor(rest / (unnamed + 1))`, the parent keeping one share; for `max_steps` the rest leaves the parent the two
   steps it needs to join and act on the result. Named values are capped in order by what is left. A share that
   falls below what the schema allows refuses the `spawn` with `validation_failed`, reason `budget` (a cost share
   of 0 refuses it; a named cost of 0 does not). Elapsed time is capped, not divided, and `max_concurrency` is
   capped by the parent's.
3. **A child may name any controller of the parent's source**: the same `config.controller` (built-in factory,
   host or worker) with `task.controller` set to the name, as a host's `start` may; everything else in the
   configuration is inherited. A name the source does not provide refuses the `spawn` with `unknown_controller`.
4. **Join errors are `validation_failed` in the `join` event**, with `data.stage` `input`, `data.path`
   `/runs/<i>` (or `/runs`) and `data.reason` `not_a_child`, `already_joined` or `too_large`; nothing is joined
   then. There is **no join deadline**: waiting is bounded by the parent's `max_elapsed_ms` and by each child's
   own limits.
5. **Revisions across runs:** section 10.10's promise extends to a run and its descendants. A child's default
   workspace is opened from the parent's revision R (recorded in the plan, opened through `RevisionSource`), with
   base revision R under the same identifier, so a child's evidence counts at the parent's gate when the
   candidate is byte-identical. No wire member is needed: the engine names the source.
6. **Workers of children: a process per child.** Each child opens its own `config.workers`, bounded by the
   concurrency limits (a pipe's call IDs are unique only within a run, and children should not share process
   state). Remote workers are shared through announcements and leases, as for any run.
7. **The host's view: no change to `result`.** The log suffices: `child.started` and `child.finished` in the
   parent's log, `run.started.parent` in the child's, and `result(child)`; the parent's `usage` includes its
   ended children's consumption. `RunInfo.parent` gives the same to a Rust host.
8. **Reclaiming children:** like any final run, with two constraints. A child is never reclaimed while its parent
   exists (its joined diffs are applied from it); the runtime's sweeper reclaims a tree together once the root and
   every descendant are final and old enough, children first, and finishes an interrupted sweep at the next. A
   `join` discards nothing.

### 1.4 What is left

Nothing of child runs is planned. What phase 3 left open was settled in phase 4 or recorded as by design
([missing-primitives.md, "Left open by phase 3, settled in phase 4"](missing-primitives.md#left-open-by-phase-3-settled-in-phase-4));
the tests run on Windows and macOS in CI ([`docs/releasing.md`](releasing.md), section 3).

## 2. The rest of the "Later" row

* **Remote execution.** Step 7 added remote workers that lease decides, tool calls and model calls over HTTP
  (protocol section 11.6; [`CHANGELOG.md`](../CHANGELOG.md), "Unreleased"), and step 8 made the lease of a call that
  is not idempotent survive a restart of the runtime for workers that list `durable_leases` (H2); since phase 4
  they also serve context builders and observers, read and create artifacts during a call and change what they
  serve by announcing again (P8, P1, G2 in
  [missing-primitives.md](missing-primitives.md#step-8-phase-4-what-peers-see-and-serve)). Workspaces are `local` and `disposable` directories on the
  runtime's machine; container or remote-sandbox workspaces (the plan's "container or remote sandbox") would be
  further workspace kinds (`x_…` today, section 10.10) behind the same `WorkspaceProvider` trait, and are not
  started. Isolation levels are `none`, `process` and an optional Linux `sandbox` (`unshare`); since step 8,
  phase 3, the runtime contains the processes it starts at the level their tools declare (P2).
* **Richer retrieval.** Context today is the repository map and rules files of `RepoContext`
  ([`docs/reference/coding.md`](reference/coding.md)), a context builder linked into the runtime, or, since phase 4, a
  context builder that a host or a worker serves in any language (protocol section 7.9,
  [P8](missing-primitives.md#p8-context-builders-verifiers-observers-and-stores-cannot-be-served-by-a-host-or-a-worker-resolved-in-step-8)).
  Retrieval itself (embeddings, search indexes) is not started.
* **Language-specific tooling.** Check profiles are detected per directory
  ([`docs/reference/tools.md`](reference/tools.md#checks)). Language servers answer where a name is declared and used,
  which symbols there are, and what is wrong in a file ([`docs/reference/lsp.md`](reference/lsp.md)), with presets for
  Rust, Go, Python and TypeScript. The tools only read: renames, code actions and formatting by a language server are
  not started. The servers run on the machine of the runtime, and Reins does not install them.
* **Optional learning.** Observers receive redacted events and remote export is opt-in (protocol sections 10.13
  and 12); since phase 4 a host or a worker can serve an observer (section 7.9, P8). There is no learning
  component in the packages; [`examples/learner`](../examples/learner/README.md) shows one that is built on them.

## 3. Before a release: steps only the owner can take

No item of step 8 is open. What remains are release steps that cannot be taken from here; each is described in
full, with its commands, in [`docs/releasing.md`](releasing.md), section 2.

| Item | Why only the owner | Where |
|---|---|---|
| Package names and publishing: `reins` is taken on crates.io and PyPI; accounts and credentials. | Registry accounts and a choice of names. Nothing in this repository publishes anything. | [releasing.md, section 2](releasing.md#2-prerequisites-only-the-owner-can-meet), items 1 and 2 |
| Live wire recordings of the Anthropic and OpenAI APIs, replacing or confirming the synthetic ones (`REINS_LIVE_RECORD_DIR`). | Needs the owner's keys; no test or tool here calls a model provider. | [releasing.md](releasing.md), section 2, item 4, and section 3, item 8 |
| The sign-off of `reins-sys` (Windows job objects over `win32job`). | The plan leaves the approval to the owner (its section 8, decision 1). | [releasing.md](releasing.md), section 2, item 5 |

Settled since step 8:

* **Windows and macOS.** The tests of every crate and binding run there in CI (`.github/workflows/ci.yml`), together
  with the Linux sandbox tests, the Go race detector, the oldest supported Python and the minimum Rust versions.
  [`CHANGELOG.md`](../CHANGELOG.md) lists what the first runs found.
* **Resource limits on Windows.** A release ships without them: `workers.limits` and `tools.limits` are refused on
  Windows. `win32job` offers no limit on committed memory or CPU time, foreign calls and `unsafe` code are excluded
  here, and the other safe wrappers on crates.io (looked up on 2026-12-21) are too young to depend on. They can be
  added when a wrapper offers them.
* **The foreign call of the Go worker SDK on Windows.** `SetStdHandle` is gone. `os.Stdout` and `syscall.Stdout`
  still go to standard error, so Go code and child processes cannot write into the protocol; C code linked into a
  worker can.

## 4. Closed in step 8

### Phase 1: contracts, deadlines and the lease plane

Protocol revision 1.4 (unreleased) gained its first phase; [`protocol/VERSIONING.md`](../protocol/VERSIONING.md)
says why it is not breaking and flags its two borderline readings. Every item has tests that fail without it, and
all four conformance runners pass every scenario over pipes and over HTTP where it applies
([`conformance/MATRIX.md`](../conformance/MATRIX.md)).

| Item | What was closed | Where |
|---|---|---|
| G8 | The script journal is in the protocol (section 6.8), with fixtures that the script controllers of Rust, Go, Python and TypeScript all replay. | [G8](missing-primitives.md#g8-the-script-journal-is-a-cross-language-contract-that-only-coresrcscriptrs-specifies-resolved-in-step-8) |
| H7 | Free-form values have a floor of 100 levels of nesting (`state` 112), and a deeper value is refused where it enters. Borderline reading, shipped as written. | [H7](missing-primitives.md#h7-a-value-near-the-nesting-limit-can-make-a-derived-message-too-deep-resolved-in-step-8) |
| R3 | An in-call `unknown_outcome` of a tool that is not idempotent is reconciled at once. | [R3](missing-primitives.md#r3-a-tool-cannot-report-unknown_outcome-from-invoke-partly-resolved-in-step-5-resolved-in-step-8) |
| P5 | By design: exactly-once execution is audited from the event log alone (section 10.3), in the engine's crash matrix and in the port's exit tests. | [P5](missing-primitives.md#p5-effect-records-are-visible-only-in-the-store-by-design-documented-in-step-8) |
| S2 | By design: a host applies `diffs`, never a diff in `output` (section 8.10). | [S2](missing-primitives.md#s2-a-controller-cannot-put-a-diff-into-its-output-by-design-documented-in-step-8) |
| S3 | By design (R5): a worker's environment is the baseline plus its configured `env`. | [S3](missing-primitives.md#s3-a-workers-environment-is-cleared-by-design) |
| H4 | Every stop has a reason (`StopReason`); a closed lease answers from it. | [H4](missing-primitives.md#h4-a-closed-lease-tells-cancelled-from-deadline_exceeded-by-timing-resolved-in-step-8) |
| R4 | A policy query carries the time the engine waits and is cancelled when it stops waiting. | [R4](missing-primitives.md#r4-policydecide-has-no-deadline-and-no-cancellation-resolved-in-step-8) |
| G4 | A decide request carries `deadline_ms` when the capability `deadline` is negotiated; the bindings end a served `decide` at it. | [G4](missing-primitives.md#g4-a-decide-request-does-not-carry-its-deadline-resolved-in-step-8) |
| R1 | `denied` at `start` names the settings as its source, with a reason and a path. | [R1](missing-primitives.md#r1-no-error-for-the-runtimes-settings-forbid-this-configuration-at-start-resolved-in-step-8) |
| H2 | Leases of calls that are not idempotent survive a restart of the runtime for workers that list `durable_leases`. | [H2](missing-primitives.md#h2-remote-workers-are-not-durable-across-a-runtime-restart-resolved-in-step-8) |
| H6 | Results are bounded where their parts enter (evidence, `DiffRef.files`, the whole result), with `results.*` settings. | [H6](missing-primitives.md#h6-a-result-whose-diffs-and-evidence-fill-a-message-cannot-be-returned-resolved-in-step-8) |
| H5 | The Go binding has a worker SDK (`worker.Serve`, `worker.ServeHTTP`). | [H5](missing-primitives.md#h5-go-has-no-worker-sdk-resolved-in-step-8) |
| WIN-BUILD | Every crate and test target cross-compiles, links and passes clippy for Windows; POSIX-only tests are marked and checked by `tests/platform_gates.rs`; `ci/cross-check.sh`. The tests run on Windows in CI since the end of step 8. | [missing-primitives.md, step 8](missing-primitives.md#platforms-and-adapters-in-phase-1-not-entries-of-this-file) |
| MACOS (recipe and `fullfsync`) | `cargo check` and clippy for macOS with header shims; the tests run on a Mac in CI since the end of step 8; `Durability::Full` sets `fullfsync`. | [`docs/reference/sqlite.md`](reference/sqlite.md#durability) |
| WIN-TOOLS (portable part) | `reins-tools` applies the Windows path, program and file-system rules, tested on Linux through a test seam. | [`docs/reference/tools.md`](reference/tools.md#platforms) |
| MCP-REV | The targeted MCP revision was re-checked on 2026-12-16. | [`docs/reference/mcp.md`](reference/mcp.md#protocol-versions) |

### Phase 2: workspaces across runs, verified diffs, retention and ownership

Phase 2 added to protocol revision 1.4 (unreleased); [`protocol/VERSIONING.md`](../protocol/VERSIONING.md) says
why it is not breaking. Every item has tests that fail without it, and all four conformance runners pass every
scenario over pipes and over HTTP where it applies (98 passed and 28 not applicable each,
[`conformance/MATRIX.md`](../conformance/MATRIX.md)). What phase 2 left open is listed in
[missing-primitives.md, "Left open by phase 2, settled in phase 4"](missing-primitives.md#left-open-by-phase-2-settled-in-phase-4).

| Item | What was closed | Where |
|---|---|---|
| 8 | A revision names content in every run; `reins-tools` keeps one object store per root, so a run can diff, read and list a revision of another run of that root, and a review can start from another run's base. A provider opens a workspace from a revision of another run (`OpenWorkspace.source`, `RevisionSource`), a Rust API with no member of `start` yet. | [8](missing-primitives.md#8-revisions-belong-to-one-run-resolved-in-step-8) |
| 5, 9 | `Workspace::read_at` and `Workspace::list_entries` (bounded, with kind and size, without opening a file); the tools `workspace.read` and `workspace.list` take `revision` (and `details`); `RepoContext` reads at the run's base revision. | [5](missing-primitives.md#5-no-listing-or-read-of-a-workspace-at-a-revision-resolved-in-step-8), [9](missing-primitives.md#9-no-listing-with-metadata-and-no-bounded-listing-resolved-in-step-8) |
| 7 | `Toolbox::fs_read_tools()` and `Toolbox::tools_declaring_only`; the reviewer uses the first. | [7](missing-primitives.md#7-no-read-only-tool-set-in-reins-tools-resolved-in-step-8) |
| P7 | The tool `workspace.discard`, with tombstones that recovery honours; the runtime's `retention.*` settings release the workspaces of final runs, delete the runs, collect the object store's garbage and give SQLite pages back. The bindings' trial helpers discard their forks since phase 4. | [P7](missing-primitives.md#p7-a-trial-workspace-cannot-be-discarded-and-a-finished-runs-workspaces-are-never-reclaimed-resolved-in-step-8) |
| P3 | The verified-diff format and its apply algorithm are in the protocol (section 5.6), with 69 fixtures that `tools/validate.py`, `reins-tools` and the Go, Python and TypeScript appliers all play with the same outcome, each refusal at the step the section names; the port uses the Go applier. | [P3](missing-primitives.md#p3-only-rust-can-apply-a-verified-diff-resolved-in-step-8) |
| P6 | On SQLite, a process takes over at once a run whose owner the operating system has ended (owner locks next to the store); `run_owned` carries `retry_after_ms` from the runtime. One machine only. | [P6](missing-primitives.md#p6-a-process-cannot-take-over-a-run-whose-owner-is-known-to-be-dead-resolved-in-step-8) |
| H3, M1 | A run started over HTTP records its principal (`x-owner`, created with the run by `Engine::start_marked`); `http.principals.<p>.runs` `"own"` hides every other run, and `remote_workers` limits the remote workers its runs may name. Worker principals are not scoped. | [H3](missing-primitives.md#h3-principals-are-not-scoped-to-runs-resolved-in-step-8) |
| G1 | By specification: where runs are kept is a setting of the runtime process (sections 8.3 and 9). | [G1](missing-primitives.md#g1-the-store-is-a-setting-of-the-runtime-process-not-of-a-run-resolved-in-step-8) |
| H1 | Workers serve policies (worker capability `policies`, policies of kind `worker`), over pipes and, leased, over HTTP; the three bindings' workers serve them, with end-to-end tests against the runtime. An announcement that negotiates `policies` but leaves out `provides.policies` keeps the policies of the announcement it replaces, when that one negotiated `policies` too (rule K of section 11.6), so a restarting instance does not withdraw them from the others. An announcement without the capability withdraws them. | [H1](missing-primitives.md#h1-host-served-policies-are-not-available-over-http-resolved-in-step-8) |
| SQLITE-RETENTION | `delete_run`, `final_runs`, incremental auto-vacuum, `reclaim`, `journal_size_limit` and the offline `compact` (`reins-runtime --compact`). | [`docs/reference/sqlite.md`](reference/sqlite.md#retention-and-space) |
| SQLITE-MULTIHOST | A store on a network or FUSE file system is refused unless `allow_network_filesystem` is set; several machines use one store through one runtime's HTTP transport. The rules of every platform are tested on each, and that a local disk is not refused is tested in CI on Linux, macOS and Windows; no real network mount is part of the tests. | [`docs/reference/sqlite.md`](reference/sqlite.md#limits), [`docs/release-tests.md`](release-tests.md) |
| C21 | Long names in the state directory of `reins-tools` are hashed (`%%` and a SHA-256), so they never collide with short ones. | [`docs/reference/tools.md`](reference/tools.md#the-state-directory) |
| WIN-TOOLS (garbage-collection lock) | The object store's partition lock, from the standard library on Unix and Windows (Rust 1.89), without unsafe code. | [`docs/reference/tools.md`](reference/tools.md#deleting-what-is-no-longer-needed) |

### Phase 3: child runs and contained processes

Phase 3 added to protocol revision 1.4 (unreleased); [`protocol/VERSIONING.md`](../protocol/VERSIONING.md) says
why it is not breaking and flags the containment of sandboxed process workers as a borderline reading, shipped as
written. Every item has tests that fail without it, and all four conformance runners pass every scenario over pipes
and over HTTP where it applies (115 passed and 25 not applicable each, plus the 3 `raw` scenarios;
[`conformance/MATRIX.md`](../conformance/MATRIX.md)). What phase 3 left open is listed in
[missing-primitives.md, "Left open by phase 3, settled in phase 4"](missing-primitives.md#left-open-by-phase-3-settled-in-phase-4).

| Item | What was closed | Where |
|---|---|---|
| C1-C21 | Child runs: `spawn` and `join` in the engine, on memory and SQLite stores, in the runtime over pipes and HTTP, and in the script controllers of Rust, Go, Python and TypeScript; budget shares and reservations, admission under `max_concurrency`, a supervisor, `Phase::Join`, the cancellation cascade, recovery of every phase with crash coverage of every write, children's workspaces at the parent's revision, `workspace.apply_patch` with `diff_ref` resolved before the policy, joined evidence at the parent's gate, tree retention, the category `children` (nine scenarios), and the plan's exit test. | Section 1; [missing-primitives.md, phase 3](missing-primitives.md#step-8-phase-3-child-runs-and-contained-processes) |
| P2 | The runtime contains the processes it starts: a resident launcher (process group, parent watch, `workers.limits` and `tools.limits`), and on Linux the sandbox, into which a worker whose tools declare `sandbox` is restarted after `hello`. | [P2](missing-primitives.md#p2-a-worker-tools-isolation-is-the-workers-own-claim-resolved-in-step-8) |
| S7 | `isolation.peer_claims` `refuse` disables the isolation claims of host and remote tools (`isolation_unavailable`, `not_contained`). | [S7](missing-primitives.md#s7-host--and-worker-served-tools-declare-an-isolation-level-the-runtime-does-not-provide-clarified-in-step-6-resolved-in-step-8) |
| WIN-SUPERVISION | `reins-sys` (`sys/`): kill-on-close job objects in safe code over `win32job`; the runtime puts itself in one at start, and the launcher nests one for the tree it starts. As the owner decided (option (b)), **no resource limits on Windows**: `win32job` has none for memory or CPU time, so `workers.limits` and `tools.limits` are refused at load there, naming the member, and point 5 of section 10.2 of the build plan is not done. Tested on Windows in CI (`sys/tests/job.rs`, `runtime/tests/lifecycle.rs::workers_die_when_the_runtime_is_killed`). | [`sys/README.md`](../sys/README.md), [`docs/reference/runtime.md`](reference/runtime.md#platforms) |
| WIN-TOOLS (`kill_group`) | On Windows a command's tree is ended through the launcher's job, or without a launcher through a job of its own per command; MCP servers likewise. Tested on Windows in CI (`adapters/tools/tests/commands.rs`, `adapters/mcp/tests/adversarial.rs`). | [`docs/reference/tools.md`](reference/tools.md#windows) |
| MACOS (parent death) | The launcher polls `getppid` every 100 ms and ends its group when the runtime is gone; `memory_mb` is refused on macOS. Tested on macOS in CI (`runtime/tests/adversarial_process.rs`, `runtime/tests/binary.rs`, `adapters/tools/tests/launch.rs`). | [`docs/reference/tools.md`](reference/tools.md#the-launcher) |
| MCP-HTTP | `reins-mcp` reaches servers over Streamable HTTP (`url`, a bearer token from a file or a variable, the legacy fallback), with bounds on every answer; Rust 1.88. | [`docs/reference/mcp.md`](reference/mcp.md#servers-over-http) |
| MCP-INPUT | Elicitation, sampling and roots: input requests reach the run as `input_required` (section 6.8.8) and are answered through the companion tool `mcp.<server>`; `mcp_call`, `MCPCall` and `mcpCall` run the loop in the scripts. | [`docs/reference/mcp.md`](reference/mcp.md#input-requests), [`docs/reference/runtime.md`](reference/runtime.md#mcp-servers) |
| G7 | The Go script controller fails a script that stays blocked on something other than its context (`WithBlockedLimit`, a heuristic over goroutine dumps). | [G7](missing-primitives.md#g7-go-cannot-tell-that-a-script-waits-on-something-other-than-its-context-resolved-in-step-8) |

### Phase 4: what peers see and serve

Phase 4 completed protocol revision 1.4, which stays unreleased until a release ships it;
[`protocol/VERSIONING.md`](../protocol/VERSIONING.md) says why each change is not breaking (rows E1 to E12 of the
design). It was built by the specification package (4A), the engine, coding loop and SQLite store (4B), the
runtime (4C), the model, MCP and tools adapters (4D), the Go binding and the port example (4E) and the Python and
TypeScript bindings (4F), followed by a round of review fixes. Every item has tests that fail without it, and all
four conformance runners pass every scenario over pipes and over HTTP where it applies (136 passed and 38 not
applicable each, plus the 3 `raw` scenarios;
[`conformance/MATRIX.md`](../conformance/MATRIX.md)). After it no entry of
[`missing-primitives.md`](missing-primitives.md) is open; what is left is in section 3.

| Item | What was closed | Where |
|---|---|---|
| 1 | A controller that negotiates `run_info` receives the run's tools in configuration order, the chat features of each model role, the verification requirement, the grants and its options in every decide request, bounded by `controllers.run_info_bytes` and never stored or journaled; in Rust a `RunControllerFactory` builds a controller from them, and `reins_coding::register_run_aware` registers the coding controllers that way. | [1](missing-primitives.md#1-controllers-cannot-learn-the-runs-tool-specifications-resolved-in-step-8) |
| 2 | `run_info.verify`, read through `ControllerSetup::verify_require` and the bindings' helpers. | [2](missing-primitives.md#2-controllers-cannot-see-the-runs-verification-requirement-resolved-in-step-8) |
| 3 | `AgentConfig::controller_factory` and `controller_options`, `Agent::start_with` with `StartOptions` and `Agent::start_config`. | [3](missing-primitives.md#3-the-agent-layer-has-no-per-run-controller-options-resolved-in-step-8) |
| G2 | The host operation `provide` adds, replaces and withdraws served items on a live pipe connection, all or nothing, within `host.max_*`; over HTTP a remote worker announces again. | [G2](missing-primitives.md#g2-what-a-host-serves-is-fixed-by-its-hello-resolved-in-step-8) |
| G3 | A served controller declares the capabilities it handles; its runs are governed by the base set plus that declaration within the runtime's list (section 3.2). | [G3](missing-primitives.md#g3-capabilities-are-negotiated-per-connection-not-per-served-controller-resolved-in-step-8) |
| P1 | Workers and hosts read artifacts by reference and create them during a call (`artifact`, `put_artifact`, the lease steps `artifact_read` and `artifact_put`), bounded by `artifacts.*`; the port's parity worker reads its baseline by reference. | [P1](missing-primitives.md#p1-workers-cannot-read-or-create-artifacts-resolved-in-step-8) |
| P8 | Hosts and workers serve context builders (`context:<name>`, items bounded by `context.items`) and observers (`observer:<name>`, batched and bounded by `observers.*`). By design, verifiers stay reserved (section 15) and the store stays a setting of the runtime process. | [P8](missing-primitives.md#p8-context-builders-verifiers-observers-and-stores-cannot-be-served-by-a-host-or-a-worker-resolved-in-step-8) |
| S1 | Structured model calls (`ChatRequest.structured`, `ChatOutput.structured`), image and document blocks bounded by `media.*`, chat features declared by providers and checked before the call, `ctx.structured` in the four script controllers, and the tool convention of the ask helpers specified (section 7.7). | [S1](missing-primitives.md#s1-no-structured-model-call-resolved-in-step-8) |
| S4 | `ToolCall::artifacts` for in-process tools, with crash coverage of every new write; `reins-mcp` passes large results through the call's handle. | [S4](missing-primitives.md#s4-in-process-tools-have-no-artifact-api-in-reins-core-resolved-in-step-8) |
| S5 | `reins-mcp` wraps an MCP tool's output schema (`$defs.mcp_output`) so that `ToolSpec.output_schema` describes it. | [S5](missing-primitives.md#s5-toolspecoutput_schema-cannot-describe-an-mcp-tools-structured-output-resolved-in-step-8) |
| P7 (trial helpers) | The trial helpers of Go (`Trial.Close`), Python and TypeScript discard their forks when `run_info` lists `workspace.discard`. | [P7](missing-primitives.md#p7-a-trial-workspace-cannot-be-discarded-and-a-finished-runs-workspaces-are-never-reclaimed-resolved-in-step-8) |
| GO-HELPERS | The Go script controller gained `ScriptContext.Structured`, `Ask` and `Trial`, writing the same requests as Python and TypeScript; the journal fixtures `echo-structured` and `echo-trial-ask` pin them. | [`docs/reference/go.md`](reference/go.md#script-loops) |
| Phase 2 leftovers | `retry_after_ms` helpers in the bindings (`reins.RetryAfter`, `retry_after`, `retryAfterMs`); `RevisionSource` stays a Rust API, by design. | [missing-primitives.md, "Left open by phase 2"](missing-primitives.md#left-open-by-phase-2-settled-in-phase-4) |
| Phase 3 leftovers | On Linux the resident launcher is a child subreaper and ends every descendant of a command, also one that called `setsid`; the empty run directory of a sandboxed worker is removed; Windows limits and the Windows and macOS test runs are settled in section 3. | [missing-primitives.md, "Left open by phase 3"](missing-primitives.md#left-open-by-phase-3-settled-in-phase-4) |
| WIN-BINDINGS | The bindings stop runtimes and workers in ways that work on Windows without a foreign call (Go: `--stdio` and closing its input; Python and TypeScript: SIGBREAK). Every branch runs on Linux with the platform injected; the real ones run on Windows in CI. | [missing-primitives.md, phase 4](missing-primitives.md#platforms-and-adapters-in-phase-4-not-entries-of-this-file) |
| LIVE-TESTS | Synthetic wire recordings of the Anthropic and OpenAI APIs (eight cases each, model name `recorded-model`) replayed offline, a recorded repair of `reins-coding`, and a recorder mode for the owner (`REINS_LIVE_RECORD_DIR`). No test calls a model provider. | [`docs/release-tests.md`](release-tests.md), [`docs/releasing.md`](releasing.md) |
