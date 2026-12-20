# Roadmap

What Reins does not do yet, and in what order the known gaps should close. Section 1 is the design of the
first item of the plan's "Later" row, parallel workers, which is specified but not implemented. Section 2 covers
the rest of that row. Section 3 is a prioritized list of the other open items, each with a link to where it is
described in full, and section 4 lists what step 8 has closed so far. Nothing here is a commitment to a date.

Step 8 closes this roadmap in four phases, which together make protocol revision 1.4 (unreleased): phase 1,
contracts, deadlines and the lease plane (done, section 4); phase 2, workspaces across runs, verified diffs,
retention and ownership (done, section 4); phase 3, child runs (section 1) and contained processes; phase 4, what peers see and
serve. The "Planned in" column of section 3 names the phase of each open item. Package names and publishing stay
with the owner, and container or remote-sandbox workspaces, language servers and learning stay in section 2.

The plan's row:

> Later: Parallel workers, remote execution, richer retrieval, language-specific tooling and optional learning.
> Exit test: Independent workers produce checked patches. Overlapping edits trigger explicit conflict handling.

and its section 5: "Add child tasks with inherited restrictions, smaller budgets, bounded fan-out and explicit
joins after single-run recovery works. Return child evidence to the parent for conflict resolution and
verification."

## 1. Parallel workers: child runs

### 1.1 Where it stands

**The specification reserves child runs completely; the engine implements none of it.**

What the protocol already defines (version 1, unchanged since revision 1.0):

* the optional capability `children` ([section 3.3](../protocol/README.md#33-protocol-capabilities-of-version-1));
* the actions `spawn` (`children: [ChildSpec]`, each `{key, controller?, input, budget?, grants?}`) and `join`
  (`runs?`), and the controller events `spawn` (`{children: [{key, run}]}`) and `join`
  (`{children: [ChildResult]}`, each `{key, run, status, output?, diffs, evidence, error?}`)
  ([sections 6.2 and 6.4](../protocol/README.md#64-actions)), with schemas and fixtures;
* the host events `child.started` (`child`, `key`, `effect`) and `child.finished` (`child`, `key`, `status`), and
  the member `parent` of `run.started` ([section 8.14](../protocol/README.md#814-event-catalogue));
* `budget.max_concurrency`, the number of children executing at once, beyond which children wait, and the rule
  that a child's consumption counts against its parent too
  ([section 10.8](../protocol/README.md#108-budgets-and-deadlines));
* the semantics ([section 10.11](../protocol/README.md#1011-child-runs)): a child is a run of its own with its own
  ID, log and result; its grants are the parent's or a subset (a grant the parent lacks fails the `spawn` with
  `validation_failed` and creates no child); its limits are capped by what the parent has left; it works on a
  workspace forked from the current revision of the parent's default workspace; it cannot use a tool, model
  role or policy the parent does not have; the host resolves a child's requests under the child's run ID while
  the parent stays `running`; cancelling a parent cancels its children;
* the gate rule for child evidence ([section 10.9](../protocol/README.md#109-evidence-and-the-verification-gate)):
  joined evidence enters the parent's ledger with its original binding and counts only for the identical
  revision.

What `reins-core` has ([`core/README.md`](../core/README.md#what-is-not-implemented)): the engine removes
`children` from what it offers (`core/src/engine/mod.rs`), so `spawn` and `join` fail with
`unsupported_action`, and the reducer refuses them should one get through (`core/src/reducer.rs`). The run
record is laid out so that child runs can be added without changing it, but the hooks themselves are missing:

* the run phases are `Decide`, `Act` and `Ended` (`core/src/record.rs`); there is no phase that waits for other
  runs;
* the `Store` commits one run record at a time under a compare-and-swap of its version; it has no operation
  that spans two runs;
* budgets and usage belong to one record; nothing schedules runs under `max_concurrency`;
* workspace forks (`WorkspaceRecord.parent`) exist within one run only. Since step 8 (phase 2) a revision names
  content in every run, `reins-tools` keeps one object store per root shared by its runs, and a workspace provider
  can open a workspace from a revision of another run (`OpenWorkspace.source`), but no member of `start` names
  such a source yet ([missing primitive 8](missing-primitives.md#8-revisions-belong-to-one-run-resolved-in-step-8));
* cancellation tokens nest from a run to its calls (`CancelToken::child`), not from a run to other runs;
* the runtime, the bindings' script controllers and the conformance suite have no notion of a child.

**Decision for step 7 (Part G).** Implementing child runs means a new phase with its recovery, cross-run
budget accounting, a scheduler, cancellation across runs, cross-run workspace forks, a conflict-aware apply,
runtime and binding support, and conformance scenarios. Any subset would contradict a rule of section 10.11 or
the durability rules of section 10.3 (for example a `spawn` that a crash can duplicate, or children whose
consumption the parent never sees). The brief forbids half-implementing it, so it stays specified and
unimplemented in 0.1.0, and this section is its design.

### 1.2 Design sketch

The sketch keeps the engine's existing model: one record per run, one compare-and-swap commit per step,
durable intent before effects, recovery from the record alone.

**Negotiation.** The engine offers `children` once all of the following exists. The built-in controllers and
the script controllers of every binding opt in explicitly; host and worker controllers negotiate it per
connection as today (with the caveat of [G3](missing-primitives.md#g3-capabilities-are-negotiated-per-connection-not-per-served-controller)).

**`spawn` is an effect with a stable effect ID** (`<run>/<revision>`, section 10.2). Its decision and intent are
committed first, like every action. Executing it:

1. Validate every `ChildSpec` before creating anything: unique keys; `grants` a subset of the parent's
   effective grants; a `controller` the parent may use (see the open questions); the fan-out limits below. Any
   failure is the `spawn` event's `validation_failed`, with no child created.
2. Derive each child's run ID deterministically from the effect ID and the key, so that executing the `spawn`
   again after a crash finds the children it already created (`create` reports that the run exists; the
   engine checks that the stored child names this parent and key) instead of creating new ones.
3. Create each child as a run of its own: configuration inherited from the parent and restricted (grants,
   limits), `task.input` from the spec, `run.started` with `parent`, and a default workspace forked from the
   parent's default workspace at its current revision.
4. Commit the parent last: one `child.started` per child and the controller event `spawn` with the run IDs.

Because the intent is durable before any child exists, a crash between steps 3 and 4 is completed by recovery
(intent without result: execute again, which step 2 makes idempotent). No child can exist that its parent
will not learn about.

**Bounded fan-out.** `max_concurrency` limits how many children execute at once; the others are created, so
that the `spawn` event can name them, but are not driven until a slot frees. The protocol bounds neither the
number of children of one `spawn`, nor the total per run, nor the depth (a child can negotiate `children`
itself). The design adds limits in the runtime's settings (children per `spawn`, per run, and depth), refused
with `validation_failed` and `data.limit`; whether they also become additive members of `budget` is an open
question.

**Smaller budgets, by reservation.** At `spawn`, each child's limit is the smaller of its spec and what the
parent has left, and the parent **reserves** it: the reserved amount is subtracted from what the parent has
left until the child is joined, when the child's actual usage replaces the reservation. The parent therefore
can never be overspent by children running in parallel, and no step of a child has to write the parent's
record, which keeps commits to one record. Usage still adds up as section 10.8 requires: the parent's usage
includes each joined child's usage. A spec without a `budget` for a limit the parent has set needs a rule
(split the rest evenly among the children of the `spawn`, or refuse); see the open questions.

**Explicit joins.** `join` puts the parent into a new durable phase, *join*, that names the children it waits
for (`runs`, or every child not yet joined). The engine executing the parent watches the children's store
heads, as it already watches its own head every `watch_ms`; a head carries the status, so this needs no
cross-run write. When every named child is final, the engine reads their results and commits, in one commit of
the parent, a `child.finished` for each, the `join` event with one `ChildResult` each (output, diffs, evidence
with its original binding, error), the joined evidence into the ledger, and the replacement of reservations by
usage. Everything in that commit is derived from the children's stored records, so a recovery that finds the
parent in the join phase recomputes it identically. While it waits, the parent is `running` (section 10.11),
its elapsed time counts, and a child's pending approval is resolved by the host under the child's ID.

**Cancellation and failure.** A cancelled parent records the cancellation, then cancels each child that is not
final (one commit per child, idempotent); a recovery of a cancelled parent finishes that. A failed or cancelled
child does not fail its parent: the parent learns it from `status` and `error` in the `ChildResult` and decides.

**Conflict handling for overlapping edits.** Children start from the same base revision and work in separate
workspaces, so their edits never interfere while they run; they can only conflict when the parent combines
them, and the parent does that explicitly, through a tool, never the runtime on its own:

* `workspace.apply_patch` (in `reins-tools`) already applies a verified diff only after checking the base hash
  of every file it touches, refusing with `stale_revision`, `data.paths` and `data.actual` and changing nothing
  when one differs. The design lets it take a child's `DiffRef` (an artifact of a child of the same run) instead
  of inline text. Applying a second child's diff that touched a file the first one changed fails exactly on the
  overlapping files: that is the explicit conflict of the plan's exit test.
* The controller decides what follows: keep one side, spawn a further child with both diffs as its input to
  reconcile them, or ask a model to merge, then check the result. Approvals of each apply are bound to the base
  hashes as for any patch (section 10.4).
* Verification stays exact: a child's evidence is bound to the child's revisions. If the parent's candidate is
  byte-identical to a child's final tree (one child's diff applied to an unchanged base), the revision is the
  same and that evidence counts at the parent's gate, provided revisions are comparable across a parent and
  its children (section 10.10 promises equality only within a run; see the open questions). After a real
  merge the candidate is a new revision, and the parent runs its checks again on it. "Independent workers
  produce checked patches" is then literally true: each child's patch arrives with evidence for its own
  revision, and the parent's result carries evidence for the merged one.

**Runtime and bindings.** The runtime resolves a child's extensions from the parent's (host-served controllers
and tools on the same connection, the same built-ins and MCP servers); worker processes are per run today, so a
child either starts its own (bounded by `max_concurrency`) or shares its parent's, an open question. The script
controllers of Rust, Go, Python and TypeScript get `spawn` and `join` calls whose outcomes are journal entries.
The journal format is in the protocol since revision 1.4 (section 6.8, step 8 phase 1,
[G8](missing-primitives.md#g8-the-script-journal-is-a-cross-language-contract-that-only-coresrcscriptrs-specifies-resolved-in-step-8)),
with section 6.8.9 reserved for these entries.

**What would prove it** (all of it before `children` is offered): the crash matrix of `core/tests/crash_matrix.rs`
extended to every store write of a `spawn` and a `join` (no duplicate or lost child, the same result after
recovery); two engines and a killed process during a join; reservations that make overspending impossible with
children running in parallel; `max_concurrency` with more children than slots; a cancel cascade; a child's
approval resolved while the parent waits; two children whose diffs overlap, with the conflict surfaced and
resolved by the controller; conformance scenarios for each, run by every binding.

### 1.3 Open questions

1. **Fan-out limits:** settings of the runtime only, or also additive `budget` members (a protocol revision)?
   Defaults?
2. **Budgets without a child spec:** split what the parent has left evenly among the children of a `spawn`, or
   require explicit child budgets when the parent has a limit?
3. **Which controllers a child may name:** any controller the runtime can resolve for the parent, only the
   parent's own, or a list in the configuration? Section 10.11 restricts tools, model roles and policies, not
   controllers.
4. **`join` errors and deadlines:** what joining a run that is not a child, or a child already joined, returns
   (`validation_failed` in the `join` event is the natural choice), and whether `join` takes a deadline (an
   additive member, or `config.deadlines`).
5. **Revisions across runs:** child evidence counting at the parent's gate needs equal revisions to mean equal
   content across a parent and its children. Since step 8 (phase 2) section 10.10 promises it in every run, and
   `DirWorkspaces` shares one object store per root
   ([missing primitive 8](missing-primitives.md#8-revisions-belong-to-one-run-resolved-in-step-8)); what is left
   is how a `spawn` names the revision a child starts from, since `OpenWorkspace.source` has no member on the
   wire.
6. **Workers of children:** a process per child (isolation, cost) or the parent's (shared state between
   children)?
7. **The host's view:** should the parent's `result` list its children (an additive member of the result), or is
   `child.started`/`child.finished` in the parent's log enough?
8. **Reclaiming children's workspaces** once joined: `workspace.discard` and the runtime's retention exist since
   step 8, phase 2
   ([P7](missing-primitives.md#p7-a-trial-workspace-cannot-be-discarded-and-a-finished-runs-workspaces-are-never-reclaimed-resolved-in-step-8));
   what is left is whether a `join` discards a child's workspaces or leaves them to retention.

### 1.4 Order of work

1. Prerequisites: revisions across runs (entry 8) and workspace discard (P7), done in step 8, phase 2.
2. Specification, as a protocol revision with notes in `VERSIONING.md`: answers to the open questions, the
   `DiffRef` argument of `workspace.apply_patch`, fan-out limits.
3. `reins-core`: the join phase, `spawn` and `join` execution, reservations, scheduling, cancellation, recovery,
   with the tests above; then offer `children`.
4. `reins-tools` and `reins-runtime`: the diff-reference apply, resolution of children's extensions.
5. Bindings: `spawn`/`join` in the script controllers and their journals; conformance scenarios; the matrix.

## 2. The rest of the "Later" row

* **Remote execution.** Step 7 added remote workers that lease decides, tool calls and model calls over HTTP
  (protocol section 11.6; [`CHANGELOG.md`](../CHANGELOG.md), "Unreleased"), and step 8 made the lease of a call that
  is not idempotent survive a restart of the runtime for workers that list `durable_leases` (H2); what they still
  lack is in
  [missing-primitives.md, step 7](missing-primitives.md#step-7-http-binding-remote-workers-raw-integrations-release-tests). Workspaces are `local` and `disposable` directories on the
  runtime's machine; container or remote-sandbox workspaces (the plan's "container or remote sandbox") would be
  further workspace kinds (`x_…` today, section 10.10) behind the same `WorkspaceProvider` trait, and are not
  started. Isolation levels are `none`, `process` and an optional Linux `sandbox` (`unshare`).
* **Richer retrieval.** Context today is the repository map and rules files of `RepoContext`
  ([`coding/README.md`](../coding/README.md)) or a context builder linked into the runtime. A host or a worker
  cannot serve a context builder yet
  ([P8](missing-primitives.md#p8-context-builders-verifiers-observers-and-stores-cannot-be-served-by-a-host-or-a-worker)),
  which is the first step for retrieval written outside Rust.
* **Language-specific tooling.** Check profiles are detected per directory
  ([`adapters/tools/README.md`](../adapters/tools/README.md)); language servers for symbols and diagnostics
  (plan section 4) are not started.
* **Optional learning.** Observers receive redacted events and remote export is opt-in (protocol sections 10.13
  and 12); there is no learning component, and observers cannot be served by a host or a worker (P8).

## 3. Other open items, by priority

Each item links to its full description. "High" items affect correctness, recovery or what a peer in another
language can do at all; "Medium" items have a documented workaround; "Low" items are conveniences.

| Priority | Item | Where | Planned in |
|---|---|---|---|
| High | Release prerequisites: the registry names `reins` taken on crates.io and PyPI. | [releasing.md, section 2](releasing.md#2-prerequisites-only-the-owner-can-meet) | The owner (out of scope of step 8) |
| High | A worker or host controller cannot learn the run's tool specifications or its `verify.require`; Rust's built-ins can. | [1](missing-primitives.md#1-controllers-cannot-learn-the-runs-tool-specifications), [2](missing-primitives.md#2-controllers-cannot-see-the-runs-verification-requirement) | Phase 4 |
| High | A worker tool's isolation is its own claim; the runtime does not contain worker processes. | [P2](missing-primitives.md#p2-a-worker-tools-isolation-is-the-workers-own-claim) | Phase 3 |
| Medium | Artifacts: workers cannot read or create them, in-process tools have no sink on the call. | [P1](missing-primitives.md#p1-workers-cannot-read-or-create-artifacts), [S4](missing-primitives.md#s4-in-process-tools-have-no-artifact-api-in-reins-core) | Phase 4 |
| Medium | The trial helpers of the bindings do not discard the fork they made (`workspace.discard` exists since phase 2). | [P7](missing-primitives.md#p7-a-trial-workspace-cannot-be-discarded-and-a-finished-runs-workspaces-are-never-reclaimed-resolved-in-step-8) | Phase 4 (trials in Python and TypeScript) |
| Medium | Hosts: what a host serves is fixed by its `hello`; capabilities are negotiated per connection, not per controller; context builders, verifiers and observers cannot be served. | [G2](missing-primitives.md#g2-what-a-host-serves-is-fixed-by-its-hello), [G3](missing-primitives.md#g3-capabilities-are-negotiated-per-connection-not-per-served-controller), [P8](missing-primitives.md#p8-context-builders-verifiers-observers-and-stores-cannot-be-served-by-a-host-or-a-worker) | Phase 4 |
| Medium | The Go binding has no script helpers for trial workspaces or structured model calls. (Its worker SDK came in step 8.) | [`bindings/go/README.md`](../bindings/go/README.md#gaps) | Phase 4 |
| Medium | A remote worker that announces again without `provides.policies` withdraws its policies in the runtime, while section 11.6 (since phase 2) says they stay in effect; a policy query leased in between is denied. | [H1](missing-primitives.md#h1-host-served-policies-are-not-available-over-http-resolved-in-step-8), [step 8, phase 2](missing-primitives.md#still-open-from-phase-2) | Phase 3 |
| Medium | Platforms: tests run on Linux only. For Windows, every crate and test binary cross-compiles and links, and `reins-tools` applies the Windows path rules, but no test runs on Windows here (Wine does not start in this container); macOS is type-checked only. Workers and a command's children die with the runtime (`PR_SET_PDEATHSIG`, process groups) on Linux only; Windows job objects and macOS parent-death are not built. Running the test suite on a Windows and a macOS machine is a release step for the owner. | [`runtime/README.md`](../runtime/README.md#workers-sections-7-and-9), [`adapters/tools/README.md`](../adapters/tools/README.md#platforms), [missing-primitives.md, step 8](missing-primitives.md#platforms-and-adapters-in-phase-1-not-entries-of-this-file), [phase 2](missing-primitives.md#platforms-and-adapters-in-phase-2-not-entries-of-this-file) | Phase 3 (supervision), phase 4 (bindings on Windows) |
| Medium | Live model APIs are covered by opt-in smoke tests that were not run for 0.1.0; the canonical chat request has text and tool calls only. | [`adapters/models/README.md`](../adapters/models/README.md) | Phase 4 (recorded wire cases, images and documents); running live tests stays opt-in |
| Low | MCP over stdio only, without sampling, elicitation or roots. | [`adapters/mcp/README.md`](../adapters/mcp/README.md) | Phase 3 |
| Low | Rust API convenience: per-run controller options in `Agent`. | [3](missing-primitives.md#3-the-agent-layer-has-no-per-run-controller-options) | Phase 4 |
| Low | A Go script that awaits something other than its context cannot be detected. | [G7](missing-primitives.md#g7-go-cannot-tell-that-a-script-waits-on-something-other-than-its-context) | Phase 3 |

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
| WIN-BUILD | Every crate and test target cross-compiles, links and passes clippy for Windows; POSIX-only tests are marked and checked by `tests/platform_gates.rs`; `ci/cross-check.sh`. No test runs on Windows here: Wine does not start in this container. | [missing-primitives.md, step 8](missing-primitives.md#platforms-and-adapters-in-phase-1-not-entries-of-this-file) |
| MACOS (recipe and `fullfsync`) | `cargo check` and clippy for macOS with header shims (type-checking only: no SDK, no linking, no tests); `Durability::Full` sets `fullfsync`. | [`adapters/sqlite/README.md`](../adapters/sqlite/README.md#durability) |
| WIN-TOOLS (portable part) | `reins-tools` applies the Windows path, program and file-system rules, tested on Linux through a test seam. | [`adapters/tools/README.md`](../adapters/tools/README.md#platforms) |
| MCP-REV | The targeted MCP revision was re-checked on 2026-12-16. | [`adapters/mcp/README.md`](../adapters/mcp/README.md) |

### Phase 2: workspaces across runs, verified diffs, retention and ownership

Phase 2 added to protocol revision 1.4 (unreleased); [`protocol/VERSIONING.md`](../protocol/VERSIONING.md) says
why it is not breaking. Every item has tests that fail without it, and all four conformance runners pass every
scenario over pipes and over HTTP where it applies (98 passed and 28 not applicable each,
[`conformance/MATRIX.md`](../conformance/MATRIX.md)). What phase 2 left open is listed in
[missing-primitives.md, "Still open from phase 2"](missing-primitives.md#still-open-from-phase-2).

| Item | What was closed | Where |
|---|---|---|
| 8 | A revision names content in every run; `reins-tools` keeps one object store per root, so a run can diff, read and list a revision of another run of that root, and a review can start from another run's base. A provider opens a workspace from a revision of another run (`OpenWorkspace.source`, `RevisionSource`), a Rust API with no member of `start` yet. | [8](missing-primitives.md#8-revisions-belong-to-one-run-resolved-in-step-8) |
| 5, 9 | `Workspace::read_at` and `Workspace::list_entries` (bounded, with kind and size, without opening a file); the tools `workspace.read` and `workspace.list` take `revision` (and `details`); `RepoContext` reads at the run's base revision. | [5](missing-primitives.md#5-no-listing-or-read-of-a-workspace-at-a-revision-resolved-in-step-8), [9](missing-primitives.md#9-no-listing-with-metadata-and-no-bounded-listing-resolved-in-step-8) |
| 7 | `Toolbox::fs_read_tools()` and `Toolbox::tools_declaring_only`; the reviewer uses the first. | [7](missing-primitives.md#7-no-read-only-tool-set-in-reins-tools-resolved-in-step-8) |
| P7 | The tool `workspace.discard`, with tombstones that recovery honours; the runtime's `retention.*` settings release the workspaces of final runs, delete the runs, collect the object store's garbage and give SQLite pages back. The bindings' trial helpers do not discard their forks yet. | [P7](missing-primitives.md#p7-a-trial-workspace-cannot-be-discarded-and-a-finished-runs-workspaces-are-never-reclaimed-resolved-in-step-8) |
| P3 | The verified-diff format and its apply algorithm are in the protocol (section 5.6), with 69 fixtures that `tools/validate.py`, `reins-tools` and the Go, Python and TypeScript appliers all play with the same outcome; the port uses the Go applier. | [P3](missing-primitives.md#p3-only-rust-can-apply-a-verified-diff-resolved-in-step-8) |
| P6 | On SQLite, a process takes over at once a run whose owner the operating system has ended (owner locks next to the store); `run_owned` carries `retry_after_ms` from the runtime. One machine only. | [P6](missing-primitives.md#p6-a-process-cannot-take-over-a-run-whose-owner-is-known-to-be-dead-resolved-in-step-8) |
| H3, M1 | A run started over HTTP records its principal (`x-owner`, created with the run by `Engine::start_marked`); `http.principals.<p>.runs` `"own"` hides every other run, and `remote_workers` limits the remote workers its runs may name. Worker principals are not scoped. | [H3](missing-primitives.md#h3-principals-are-not-scoped-to-runs-resolved-in-step-8) |
| G1 | By specification: where runs are kept is a setting of the runtime process (sections 8.3 and 9). | [G1](missing-primitives.md#g1-the-store-is-a-setting-of-the-runtime-process-not-of-a-run-resolved-in-step-8) |
| H1 | Workers serve policies (worker capability `policies`, policies of kind `worker`), over pipes and, leased, over HTTP; the three bindings' workers serve them, with end-to-end tests against the runtime. Rule K of section 11.6 is not implemented by the runtime yet. | [H1](missing-primitives.md#h1-host-served-policies-are-not-available-over-http-resolved-in-step-8) |
| SQLITE-RETENTION | `delete_run`, `final_runs`, incremental auto-vacuum, `reclaim`, `journal_size_limit` and the offline `compact` (`reins-runtime --compact`). | [`adapters/sqlite/README.md`](../adapters/sqlite/README.md#limits) |
| SQLITE-MULTIHOST | A store on a network or FUSE file system is refused unless `allow_network_filesystem` is set; several machines use one store through one runtime's HTTP transport. Detection is tested on Linux only. | [`adapters/sqlite/README.md`](../adapters/sqlite/README.md#limits), [`docs/release-tests.md`](release-tests.md) |
| C21 | Long names in the state directory of `reins-tools` are hashed (`%%` and a SHA-256), so they never collide with short ones. | [`adapters/tools/README.md`](../adapters/tools/README.md) |
| WIN-TOOLS (garbage-collection lock) | The object store's partition lock, from the standard library on Unix and Windows (Rust 1.89), without unsafe code. Windows: built and linked (x86_64-pc-windows-gnu) plus clippy, no test run (Wine does not start); macOS: cargo check plus clippy only. | [`adapters/tools/README.md`](../adapters/tools/README.md#platforms) |
