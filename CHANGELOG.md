# Changelog

This file records the changes of every package in this repository: the Rust crates, the Go module, the
Python package and the TypeScript package, together with the protocol they implement. The format follows
[Keep a Changelog 1.1.0](https://keepachangelog.com/en/1.1.0/). Each package follows
[Semantic Versioning](https://semver.org/) for its own interface; the protocol has a version and revisions of
its own ([`protocol/VERSIONING.md`](protocol/VERSIONING.md), whose section 8 is the protocol's change log).
[`docs/releasing.md`](docs/releasing.md) says how an entry becomes a release.

## [Unreleased]

Work of step 7 of the plan (weeks 9 to 12): the HTTP binding and remote workers, the raw integrations, the
release tests and the benchmarks. Nothing below is released. The protocol moves to revision 1.3 of version 1
(`min` 1, `max` 1 are unchanged); [`protocol/VERSIONING.md`](protocol/VERSIONING.md) says why 1.3 is not
breaking.

Work of step 8 (closing the roadmap) opens protocol revision 1.4, built over four phases
([`docs/roadmap.md`](docs/roadmap.md), section 4). The entries marked "1.4" below are its first phase, which is
complete: the specification and the packages that implement it (the engine, the runtime, the Go, Python and
TypeScript bindings, the platforms and the conformance results). The entries marked "1.4 phase 2" are its
second phase (workspaces across runs, verified diffs, retention and ownership), which is also complete in the
same sense. The entries marked "1.4 phase 3" are its third phase (child runs and contained processes), which is
also complete in the same sense. The entries marked "1.4 phase 4" are its fourth and last phase (what peers see
and serve: run information, capability sets per controller, `provide`, served context builders and observers,
artifacts of a call, structured output and media, the Go script helpers, stopping runtimes on Windows, and offline
wire recordings of the model APIs), which is also complete in the same sense, and settles what phases 2 and 3
left open ([`docs/missing-primitives.md`](docs/missing-primitives.md), "Left open by phase 2, settled in phase 4"
and "Left open by phase 3, settled in phase 4"). With it revision 1.4 is complete, and every entry of
`docs/missing-primitives.md` is resolved or recorded as by design. Revision 1.4 is still unreleased: what is left
before a release are the steps only the owner can take ([`docs/releasing.md`](docs/releasing.md), section 2).
**Platforms:** the tests run on Linux, Windows and macOS in CI (`.github/workflows/ci.yml`), which was added after
phase 4; until then they had run on Linux only, and what the first runs elsewhere found is under "Fixed". Some
things exist on one platform only: the sandbox and the limit on address space are for Linux (not macOS), and
**Windows enforces no resource limits**: `workers.limits` and `tools.limits` are refused there when the settings are
loaded. [`docs/release-tests.md`](docs/release-tests.md#gaps) lists the tests that do not run on every platform.
**No live model API was called**: the wire recordings of phase 4 are synthetic (`"source": "synthetic"`), and
recording the real APIs is a step for the owner ([`docs/releasing.md`](docs/releasing.md), section 2).
**Two readings of 1.4 are borderline** and are shipped as written:
the nesting floor of free-form values (a runtime accepts at least 100 levels, controller `state` 112, and may
refuse a deeper value where it enters, so a deployment where a 101 to 124-level value used to get through now
sees it refused), and, in phase 3, the containment of process workers that declare the isolation level
`sandbox` by the runtime. `protocol/VERSIONING.md` says why 1.4 is not breaking.

### Added

#### Protocol, revision 1.4, phase 1 (`protocol/`)

- **Script controllers and the journal** (section 6.8, new): the layout of a script controller's `state`
  (`journal`, `pending`), the `args` digest (RFC 8785, with `"\u0000workspace"` for a tool on a named
  workspace; an `input` hashes `{"prompt"}` and its `"schema"` when it has one), replay from the start,
  custom events of the last step only, errors with code `internal` and `data.reason` (`not_deterministic`
  with `step`, `unexpected_event`, `bad_journal`, `bad_arguments`, `awaited_outside`, `journal_limit` with
  `limit` and `size`), a bound on the RFC 8785 length of the state (1 MiB by default, clamped into 1 KiB to
  8 MiB), the reference script `journal-echo`, and 6.8.9 reserved for `spawn` and `join`. New schema
  definitions `ScriptState`, `JournalEntry` and `JournalPending` with fixtures; 20 conversations and 14
  digest cases under `protocol/fixtures/journal/` (manifest member `journal`), written by
  `tools/journal_fixtures.py` and checked by `tools/validate.py` (check 15).
- **Capabilities** (section 3.3): the kind *worker*, negotiated with workers only; the optional capability
  `deadline` and the member `deadline_ms` of the decide request (section 6.1), so a resent decide request is
  identical apart from it (6.5, 10.3, 11.6); the worker capability `durable_leases`, with which the lease of a
  call of a tool that is not idempotent survives a restart of the runtime (11.6), with the HTTP fixtures
  `http/renew/after-restart-durable.json` and `after-restart-not-durable.json`.
- **Policy queries** (7.8): `deadline_ms` is the real wait, and the runtime sends `cancel` when it stops
  waiting.
- **Refusals by settings** (4.3, 8.3): `denied` at `start` carries `data.source` `settings`, `data.reason`
  and `data.path`; fixture `valid/common/ErrorReply/denied-settings.json`; the `start` description of
  `openapi.yaml`.
- **Nesting** (2.5, 4.3, section 12 rule 8): the floor of 100 levels (`state` 112), at most 16 levels added
  by the messages of the protocol, and the refusal reason `too_deep` (borderline, see above). Where each refusal
  lands: a host operation fails with `invalid_message`; a decision with `controller_failed` whose `data.cause`
  is that error; a tool's or model's value or evidence with `validation_failed` (stage `output`); an adapter's
  error reply whose `data` is too deep keeps the adapter's code (`tool_failed` or `model_failed`, `data.reason`
  `too_deep`, `limit`, `path` into the error, and the error without its `data` as `cause`). The `schema` of an
  `input` action is bounded like a free-form value, and a runtime may drop a `delta` deeper than 100 levels
  (7.4).
- **Reconciliation** (8.14, 10.3, 4.3): a call to a tool that is not idempotent that fails with
  `unknown_outcome` during the call is reconciled at once, and `not_applied` ends it with a retryable
  `tool_failed`; `unknown_outcome` carries `data.effect` and `data.cause`; a paragraph on auditing
  exactly-once execution from the event log.
- **Result bounds** (5.3, 5.4, 8.4, 8.10, 8.14): evidence bounds (`evidence_limit`), `DiffRef.files`
  omitted beyond the runtime's limit, shorter `events` pages, a result and `run.completed` within one message
  (`controller_failed` with `data.reason` `result_too_large`), and so is the failure a controller gives (a
  `fail` action or an error reply to `decide`, its error without `data` as `data.cause`); a host applies
  `diffs`, never a diff found in `output`. One convention for limits in `data` (4.3): `limit` is a number for every code but
  `budget_exceeded`, `bound` names the bound, `size` is the measured value.
- `VERSIONING.md` records 1.4 (current revision) and the kind *worker*; `openapi.yaml` `info.version` is
  `1.4`.

#### Protocol, revision 1.4, phase 2 (`protocol/`)

- **Verified diffs** (section 5.6, new): the format of a diff artifact that starts with `reins-diff: ` (a
  header with `base_revision` and `revision`, one `reins-file` line per changed path with the digests and modes
  before and after, then git-style text and binary patches whose literals are zlib streams of stored blocks
  only) and the apply algorithm (header, paths, body, current state, base check, apply in memory at exact hunk
  positions, result check, confinement of paths and symbolic links, then write). Refusals are
  `validation_failed` with `data.stage` `input`, `data.reason` `bad_format`, `bad_path`, `not_regular` or
  `digest_mismatch` and `data.file`, or `stale_revision` with `data.paths` and `data.expected`. An applier MAY
  also refuse, before it writes anything, what it or its platform cannot apply, with a reason of its own (the
  bindings' `too_large`, `links_unsupported` and `windows_name`). Paths and link targets with a segment that NTFS
  or HFS+ reads as `.git` (`GIT~1`, `.git.`, `.git:x`, `.g\u200cit`), link targets with a NUL byte, string
  members with an unpaired surrogate escape and modes that are not strings are refused on every platform; an
  applier SHOULD check, just before each write, that the directories above the path are still directories. 69
  self-describing fixtures under `protocol/fixtures/vdiff/` (manifest member `vdiff`), played by an applier of
  `tools/validate.py` (check 16), by `adapters/tools/tests/vdiff_fixtures.rs` and by the Go, Python and
  TypeScript appliers.
- **Revisions across runs** (10.10): equal content SHOULD get equal revision identifiers in every run of a
  store; a tool MAY accept another run's revision and MUST then refuse one from another `root` (`not_found`,
  `data.revision`); a linked tool MAY discard a fork, never the default workspace (`validation_failed`,
  `data.reason` `default_workspace`); a `tool` action that names a discarded fork fails with `not_found` and
  `data.workspace`, and a `finish` whose candidate workspace was discarded is rejected by the gate (10.9:
  `verification_failed`, `missing` listing every required name, no `revision`).
- **Retention** (10.3): a runtime MAY reclaim the workspaces of final runs and remove final runs after
  documented periods; a removed run is `not_found`.
- **Ownership** (4.3, 8.9, 10.3): `run_owned` carries `data.retry_after_ms`
  (`valid/common/ErrorReply/conflict-run-owned.json`); a runtime MAY take over at once a run whose owner the
  operating system proves ended; the `resume` description of `openapi.yaml`.
- **Principals** (11.2): a host principal may be restricted to the runs it started (every other run is
  `not_found`) and to listed remote workers (`denied` at `start`); `http/events/not-own-run.json`; the
  descriptions of the host operations and of `not_found` in `openapi.yaml`.
- **Stores** (8.3, 9): where runs are kept is a setting of the runtime process, not part of a run.
- **Policies served by workers** (3.3, 7.2, 7.8, 9, 11.4, 11.6, 13): the worker capability `policies` and the
  host capability `worker_policies`; the definition `WorkerPolicy` (`{"kind":"worker","worker","name"}`) as a
  new alternative of `Policy`; `WorkerProvides.policies`, which `WorkerHelloResult` and `WorkerAnnouncement`
  accept only with `policies` in `capabilities`; the start check (`/config/policy/worker`,
  `/config/policy/name`); policy queries leased to remote workers; a remote worker announces the members a
  worker capability permits only after the response lists it, and an announcement that negotiates the
  capability without those members keeps the ones in effect (rule K). Fixtures `WorkerHelloReply/policies.json`,
  `WorkerAnnouncement/policies.json`, `Lease/policy-query.json`, `RunConfig/worker-policy.json`, two invalid
  `RunConfig/worker-policy-*` fixtures, `WorkerAnnouncement/policies-without-capability.json` and
  `http/announce/policies.json`; the `announce` description of `openapi.yaml`.
- `VERSIONING.md` records phase 2 in the 1.4 entry, with why each change is not breaking; sections 14 and 15
  of `README.md` gain the rows of these changes.

#### Protocol, revision 1.4, phase 3 (`protocol/`)

- **Child runs** (sections 4.3, 6.2, 6.4, 8.14, 10.8 to 10.11): `spawn` creates every child or none, after
  checks in a fixed order that refuse with `validation_failed`, `data.stage` `input` and `data.reason`
  `fan_out` (the runtime's bounds on the children of one `spawn`, of one run and on depth: `data.bound` names
  the bound, `data.limit` is its value, `data.size` the number the `spawn` would reach), `duplicate_key`,
  `grant_not_held`, `unknown_controller`, `budget` (`data.bound` the member of `Budget`, `data.limit` the
  largest value the parent could give) or `run_exists`, each with the `data.path` of what failed. A child's run
  ID is derived from the effect and the key (the reference runtime: `<effect>/<key>`), so that a `spawn`
  executed again creates no run twice. At most `max_concurrency` children are admitted; the others are
  `running` with only `run.started` in their log until a slot frees, and a child that waits for the host keeps
  its slot. Limits are capped by what the parent has left or shared out of it, and what a child consumes counts
  against the parent. `join` returns one `ChildResult` per child, in the order of `runs` or of spawning, with
  its diffs and evidence; a failed or cancelled child is a result, not an error (`error` is its error, or the
  `cancelled` error with its reason). A `join` is refused with `not_a_child`, `already_joined` or `too_large`
  (`data.path` `/runs/<i>` or `/runs`), and a child's `finish` output beyond the runtime's bound fails the
  child with `controller_failed`. A child negotiates its own capabilities, works on a private copy of the
  parent's default workspace at the parent's revision, with the same identifier, and is resolved under its own
  run ID while the parent stays `running` and its `pending` lists only its own requests. When a run ends, its
  children that have not ended are cancelled with a reason that names it, and a child that ends after its
  parent produces no `child.finished`. Fixtures `DecideRequest/spawn-error-fan-out.json`,
  `spawn-error-grant.json`, `join-error-not-a-child.json` and `join-value-results.json`, and
  `RunCancelled/parent-ended.json`.
- **`budget_exceeded.reserved`** (4.3, 10.8): the part of `used` that a parent holds in reserve for its
  children that have not ended (`RunFailed/budget-reserved.json`).
- **Revisions of descendants** (10.10, `RevisionId`): within a run and its descendants, equal revision
  identifiers imply identical workspace content.
- **The journal of child runs** (6.8.9, filled): entries of type `spawn` and `join` (no `name`), whose
  arguments digest is taken over `{"children": [...]}` and `{"runs": [...]}` (or `{}` for a `join` of every
  child); the `JournalEntry` and `JournalPending` type enums gain both; `bad_arguments` covers a `spawn`
  without children and a `join` whose `runs` is empty, repeats a run or holds a value that is not a RunId;
  a duplicate key is the runtime's `duplicate_key`, not `bad_arguments`; join values count against the
  journal bound.
- **The input loop of MCP tools** (6.8.8): the script helper `mcp_call` performs `mcp.<server>.<tool>` and,
  while the outcome is `tool_failed` with `data.reason` `input_required`, answers each request of
  `data.input_requests`, in the order of RFC 8785, with an `input` action (an elicitation) or a `model` action
  (a sampling request), then performs `mcp.<server>` with the continuation and the responses, for at most
  `max_rounds` rounds (default 8, clamped into 1 to 64; then `blocked`). Data it cannot read ends the loop with
  the `input_required` error as it is.
- **`journal-echo`** gains the steps `spawn`, `join` and `mcp_call`; six new conversations
  (`echo-spawn-join`, `echo-spawn-join-refused`, `echo-spawn-join-bad-arguments`,
  `bad-children-not-deterministic`, `echo-mcp-call`, `echo-mcp-call-ends`; 26 in all) and four new cases of
  `args-digests.json` (18 in all), written by `tools/journal_fixtures.py` and checked by `tools/validate.py`.
- **Isolation** (4.3, 5.2, 10.12, 12 rule 6, `IsolationLevel`): what `process` and `sandbox` guarantee, stated
  as one list (`sandbox`: no network, its own process namespace, a file system read-only outside the call's
  workspaces and a private temporary directory, the home directory hidden, no gain of privileges); process
  workers are contained by the runtime as a whole, at the highest level their tools declare, so a worker
  that provides a `sandbox` tool has no network for any of its tools; tools served by a host or a remote
  worker run where the runtime cannot contain them, and a runtime MAY refuse their claims. The
  `isolation_unavailable` row of 4.3 lists `data.isolation`, `data.tool` and `data.reason` (`machine`,
  `not_contained` or `workspace`; `ErrorReply/isolation-unavailable-not-contained.json`). `openapi.yaml` is
  unchanged.
- `VERSIONING.md` records phase 3 in the 1.4 entry, with why each change is not breaking and the borderline
  reading of sandboxed process workers; section 15 of `README.md` gains the rows of these changes.
- Settled at the close of phase 3 (text only, to match what the packages do): an empty `grants` means none and
  an encoder must not drop it, and a child's run ID has a long form above 179 characters (6.4); a reader treats
  nested nulls in `spawn` and `join` journal values as absent (6.8.3); `undeclared_input` (6.8.8); a final state
  recorded by a process that does not hold the run ends its lease (10.3); the binding of an approval is verified
  before the first start only (10.4); the shares of 10.8 (what counts as used, the two steps the parent keeps,
  equal shares rounded down, a cost share of 0 refused, the order of the budget refusals); in 10.11, nothing of
  the children is recorded while the parent waits for a decision, which children the runtime activates, the
  evidence bound of a join, a child's pending request invalidated when its parent ends, and recovery; in 10.12,
  that a descendant which calls `setsid` is not guaranteed to be ended at the level `process` (`sandbox` ends it),
  what "no network" means for sockets and variables, what a sandboxed worker may write, and the platforms
  (Windows job objects, no `sandbox` outside Linux). Five rows in section 15.

#### Protocol, revision 1.4, phase 4 (`protocol/`)

- **Run information** (3.3, 6.1, 6.8.2, E1): the capability `run_info` and the decide-request member `run_info`
  (`RunInfo`: the run's tool specifications in the order of `config.tools`, each model role's chat features as the
  common features of its bindings, `verify`, `grants` and the controller's `options`). It is present in every
  request once negotiated, is never journaled (a script that branches on it fails replay with `not_deterministic`),
  carries no credential, and is bounded by `controllers.run_info_bytes` (2 MiB by default): a `start` whose
  `run_info` would exceed it fails with `validation_failed`, `stage` `config`, `reason` `too_large`, `limit`,
  `bound` and `size`. A controller that did not negotiate `run_info` still never sees `options`. Fixtures
  `DecideRequest/run-info.json`, `RunInfo/*` and two invalid ones (`run-info-not-negotiated`,
  `run-info-without-grants`).
- **Capabilities per controller and the worker capabilities `provide` and `artifacts`** (3.2, 3.3, 7.2, E2): with
  `provide`, a worker's (or host's) controller items may declare `capabilities`, and the set of a controller is the
  base set together with what it declares and the runtime lists; a controller that declares nothing keeps the set of
  its connection. A model item may declare its chat `features`. `ProvidedController` and `ProvidedModel` in
  `common.schema.json`; `WorkerProvides` gains `context_builders` and `observers`; fixtures
  `WorkerHelloReply/per-controller-capabilities.json`, `WorkerAnnouncement/per-controller-capabilities.json`
  and invalid ones for each member sent without `provide`.
- **`provide`** (8.15, E3): a host operation on the pipe, permitted by the host capability `provide` that the host
  lists in its `hello`, that adds (`provides`, a `HostProvision`) and withdraws (`withdraw`, a `HostWithdrawal`)
  controllers, tools, models, policies, context builders and observers; its result is a `ProvideResult` of every
  name the connection provides afterwards, sorted, per kind. Runs that become active after the reply see the
  change; an active run keeps what it resolved, but a withdrawn item is missing for it. A host that lists `provide` sends one `provide` right after `hello`
  with what needs it. Over HTTP a remote worker announces again instead (11.6). Fixtures `ProvideRequest/*`,
  `ProvideReply/*`, `ErrorReply/provide-unsupported-capability.json`.
- **Context builders and observers served on the wire** (7.9, E4): the adapter capabilities `context:<name>`
  (args `ContextArgs`, value `ContextValue` with `items`, bounded by `context.items`) and `observer:<name>` (args
  `ObserverArgs`: a batch of committed events without payloads, and `dropped` when the runtime's queue
  overflowed), their invocation, deadlines, batching and the redaction of observer events. A builder provided by
  more than one source refuses the run with `validation_failed`, `stage` `config`. Fixtures
  `InvokeRequest/context-builder.json`, `InvokeRequest/observer-batch.json`, `ContextArgs/*`, `ContextValue/*`,
  `ObserverArgs/*`.
- **Artifacts of a call** (5.4, 7.10, 8.16, 11.6, E5): a worker with the worker capability `artifacts` sends the
  requests `artifact` (`WorkerArtifactParams`) and `put_artifact` (`PutArtifactParams`) for a call in flight; a
  host with the host capability `artifacts` sends the host operation `put_artifact` for a host-served tool's
  invocation; a remote worker uses the lease steps `artifact_read` (`GET
  /v1/workers/{worker}/leases/{lease}/artifacts/{ref}`) and `artifact_put` (`POST
  /v1/workers/{worker}/leases/{lease}/artifacts`). Kinds `json`, `text`, `log` and `binary` (never `diff`);
  references are content-addressed; a peer reads only what the request in flight names or what the same call put,
  and anything else is `not_found`; settings `artifacts.put_bytes`, `call_puts`, `call_bytes`, `call_reads` and
  `run_bytes`. Fixtures `WorkerArtifactRequest/*`, `WorkerArtifactReply/*`, `WorkerPutArtifactRequest/*`,
  `WorkerPutArtifactReply/*`, `PutArtifactRequest/*`, `PutArtifactReply/*`, `ArtifactPut/*`, the `ErrorReply`
  fixtures `artifact-not-referenced`, `put-artifact-not-in-flight` and `put-artifact-too-large`, and the HTTP
  fixtures `artifact_read/*` and `artifact_put/*`. `openapi.yaml` gains the two lease paths (E12).
- **Structured output and media** (7.7, E6): the chat features `structured`, `image` and `document`; the request
  member `structured` (`StructuredRequest`: `name` and `schema`; not with `tools`) and the output member
  `structured`; the content blocks `image` and `document` and an image in a tool result, with `MediaSource`
  (`base64`, `text`, or `artifact`, which the runtime resolves to `base64` or `text` before a provider sees it;
  `media.item_bytes`, `media.call_bytes`). A call that uses a feature its role's bindings do not all declare fails
  with `validation_failed`, `stage` `input`, `reason` `unsupported_feature`, `feature`; an output without
  `structured` for a structured request is `model_failed` with `reason` `no_structured_output`. The script helper
  `structured(role, name, fields, schema)` (6.8.3) builds `{"messages": [{"role": "user", "content": <JCS of
  fields>}], "structured": {"name", "schema"}}`, so a structured call digests the same in every language. Fixtures
  `ChatRequest/*` (structured, image, document), `ChatOutput/structured.json`, `StructuredRequest/*`,
  `MediaSource/*`, `ImageBlock/*`, `DocumentBlock/*`; `journal/echo-structured.jsonl` (27 conversations) and the
  nineteenth case of `args-digests.json`, written by `tools/journal_fixtures.py`.
- **Error data** (4.3, E7): `validation_failed` gains `feature`, the reasons `too_many` and `unsupported_feature`,
  and `too_large` with `limit`, `bound` and `size` for `run_info`, artifacts and media; `conflict` gains the reason
  `not_in_flight` with `invoke` or `lease`; `model_failed` gains the reason `no_structured_output`.
- **Workers without a handshake** (3.4, E8): the members that require `provide` are ignored for a worker with
  `handshake: false`.
- `VERSIONING.md` records phase 4 in the 1.4 entry (E1 to E12, each with why it is not breaking); section 15 of
  `README.md` gains the decisions of phase 4 (E11). The phase-3 open items are settled in text: the description
  of `ChildSpec.budget`, and in 10.12 that on Linux the reference runtime's resident launcher is a child
  subreaper, which ends every live descendant of the launcher, whether it left the call's process group with
  `setsid` or not, when the call's process ends, at its deadline and on cancellation, and that the runtime does the
  same before it ends a process worker's group; not reached are the descendants of a launcher killed outright and
  processes that do not descend from it, and macOS has no subreaper.
- At the close of phase 4 (sections 6.8.3, 7.7, 10.12, 11.6, 14): a `structured` of `null` is an answer, which the
  schema decides, and the script helpers of every language read it as none (`model_failed`, `no_structured_output`);
  the tool convention of the ask helpers names Go's `ctx.Ask`; the ask and trial helpers have a conversation of
  their own, `journal/echo-trial-ask.jsonl` (28 conversations), with cases 20 to 24 of `args-digests.json`, written
  by `tools/journal_fixtures.py`; section 10.12 says what the Linux launcher reaches and what it does not, and that
  the runtime removes the empty run directory of a sandboxed worker; a withdrawn tool is `unsupported_capability`
  `tool:<name>` (11.6). Five `put_artifact` answers among the new fixtures stated byte counts that did not match
  their content and were corrected (`http/artifact_put/json.json`, `valid/adapter/WorkerPutArtifactReply/ref.json`,
  `valid/host/PutArtifactReply/ref.json` and `same-content-again.json`,
  `invalid/adapter/WorkerPutArtifactReply/unknown-kind.json`, whose reason is another); `tools/validate.py` now
  checks the length and digest of every put answer and the offsets of every read chunk (check 17).

#### Rust crates, 1.4 phase 4

- `reins-protocol`: the types of phase 4: `Capability::RunInfo`; `WorkerCapability` and `HostCapability` gain
  `Provide` and `Artifacts`; `CapabilitySet::for_controller`; `RunInfo` and `RoleFeatures` (`DecideRequest.run_info`);
  `ProvidedController`, `ProvidedModel`, `NamedItem` members of `WorkerProvides` (`context_builders`,
  `observers`); `ProvideParams`, `HostProvision`, `HostWithdrawal`, `ProvideResult`, `ProvidedNames` and the host
  operations `provide` and `put_artifact`; `ContextArgs`, `ContextValue`, `ObserverArgs`; `ArtifactPut`, `PutKind`,
  `WorkerArtifactParams`, `PutArtifactParams` and `Receiver::WorkerWithArtifacts` in the codec;
  `http::Operation::ARTIFACT_READ` and `ARTIFACT_PUT`; `ChatFeature`, `ChatFeatureSet`, `ChatFeatures`,
  `StructuredRequest`, `MediaSource`, `ContentBlock::Image` and `ContentBlock::Document`, `ToolResultPart`,
  `ChatRequest::check_features`, `ChatRequest::media` and `unsupported_feature`. **Struct literals:**
  `ChatRequest`, `ChatOutput`, `DecideRequest` and `WorkerProvides` have new members, and the content of a tool
  result is text or a list of `ToolResultPart` (`ToolResultContent`).
- `reins-core`, `script`: `ScriptContext::structured(role, name, fields, schema)` and `structured_request`
  (section 6.8.3), journaled as an ordinary `model` entry; `ScriptContext::run_info`, `tools`, `verify_require` and
  `features(role)` read the request's `run_info`, which is never journaled; a script controller declares
  `run_info`; `decide_with_run_info`. `core/tests/script.rs` and `core/tests/script_fixtures.rs` play
  `echo-structured.jsonl` and the new digest case; `ScriptController::decide` passes the call's `run_info` to the
  script (it was dropped when the engine served it, so a Rust script read none:
  `a_script_served_by_the_engine_reads_the_runs_run_info`), and `core/tests/script_fixtures.rs` pins the requests of
  the ask and trial helpers (`echo-trial-ask.jsonl`, cases 20 to 24).
- `reins-core`, run information (entries 1, 2, 3): `DecideCall` is `#[non_exhaustive]`, built with
  `DecideCall::new`, and carries `run_info` (when negotiated) and `artifacts`; `RunControllerFactory` builds a
  controller per run from a `ControllerSetup` (options, run, tools, models, `verify_require()`), registered with
  `EngineBuilder::run_controller_factory`; `EngineBuilder::run_info_limit` (2 MiB by default) and the rule that
  `run_info` and the joined children together stay within 14 MiB; `AgentConfig::controller_factory` and
  `controller_options`, `Agent::start_with(task, StartOptions { run, controller_options, require })` and
  `Agent::start_config`, which refuses another controller at `/config/controller`. Tests: `core/tests/run_info.rs`,
  `core/tests/agent.rs`.
- `reins-core`, served extensions and artifacts (P8, S4): `Extensions::observers` (per-run observers receive only
  their run's durable events, never `model.delta` or `tool.progress`); context items bounded by
  `EngineBuilder::context_items` (4096 by default); `ToolCall::artifacts` and `DecideCall::artifacts`
  (`Artifacts` with `put`, `read`, `read_all` and `put_wire`, in flight only, closed with the call), bounded by
  `ArtifactLimits` (`EngineBuilder::artifact_limits`), with crash coverage of the put in `core/tests/crash_matrix.rs`.
  Tests: `core/tests/artifacts.rs`, `core/tests/context.rs`.
- `reins-core`, structured output and media (S1): `ModelProvider::chat_features` and
  `ScriptedProvider::with_features`; a call that uses a feature its role's bindings do not all declare, a
  `structured` request with `tools`, and a media source its block does not accept are refused before the call;
  artifact sources are resolved and bounded by `MediaLimits` (`EngineBuilder::media_limits`). Tests:
  `core/tests/models.rs`.
- `reins-coding`: `register_run_aware`, `repair_run_factory` and `review_run_factory` register the repair and review
  controllers as run-aware factories that read the run's tools and verification requirement; `CodingAgent::start`
  and `ReviewAgent::start` go through `Agent::start_with`. `coding/tests/recorded.rs` replays a recorded repair
  (`coding/tests/fixtures/repair.jsonl`, synthetic); `coding/tests/live.rs` writes a scrubbed recording when
  `REINS_LIVE_RECORD_DIR` is set (owner only, needs a key).
- `reins-sqlite`: `two_processes_cascade_one_tree_at_once` in `tests/multiprocess.rs` (a phase-3 leftover).
- `reins-models` (S1, LIVE-TESTS): the Anthropic and OpenAI adapters answer structured requests (`output_config`
  format, `response_format`; a schema whose root is not an object is wrapped and unwrapped) and send image and
  document blocks; each declares its chat features (`chat_features`, forwarded by the recording, replay and router
  providers; `ReplayProvider::with_features`); an answer without the structured value is `model_failed`
  `no_structured_output`. Wire recordings under `adapters/models/tests/wire/{anthropic,openai}/` (eight cases per
  provider, 48 files, `"source": "synthetic"`, model name `recorded-model`) are replayed through local servers
  (`wire_recordings_replay`) and checked to be scrubbed (`wire_recordings_are_scrubbed`); the recorder mode
  (`REINS_LIVE_RECORD_DIR` in the ignored live tests) and `REINS_WIRE_WRITE=1` write them. No test calls a model
  provider.
- `reins-mcp` (S4, S5): a large result is stored through the call's artifacts handle; `McpOptions::artifacts` and
  `with_artifacts` are deprecated and used only for a call without a handle. An MCP tool's output schema is wrapped
  (`content`, `structured` referring to the server's schema under `$defs.mcp_output`, whose root `$id` is dropped
  and whose references are retargeted), so the call's value validates against `ToolSpec.output_schema`. Sampling
  requests may carry images in user messages.
- `reins-tools`: on Linux the resident launcher is a child subreaper; `launch::end_descendants` ends every live
  descendant of the launcher when the command ends, at its deadline and on cancellation, also one that called
  `setsid`. The test `children_in_a_new_session_outlive_the_process_level` is renamed
  `children_in_a_new_session_outlive_a_command_without_a_launcher`.
- `reins-runtime` (entries 1, G2, G3, P1, P8, S1): `run_info` is offered to hosts, process workers and remote workers
  (setting `controllers.run_info_bytes`, 2 MiB by default, 64 KiB to 8 MiB, at most 14 MiB together with
  `children.join_bytes`); capability sets per controller at resolution, lease and recovery; the host operation
  `provide` within `host.max_controllers` (256), `max_tools` (1024), `max_models` (256), `max_policies` (64),
  `max_context_builders` (64) and `max_observers` (16), a withdrawn item missing for active runs; served context
  builders (`context.items`, 4096) and observers (`observers.queue_events` 1024, `queue_bytes` 4 MiB,
  `batch_events` 256, `batch_bytes` 1 MiB, `deadline_ms` 10 000, `flush_ms` 5 000) from hosts, process workers and
  remote workers; a worker's `artifact` and `put_artifact` requests (at most 16 served at once per connection), the
  host operation `put_artifact` and the lease steps `artifact_read` and `artifact_put`, bounded by
  `artifacts.put_bytes` (4 MiB), `call_puts` (64), `call_bytes` (32 MiB), `call_reads` (1024) and `run_bytes`
  (256 MiB); `media.item_bytes` (5 MiB) and `media.call_bytes` (8 MiB); the chat features of host, worker and
  remote-worker models; the runtime ends what a killed worker started in a session of its own
  (`end_descendants`), and removes the empty run directory of a sandboxed worker after a failed `start` and when the
  run closes. Every setting has a default and bounds and is refused out of them, naming its path. Tests:
  `runtime/tests/provide.rs`, `runtime/tests/served.rs`, `runtime/tests/workers.rs`,
  `runtime/tests/remote_workers.rs`, `runtime/tests/lease_restart.rs`, `runtime/tests/mcp.rs`,
  `runtime/tests/containment.rs`, `runtime/tests/adversarial_workers.rs`.

#### Rust crates, 1.4 phase 3

- `reins-protocol`: `JournalEntryType::Spawn` and `JournalEntryType::Join` (entries without a name); the
  definitions of the isolation levels on `IsolationLevel`.
- `reins-core`, `script`: `ScriptContext::spawn(Vec<ChildSpec>)` returns the `SpawnedChild`ren and
  `ScriptContext::join(Option<Vec<RunId>>)` the `ChildResult`s, both journaled and replayed like the other
  actions (section 6.8.9); `ScriptContext::mcp_call(server, tool, args)` and `mcp_call_with_rounds(..,
  max_rounds)` run the input loop of an MCP tool (section 6.8.8), with `DEFAULT_MCP_ROUNDS` (8) and
  `MAX_MCP_ROUNDS` (64); a script controller declares the capability `children`. `core/tests/script.rs` and
  `core/tests/script_fixtures.rs` play the new conversations and digest cases. A `spawn` whose child is not a
  child specification (`Definition::CHILD_SPEC`, new in `reins-protocol`: a budget member out of range, a grant
  given twice) fails the decide call with `bad_arguments`, naming the child, as in the other three languages.
- `reins-core`, child runs (see "Child runs" in `docs/reference/core.md`): the engine executes `spawn` and `join`
  (`ChildSettings` with its defaults, bounds and `clamped()`, `EngineBuilder::children`,
  `Engine::child_settings`; `ids::child_run_id`; `Phase::Join`; `ParentLink`, `ChildState`, `ChildPlan`,
  `ChildRecord` and the `RunRecord` members `parent`, `children` and `child_usage`; budget reservations and
  shares; admission, the supervisor, the cascade and recovery of every phase); `EngineBuilder::inherited_marks`
  (`InheritedMarks`); `store::eligible` and `store::descendants` for trees; joined evidence bounded by
  `results.evidence_item_bytes` and `results.revision_evidence_bytes` (`ResultLimits`); a `workspace.apply_patch` with `diff_ref` resolved before the
  policy (`Tool::patch_ref`, `Tool::patch_paths`, `PatchRef`, `ToolCall.patch`, `FnTool::with_patch_ref`); the
  isolation of a tool's own process (`Tool::contained`) and the reasons of `isolation_unavailable`
  (`IsolationReason`: `machine`, `not_contained`, `workspace`). Every new write is in the crash matrix
  (`core/tests/crash_matrix.rs`, trees). **Struct literals:** `extensions::RunInfo` has the new member `parent`
  and `RunRecord` the members above; `ToolCall` is `#[non_exhaustive]` already.
- `reins-sqlite`: child runs persist with no migration (the record is JSON); the tree sections of
  `tests/crash_matrix.rs`, and `tests/multiprocess.rs` (a process killed during a join is completed by another).
- `reins-sys` (new crate, `sys/`): Windows job objects in safe code over `win32job` 2.1 (`job::KillOnCloseJob`,
  `job::contain_current_process`); empty on other platforms. It adds no unsafe code. **No resource limits:**
  `win32job` has none for memory or CPU time.
- `reins-tools`: the resident launcher `launch` (`dispatch()`, `Limits` with `memory_mb`, `cpu_seconds`,
  `open_files` and `file_size_mb` and their bounds, `Platform`, `Launch`, `Sandbox`, `SANDBOX_ARGS`,
  `PARENT_POLL`): a process group, a watch of the parent (`getppid` every 100 ms; on Windows a nested
  kill-on-close job), limits applied before the program runs, core dumps off; the Linux sandbox
  (`--sandbox-exec`: no network, its own PID namespace, read-only outside its writable directories, a private
  `/tmp`, the home directory and `/run`, `/var/run` and `XDG_RUNTIME_DIR` hidden, the session variables removed,
  no new privileges), probed by running it once; `ExecConfig::launcher` and `ExecConfig::limits`,
  `Executor::contained`, and `Tool::contained` for `exec.run`, `check` and the `git.*` tools; on Windows a
  command's tree is ended through the launcher's job or a job of its own. `workspace.apply_patch` takes
  `diff_ref: {run, ref}` (a joined child's diff, read through `ArtifactSink::joined_diff`, `JoinedDiff`;
  `artifacts::MAX_JOINED_DIFF_BYTES`, `NOT_JOINED`, `UNKNOWN_DIFF`, `NOT_A_DIFF`), refused as `stale_revision`
  with `data.paths` when it overlaps what changed since its base; `DirWorkspaces::run_dir`.
- `reins-mcp`: servers reached over Streamable HTTP (`ServerConfig.url` and `token`, `TokenSource`,
  `HttpOptions` with its bounds; the legacy fallback; redirects never followed; the 2024-11-05 HTTP+SSE
  transport refused), behind the default feature `http`, which links `reins-models`; input requests
  (`ServerConfig` `elicitation`, `sampling` (`SamplingConfig`), `roots`, `input_rounds`; the `input_required`
  data of section 6.8.8, with `schema/input-required.schema.json`; `McpCompanion`, `companion_name`,
  `companion_server`); servers started through a launcher (`McpOptions::launcher`, `Launcher`), and on Windows
  without one in a job of their own. **Rust 1.88 or newer** (was 1.85). **Struct literals:** `ServerConfig` has
  new members (it implements `Default`).
- `reins-runtime`: child runs (`children.*` settings, `children` offered unless `children.enabled` is `false`,
  inherited marks, tree retention); the binary is its own resident launcher, and every worker, MCP server and
  command of a built-in tool is started through it (`RuntimeOptions::with_worker_launcher`); `workers.limits`
  and `tools.limits`; a worker whose tools declare `sandbox` is restarted into the sandbox after `hello`
  (`SANDBOX_MEMO`); `isolation.peer_claims` and `--isolation-claims`; on Windows a kill-on-close job at start
  (`RuntimeOptions::with_kill_on_exit_job`, `supervision_plan`, `Os`, `Supervision`) and the console signals;
  MCP servers by `url` with `token`, `mcp.http.*`, `elicitation`, `sampling`, `roots`, `input_rounds`,
  `mcp.continuations`, `mcp.continuation_ms` and the companion tools `mcp.<server>`. On Windows,
  `workers.limits` and `tools.limits` are refused at load, naming the member; `memory_mb` is refused on macOS.
- `Cargo.lock` gains `reins-sys`, `win32job` 2.1.0, `windows` 0.62.2 (with its `windows-*` crates) and
  `thiserror` 1.0.69, all for Windows targets only.

#### Rust crates, 1.4 phase 2

- `reins-protocol`: `HostCapability::WorkerPolicies` (`worker_policies`), `WorkerCapability::Policies`
  (`policies`), `config::WorkerPolicy` (`worker`, `name`) with `WorkerPolicyKind`, the variant
  `Policy::Worker`, and the member `WorkerProvides::policies`. **Struct literals and matches:** code that
  builds a `WorkerProvides` with a struct literal must add `policies: None`, and an exhaustive `match` on
  `Policy` needs an arm for `Policy::Worker`.
- `reins-core` (see "Workspaces" and "Retention and marks" in `docs/reference/core.md`):
  `workspace::tree_revision` and `TreeKind` (a revision names content in every run); `OpenWorkspace.source`
  (`RevisionSource { run, workspace, revision }`), recorded in `WorkspaceRecord.source` and reopened on
  recovery; `Workspace::list_entries` (`Listing`, `EntryInfo`, `EntryKind`, `MAX_LIST_ENTRIES` = 100 000),
  and `Workspace::read_at`; discards (`ToolCall::discards`, `Discards`,
  `WorkspaceProvider::discard`, `DiscardedWorkspace`, `WorkspaceRecord.discarded`; a discarded candidate fails
  the gate); retention (`RunRecord.ended_ms`, `Store::final_runs` with `FinalRuns`, `Store::delete_run`,
  `store::eligible`, `WorkspaceProvider::release_run`, `Store::reclaim` with `Reclaimed`, in the store suite);
  `Engine::start_marked` (marks stored with the run, M1); `Extensions::worker_policy`;
  `testing::revision_of_files` and `testing::workspace_suite`; `ToolCall::for_test`. **Struct literals:**
  `ToolCall` is `#[non_exhaustive]`, and `OpenWorkspace` and `WorkspaceRecord` have new members.
- `reins-tools`: one object store per root (`<state>/roots/<key>/`) shared by its runs, with use markers per
  run, so a run can diff, read and list a revision of another run of the same root; workspaces opened from a
  `RevisionSource`; `list_entries` and `read_at` on `DirWorkspace`; the tools `workspace.read` and
  `workspace.list` take `revision` (and `details`); `Toolbox::fs_read_tools` and
  `Toolbox::tools_declaring_only`; the tool `workspace.discard`; `DirWorkspaces::remove_run`,
  `collect_garbage` and `collect_garbage_if_pending` (`GcReport`), with a partition lock taken one partition at
  a time; long names in the state directory hashed (`%%` and a SHA-256, C21). Every new write is interrupted in
  `tests/across_runs.rs` and `tests/retention.rs`. `VerifiedDiff` refuses a path with a segment that is an
  alias of `.git` while it reads the diff (step 2 of section 5.6), and a link whose target has such a segment or
  a NUL byte before it writes (step 8), both with `bad_path` and `data.file`. Rust 1.89 or newer
  (`File::try_lock`).
- `reins-sqlite`: migration 2 (`ended_ms` and its index), `final_runs`, `delete_run`; owner locks
  (`<store>.owners/<owner>.lock`): a lease whose owner's lock can be taken is taken over at once (P6);
  `auto_vacuum = INCREMENTAL` for new files, `reclaim`, `journal_size_limit` (`JOURNAL_SIZE_LIMIT`, 64 MiB) and
  `SqliteStore::compact` (`CompactReport`); a store on a network or FUSE file system is refused
  (`network_filesystem`) unless `SqliteOptions::allow_network_filesystem` is set. Rust 1.89 or newer.
- `reins-runtime`: `retention.*` settings (`workspaces_after_ms`, `runs_after_ms`, `sweep_interval_ms`,
  `sweep_batch`, `reclaim_pages`) and the sweeper; `--compact`; `sqlite.allow_network_filesystem`;
  `http.principals.<p>.runs` (`"all"` or `"own"`, the mark `x-owner`) and `http.principals.<p>.remote_workers`
  (`denied`, `remote_worker_not_allowed`); policies of kind `worker` over pipes and leased over HTTP, where an
  announcement that negotiates `policies` without `provides.policies` keeps the policies of the announcement it
  replaces (rule K of section 11.6); `conflict`
  `run_owned` with `data.retry_after_ms`, and a startup recovery that retries once the runs another process held
  when their leases lapse. Rust 1.89 or newer.
- `reins-coding`: `RepoContext` builds its map and reads the rules files at the run's base revision (with
  `list_entries` and `read_at`), and `ReviewAgent` uses `Toolbox::fs_read_tools`. With its default feature
  `tools` it needs Rust 1.89, as `reins-tools` does.

#### Rust crates, 1.4 phase 1

- `reins-protocol`: the module `depth` (`MAX_VALUE_DEPTH` 100, `MAX_STATE_DEPTH` 112, `MAX_WRAPPER_DEPTH`
  16, `depth`, `too_deep`, iterative); the module `journal` (`ScriptState`, `JournalEntry`,
  `JournalPending`, `JournalEntryType`); `Capability::Deadline`; `WorkerCapability` with `DurableLeases`;
  the member `DecideRequest::deadline_ms`. **Struct literals:** code that builds a `DecideRequest` with a
  struct literal must add `deadline_ms: None` (or use `DecideRequest::new`).
- `reins-core`: `script` follows section 6.8: `ScriptErrorReason`, `action_digest`, `journal_size`,
  `ScriptContext::input_with_schema`, `ScriptController::with_journal_limit` (clamped) and
  `journal_limit`; `core/tests/script_fixtures.rs` replays `protocol/fixtures/journal`.
- `reins-core`, stop reasons (H4): `call::StopReason` (`Cancelled`, `DeadlineExceeded`),
  `CancelToken::cancel_because` (the first reason wins) and `CancelToken::reason` (falls back to the nearest
  cancelled ancestor); the engine sets `DeadlineExceeded` before it gives up on a call at its deadline.
- `reins-core`, deadlines (G4, R4): `Controller::decide_within(call, deadline_ms, cancel)` and
  `DecideCall::to_request_within`, with `deadline_ms` the time left when the run negotiated `deadline`;
  `Policy::decide_within(query, deadline_ms, cancel)` with the time the engine really waits and a token
  cancelled when it stops waiting. The defaults call `decide`; the engine always calls the `_within` methods.
- `reins-core`, nesting (H7): free-form values are checked where they enter (`start`, `signal`, `resolve`,
  decisions and controller error replies, the `schema` of an `input` action, tool and model values, evidence
  and error replies); `errors::too_deep`; a delta deeper than 100 levels is dropped before it becomes an event.
- `reins-core`, reconciliation during the call (R3): a tool that is not idempotent whose `invoke` reports
  `unknown_outcome` is reconciled at once within what is left of its deadline (`effect.reconciled`, then the
  call completes, fails with a retryable `tool_failed`, or fails with `unknown_outcome` and `data.effect`,
  `data.cause`); `Tool::reconcile_within(call, cancel)` (default: `reconcile`). `core/tests/crash_matrix.rs`
  gains the case `unknown_in_call` and the audit of section 10.3 rebuilt from the events alone
  (`effect_records_can_be_rebuilt_from_events`, P5).
- `reins-core`, result bounds (H6): `engine::ResultLimits` (`evidence_item_bytes`, `revision_evidence_bytes`,
  `diff_files_bytes`, `result_bytes`, with defaults and bounds, clamped), `EngineBuilder::result_limits` and
  `Engine::result_limits`; evidence over its bound fails the call (`validation_failed`, `evidence_limit`);
  `DiffRef.files` is left out beyond its bound; a `finish` result, and the failure a controller gives, that
  would not fit fail the run with `result_too_large` (a failure's message is kept to 4 096 bytes in
  `data.cause`); an `events` page holds fewer events when they would not fit, at least one.
- `reins-runtime`, settings: `results.result_bytes`, `results.evidence_item_bytes`,
  `results.revision_evidence_bytes`, `results.diff_files_bytes` (refused outside their bounds, naming the
  setting); a `start` that the settings do not allow is `denied` with `data.source` `settings`, `data.reason`
  and `data.path` (R1).
- `reins-runtime`, deadlines: `deadline_ms` reaches a host-served controller that negotiated `deadline`, a
  decide sent again to a restarted worker carries the time left, and a leased decide carries the time left when
  it is leased (G4); a host-served policy query carries the engine's real wait and is cancelled when the engine
  stops waiting (R4); a lease closes as `deadline_exceeded` or `cancelled` from the call's stop reason
  (`DEADLINE_MARGIN` removed, H4).
- `reins-runtime`, durable leases (H2): with a remote worker that announced `durable_leases`, the lease of a
  call of a tool that is not idempotent is marked in the store (`x-lease/<call>`) before it is granted and
  restored before the runtime serves again, so the worker's renewal, deltas and reply after a restart reach the
  run. A restored lease closes when its run ends, its renewals are capped at the call's deadline, ended entries
  are forgotten, and one closed at the reconciliation deadline answers 504 `deadline_exceeded`. Tests:
  `runtime/tests/lease_restart.rs` (two runtime processes on SQLite), crash cases around the mark.
- `reins-tools` (WIN-TOOLS, the part that can be tested on Linux): aliases of `.git` refused on every platform;
  name folding detected per workspace (`name_collision`); the Windows rules for names
  (`windows_name`), verbatim paths, program lookup (`.exe`, `.com`; batch files refused), the environment
  baseline, directory flushes, rename retries, read-only removal, modes from the manifests (`modes.json`) and
  links refused (`links_unsupported`), tested on Linux as pure functions or through a hidden test seam. In
  phase 1 a command's children were not killed with it on Windows; phase 3 ends them through job objects.
- `reins-sqlite`: `Durability::Full` also sets `fullfsync` and `checkpoint_fullfsync`, so commits and
  checkpoints flush with `F_FULLFSYNC` on macOS (MACOS); test `durability_full_sets_fullfsync`.
- Platforms (WIN-BUILD, MACOS): `ci/cross-check.sh` builds and links every crate and test binary for
  `x86_64-pc-windows-gnu` and runs clippy for it, type-checks `x86_64-apple-darwin` (with the shim headers in
  `ci/macos-check/include`) and runs `go vet` with `GOOS=windows` and `GOOS=darwin`. Tests that need `python3`
  or POSIX are ignored on Windows (87 of them), and `tests/platform_gates.rs` fails when a new one is not.

#### Bindings, 1.4 phase 1

- Go: the worker SDK, package `github.com/aryehlev/reins/bindings/go/worker` (H5): `Serve` (a worker on a
  pipe, with standard output protected from handlers, a grace period and `ErrHandlersRunning`) and `ServeHTTP`
  (a remote worker; its token from `Token`, `TokenFile`, `REINS_TOKEN_FILE` or `REINS_TOKEN`, which is removed
  from the environment). Test workers under `worker/internal/testworkers` (`{gobin}` of the conformance
  scenarios).
- Go: `CapDeadline`, `DecideCall.DeadlineMS` and `DecideCall.Deadline` (a served controller's context ends at
  the deadline); `CapDurableLeases`, announced by the remote worker, which resends a reply and retries a renewal
  or a delta after a transport failure (50 ms doubling to 1 s) until the lease would expire; the script journal
  of section 6.8 (`WithJournalLimit`, `JournalLimit`, `DefaultJournalLimit`, `MinJournalLimit`,
  `MaxJournalLimit`, `ScriptErrorReason` and the reasons) and `ScriptContext.InputWith(prompt, schema)`, checked
  by `script_fixtures_test.go`.
- Python: `Capability.DEADLINE` (offered by default) and `DecideCall.deadline_ms`, `deadline`, `remaining()`;
  `durable_leases` announced by `serve_http` and `connect_http(worker=)`, with the same resends; the script
  journal of section 6.8 (`MIN_JOURNAL_LIMIT`, `MAX_JOURNAL_LIMIT`, `ScriptErrorReason`, `action_digest`,
  `journal_size`) and `ScriptContext.input(prompt, schema)`, checked by `tests/test_script_fixtures.py`.
- TypeScript: `Capability.Deadline` (offered by default) and `DecideCall.deadlineMs`, `deadline`;
  `durable_leases` announced by the remote worker of `serveHTTP` and of `Client.connectHTTP`, with the same
  resends; the script journal of section 6.8 (`MIN_JOURNAL_LIMIT`, `MAX_JOURNAL_LIMIT`, `ScriptErrorReason`, `scriptErrorReason`,
  `actionDigest`, `journalSize`) and `ctx.input(prompt, schema)`, checked by `test/script-fixtures.test.ts`.
- Go, Python, TypeScript: a remote worker keeps at most 64 deltas of at most 1 MiB together waiting per lease
  while the runtime does not take them (the oldest are dropped and logged; a reply is never dropped).
- `examples/port`: `audit_test.go` checks the audit of protocol section 10.3 on the event log alone (P5); the
  exit tests no longer open the store.

#### Bindings, 1.4 phase 2

- Verified-diff appliers that play every fixture of `protocol/fixtures/vdiff` with its outcome (P3): Go
  `ParseVerifiedDiff`, `(*VerifiedDiff).Check`, `ApplyTo` and `(*Run).VerifiedDiff`; Python
  `reins.vdiff.parse_verified_diff`, `VerifiedDiff.check`, `apply_to` and `verified_diff` on the clients and
  `Run`; TypeScript `parseVerifiedDiff`, `VerifiedDiff.check`, `applyTo` and `verifiedDiff` on the client and
  `Run`. They refuse aliases of `.git`, a NUL in a link target, a file over 1 GiB (`too_large`) and, with the
  Windows rules, links and names Windows cannot hold, and check the directories above a path again before each
  write. `examples/port/harness/apply.go` is deleted: the port applies the run's diff with the Go binding.
- Policies served by workers (H1): Go `WorkerPolicy(worker, name)`, `worker.Options.Policies` and
  `HTTPOptions.Policies`; Python `reins.worker_policy`, `policies=` of `reins.worker.serve`, `serve_http` and
  `connect_http`; TypeScript `workerPolicy`, `policies` of `serve`, `serveHTTP` and `Client.connectHTTP`. A
  worker lists `policies` only when the runtime offers it, and a remote worker announces twice (without and
  then with `provides.policies`). The default hello offers `worker_policies`. End-to-end tests against the
  runtime over both transports: Go `worker/policies_runtime_test.go`, Python
  `tests/test_worker_policies_runtime.py`, TypeScript `test/worker-policies-runtime.test.ts`.
- Python `PolicyQuery.deadline`, `cancelled` and `remaining()`; TypeScript `PolicyQuery.deadline`.
- The name of the tool `workspace.discard`: Go `tools.Discard`, Python `reins.tools.DISCARD`, TypeScript
  `tools.DISCARD`. The trial helpers do not discard their forks yet.

#### Bindings, 1.4 phase 3

- Child runs in the script controllers (sections 6.8.9 and 10.11): Go `ScriptContext.Spawn` and `Join`
  (`SpawnedChild`, `ChildResult`; `CapChildren` is in `ScriptCapabilities`), Python `ctx.spawn` and `ctx.join`,
  TypeScript `ctx.spawn` and `ctx.join`, journaled and replayed like the other actions; a child that is not a
  child specification is `bad_arguments`. A `ChildSpec` keeps an empty list of grants apart from an absent one
  (an empty `grants` means none, section 6.4), in the three bindings. The fixture runners play the 26 journal conversations and 18 digest cases.
  End-to-end tests against the runtime over a pipe and over HTTP, including a runtime killed while the parent
  waits in its join and a new process resuming the tree: Go `children_test.go`, Python
  `tests/test_children_runtime.py`, TypeScript `test/children.test.ts`.
- The input loop of MCP tools (section 6.8.8): Go `MCPCall` and `MCPCallWithRounds`, Python `mcp_call`,
  TypeScript `mcpCall`, tested against the runtime's MCP wiring with the offline fixture server of
  `adapters/mcp` (an elicitation answered as an input, a sampling request served by a host model, both through
  the companion tool).
- Go: `ScriptController.WithBlockedLimit` and `BlockedLimit` (`DefaultBlockedLimit` 1 s, clamped into
  `MinBlockedLimit` 10 ms to `MaxBlockedLimit` 10 min, 0 turns it off): a script blocked on something other than
  its context fails its decide call with `internal` and `data.reason` `awaited_outside`
  (`ScriptAwaitedOutside`), a heuristic over goroutine dumps (G7).
- The runtime flag `--isolation-claims`: Python `isolation_claims=` of `aio.runtime_args`, `aio.connect` and
  `reins.Client`; TypeScript `isolationClaims` of `RuntimeFlags` and `runtimeArgs` (Go passes `Options.Args`
  through).
- The worker SDK READMEs say that a worker with one tool that declares `sandbox` runs in the sandbox as a whole,
  without network for any of its tools.

#### Bindings, 1.4 phase 4

- The schema copies of the Go, Python and TypeScript bindings are the schemas of phase 4.
- Go (`github.com/aryehlev/reins/bindings/go`): `CapRunInfo`, `CapProvide`, `CapArtifacts`; `RunInfo` (`Tool`,
  `HasTool`, `ToolNames`, `Features`, `Supports`, `VerifyRequire`, `DecodeOptions`) in `DecideCall.RunInfo`;
  `Client.Provide` and `Client.Update` (over HTTP a new announcement), `Client.ControllerCapabilities`,
  `ProvidedController`, `ProvidedModel`, `FeatureDeclarer`; `Options.ContextBuilders` and `Options.Observers`
  (`ContextBuilder`, `Observer`) on hosts and in the worker SDK (`worker.Options`); `ArtifactsFrom(ctx)` (`Put`,
  `PutArtifact`, `Read`, `ReadAll`) for tools over pipes and leases; `ChatRequest.Structured`,
  `ChatOutput.Structured`, image and document blocks and `MediaSource`; the script helpers
  `ScriptContext.RunInfo`, `Tools`, `VerifyRequire`, `Features`, `Structured`/`StructuredInto`, `Ask`/`AskInto`
  and `Trial` (`Tool`, `Success`, `Discard`, `Close`; `Close` discards the fork when `run_info` lists
  `workspace.discard` and the trial was neither selected nor discarded by the script); `reins.RetryAfter` and
  `reins.IsRunOwned`. `internal/httpruntime` starts a runtime it owns with `--stdio` on Windows and stops it by
  closing that input, SIGTERM elsewhere; `worker.ServeHTTP` stops on `os.Interrupt` and SIGTERM. The HTTP client
  routes runs to controllers added with `Update`, also when it was connected with nothing to serve. A test worker
  `worker/internal/testworkers/extensions` serves the conformance scenarios.
- Python (`reins`): `Capability.RUN_INFO`, `PROVIDE`, `ARTIFACTS`; `RunInfo` and `RoleFeatures` (`call.run_info`);
  `provide`, `provision`, `provision_for`, `can_serve`, `serve` and `deferred=`; `controller_capabilities(name)`;
  `context_builders=` and `observers=` on hosts and in the worker SDK; `call.artifacts` for tools over pipes and
  leases; `ChatRequest.structured`, `ChatOutput.structured`, image and document blocks and `MediaSource`;
  `ctx.structured`; trials discard their forks at the end of their block when `run_info` lists
  `workspace.discard`; `reins.retry_after` and `reins.is_run_owned`; on Windows SIGBREAK is
  handled, and the worker SDK checks that its standard output handle is not shared and warns when it is.
- TypeScript (`reins`): `Capability.RunInfo`, `PROVIDE`, `ARTIFACTS`; `RunInfo` (`call.runInfo`) and its helpers
  (`runInfoTool`, `runInfoHasTool`, `runInfoToolNames`, `runInfoFeatures`, `runInfoSupports`,
  `runInfoVerifyRequire`); `provide`, `provision`, `provisionFor`, `canServe`, `serve` and `deferred`;
  `controllerCapabilities(name)`; `contextBuilders` and `observers` on hosts and in the worker SDK; `call.artifacts`;
  structured output, media blocks and `MediaSource`; `ctx.structured`; trials discard their forks when they are
  disposed (`Symbol.asyncDispose`) and `run_info` lists `workspace.discard`; `retryAfterMs` and `isRunOwned`;
  on Windows SIGBREAK is handled and children start with standard output sent to standard error (`childStdio`).
- The three bindings' ask and trial helpers write the same requests, pinned by `journal/echo-trial-ask.jsonl`; each
  binding's tests play `echo-structured.jsonl`; end-to-end tests run every phase-4 feature against the real runtime
  over pipes and over HTTP (Go `phase4_test.go`, Python `tests/test_extensions_runtime.py`, TypeScript
  `test/extensions-runtime.test.ts`).
- `examples/port`: the parity worker reads its baseline by reference when `artifacts` is negotiated
  (`TestParityWorkerBaselineByReference`), and waits `retry_after_ms` before resuming a run another process owns.

#### Conformance, 1.4 phase 1

- Scenarios `controller-decide-deadline`, `controller-decide-no-deadline`, `http-start-denied-settings`,
  `payloads-nesting`, `workers-remote-durable-lease`, `workers-go-workers` and `workers-remote-go`; a run
  that calls the crashing tool `text.crash` in `workers-tool-workers` and `workers-remote-tools`.
- The scenario format gains `worker_packages` `go`, the placeholder `{gobin}`, the capability `deadline`, the
  reply member `hold` and the step `release`. All four runners play them; the results and `MATRIX.md` are
  regenerated: 57 scenarios, and every runner passes every one that applies to its transports (90 plays passed
  and 24 not applicable of 114 each).
- `workers-remote-durable-lease` uses a lease of 2 s (was 0.5 s), so a slow restart cannot outlast it; the
  description of `controller-decide-no-deadline` no longer claims to exercise a resent request.


#### Conformance, 1.4 phase 2

- Scenarios `workspaces-discard-fork` (a discarded fork is `not_found`, a `finish` whose candidate it is is
  rejected by the gate, the default workspace cannot be discarded), `recovery-kill-takeover` (the default lease, and `resume` within 3 s after a kill),
  `http-run-scope` (a principal restricted to its own runs), `permissions-worker-policy` (a policy served by
  a remote worker), and `permissions-host-policy-cancelled` with its HTTP variant
  `permissions-worker-policy-cancelled` (a policy query is cancelled with its run). All four runners play
  them; the results and `MATRIX.md` are regenerated: 63 scenarios, and every runner passes every one that
  applies to its transports (98 plays passed and 28 not applicable of 126 each).
- The scenario format gains the principal `tenant` (`conformance-tenant`, a host principal with `runs` `own`)
  and the policy rule `block`; a policy can be played over HTTP when a remote worker serves it (kind `worker`,
  worker capability `policies`), while a scenario whose policy is of kind `host` still declares
  `not_applicable.http`, because the runtime refuses that kind over HTTP (section 11.4).

#### Conformance, 1.4 phase 3

- The category `children` (`scenario.schema.json`, `tools/matrix.py`, `README.md`) and its nine scenarios:
  `children-spawn-join` (negotiation, a waiting child, inputs resolved under child run IDs, the exact logs of
  parent and child), `children-concurrency` (`max_concurrency` 2 of three children, the join in spawn order),
  `children-child-approval` (a child's deferred patch, the parent `running` with an empty `pending`, the child's
  base revision equal to the parent's), `children-cancel-cascade`, `children-conflict` (two children's diffs
  applied through `diff_ref`, the second refused with `stale_revision`), `children-validation`
  (`grant_not_held`, `duplicate_key`, `not_a_child`, `fan_out`, `unknown_controller`),
  `children-not-negotiated`, `children-recovery-kill-during-join` and `children-join-failed-cancelled` (a
  failed and a cancelled child are results of the join). Also `permissions-isolation-not-contained` (with
  `--isolation-claims refuse`, a host tool that declares `process` is disabled with `not_contained`). The
  scenario format is otherwise unchanged; the README says how child runs reach the host. All four runners play
  them; the results and `MATRIX.md` are regenerated: 73 scenarios, and every runner passes every one that applies
  to its transports (115 plays passed and 25 not applicable of 140 each, and the 3 `raw` scenarios).
- `children-conflict` (revised at the close of phase 3) defers `workspace.apply_patch`, resolves both children's
  approvals and the merge's, checks that the merge's approval carries the child's `patch_ref` and its paths, and
  that the second merge is refused with `stale_revision` before any approval is asked for it (spec 4.3, 6.2, 10.4,
  10.10, 10.11).

#### Conformance, 1.4 phase 4

- Seventeen scenarios: `host-extensions-run-info`, `host-extensions-run-info-not-negotiated`,
  `host-extensions-controller-capabilities`, `host-extensions-provide`, `host-extensions-provide-not-negotiated`,
  `host-extensions-context-builder`, `host-extensions-observer`, `host-extensions-put-artifact`,
  `host-extensions-structured-model` and `host-extensions-image-content` (category `host-extensions`), and
  `workers-run-info`, `workers-controller-capabilities`, `workers-update`, `workers-context-builder`,
  `workers-artifacts`, `workers-structured-model` and `workers-image-content` (category `workers`). The worker
  scenarios run one extensions test worker per worker SDK, whose contract `README.md` gives ("The extensions test
  worker").
- The scenario format (`scenario.schema.json`, `README.md`): the capabilities `run_info`, `provide` and
  `artifacts`; host members `context_builders`, `observers` and `deferred`, a controller's `capabilities`, a
  model's `features` and a tool's `puts`; the step `provide`; the kinds `context_builder` and `observer` of
  `calls`, whose records of an observer keep its `events`; the provide that follows `hello`. `tools/matrix.py`
  counts the new capabilities, the host operations `provide` and `put_artifact` and the served context builders
  and observers. All four runners play them; the results and `MATRIX.md` are regenerated: 90 scenarios, and
  every runner passes every one that applies to its transports (136 plays passed and 38 not applicable of 174
  each, and the 3 `raw` scenarios). The Rust runner gains two mutants (a relay that forgets `run_info`, and one
  that shows an observer a tool call's `args`), both caught.

#### Protocol, revision 1.3 (`protocol/`)

- The HTTP binding of section 11 completed and published as [`protocol/openapi.yaml`](protocol/openapi.yaml):
  principals and bearer tokens, the order in which a request is examined, path encoding (a path parameter made
  only of dots is percent-encoded completely), media types, the body of every host operation, long polls,
  server-sent events with `Last-Event-ID`, limits and `Retry-After`, and what an answer outside the protocol
  means. HTTP fixtures under `protocol/fixtures/http/` (manifest member `http`); `tools/validate.py` checks
  `openapi.yaml`, the status table and every HTTP fixture.
- Remote workers (section 11.6): announcements, lease queues, lease states, renewal, expiry, cancellation,
  duplicate and late replies, worker and runtime restarts; the host capability `remote_workers` (the first of
  the new kind *host*, section 3.3) and the optional `kind` (`process` or `remote`) of a `workers` entry
  (section 9).
- New schema definitions `LeaseId`, `ErrorBody`, `Empty`, `WorkerAnnouncement`, `LeaseParams`, `Lease`,
  `LeaseRenewal`, `ResolveResponse`, `SignalBody`, `ResolveBody` and `CancelBody`, and new `data` members of
  `invalid_message`, `lease_expired` and `unauthorized`, each with valid and invalid fixtures.
- The optional member `path_args` of `ToolSpec` (section 5.2): JSON Pointers into a call's arguments that name
  the paths it touches, so that `paths` policy rules and approvals apply to tools the runtime does not know.
  Fixture `valid/common/ToolSpec/path-args.json` and five invalid `path-args-*` fixtures.
- Clarifications from implementing a controller and tools in a language without a binding (findings F1 to F9
  of [`examples/raw/README.md`](examples/raw/README.md#findings)): a call ID is unique within a run only, and a
  leased `invoke` carries the bare call ID (sections 7.3, 8.12, 11.6); the deltas of a model call whose `args`
  are a `ChatRequest` are `ChatDelta`s (7.4); a model adapter may use `x_` codes (4.4); a tool call without the
  handle or grant it needs fails with `tool_failed` and `data.missing` (4.3, 7.6); a worker answers `not_found`
  with `data.controller` for a controller it does not provide (4.3, 13); `unsubscribe` of a subscription that
  already ended succeeds (8.5); a host that re-reads events skips requests that are no longer pending (8.7);
  which model providers are built in is implementation-defined (9); how a remote worker treats every answer
  (11.6); a worker decodes UTF-8 itself (13).
- Clarifications from the review of step 7: the `data.path` of a configuration's `validation_failed` starts at
  `/config` (4.3); in mixed mode a run started over HTTP uses no extension of the pipe host, and an HTTP
  operation cannot recover a run whose controller is the pipe host's (11.4); the remote-worker steps take no
  query parameter (11.3); a `delta` or reply body shaped as a request fails with `unsupported_op` and has no
  effect (11.6); `Retry-After` goes with a 204 `lease` answer only (11.6); a message or body nested exactly 128
  levels deep is accepted, and a deeper one fails at step 7 with `invalid_message` and the `data.path` of the
  value, the connection kept (11.7, 12 rule 8). New fixtures `http/lease/query-parameter.json` and
  `http/reply/request-shaped.json`; `tools/validate.py` also checks that every Media Type Object of
  `openapi.yaml` has only the fields OpenAPI 3.1 allows.

#### Rust crates

- `reins-protocol`: types for the HTTP binding and remote workers (`http` module: routes, path encoding and
  decoding, query parameters, status mapping; announcements, leases and renewals; the new host bodies),
  `ToolSpec::path_args` (reading a `ToolSpec` refuses a pointer that does not name a member, as the schema does)
  and `ToolSpec::paths_in`.
- `reins-runtime`: the HTTP endpoint of section 11 (`--http ADDR`, `--http-address-file`, the `http` settings):
  loopback only, bearer-token principals whose tokens come from files or allowlisted variables, every host
  operation sharing the pipe's code path, long polls and server-sent events, the limits of section 11.7,
  graceful shutdown; remote workers that announce themselves and lease decides, tool calls and model calls,
  with expiry, renewal, cancellation and deadlines, and no environment from the runtime. It can serve HTTP
  alone or next to the pipe.
- `reins-runtime`: the setting `http.limits.write_stall_ms` (positive, default 10000): a connection whose writes
  take no bytes for that long is closed, so a client that stops reading cannot keep a connection (hardening H1).
- `reins-protocol`: `codec::MAX_NESTING_DEPTH` (128), the nesting every message and body may have; the codec
  checks it itself instead of relying on serde_json's recursion limit (127).
- `reins-tools`: `Executor::start` starts a program that stays, such as a server that is spoken to over its standard
  streams, with the environment, launcher, limits and isolation of every other command. The `Process` it returns gives
  the pipes, sees the program exit, and stops it: end of input, then `SIGTERM`, then a kill of everything it started.
- `reins-tools`: `Executor::find_program` (which file a command would start), `Executor::parent_var` (a variable of the
  parent environment) and `launch::terminate_program` (`SIGTERM` for a program, but not for its launcher).
- `reins-lsp` (new, `adapters/lsp`): four tools that ask language servers. `code.definition`, `code.references`,
  `code.symbols` and `code.diagnostics` answer about the files of the workspace as they are, also right after a patch,
  and say when an answer may be incomplete. A symbol can be asked about by any name that an import gives it. `also_in`
  lists the lines that have one of its names although the server finds no use there. There are presets for
  `rust-analyzer`, `gopls`, `pyright` and `typescript-language-server`, and any other server can be configured. The
  servers are not installed for you. The tools need the grants `fs.read` and `exec`, because a server runs code of the
  project ([`docs/reference/lsp.md`](docs/reference/lsp.md)). In the crate `reins` it is the module `lsp`, behind the
  feature `lsp`.
- `reins-runtime`: the settings `lsp.servers` and `lsp.*`. With a server, runs may name the `code.*` tools. Without one,
  `start` refuses them and names the setting `lsp.servers`.
- `reins-coding`: the repair loop offers the `code.*` tools by default when the run has them, and tells the model what
  they are for. The reviewer offers them only when it is configured to (`tools`, and `allow_effects` with `exec`).

#### Bindings

- Go: `ConnectHTTP` (a `*Client` over HTTP with every host operation, event streams over server-sent events or
  long polls, typed errors), and handlers served over HTTP as a remote worker through `HTTPOptions.Worker`;
  `ToolSpec.PathArgs`. (Go had no worker SDK in step 7; step 8 adds the package `worker`, above.)
- Python: `reins.aio.connect_http` and `reins.Client.connect_http`, `reins.worker.serve_http` (a remote worker
  over leases), and `path_args` of `reins.ToolSpec` and `@reins.tool`.
- TypeScript: `Client.connectHTTP`, `serveHTTP` of `reins/worker` (a remote worker over leases), and
  `path_args` of `ToolSpec`.
- Go, Python and TypeScript: names for the `code.*` tools (`tools.CodeDefinition` in Go, `CODE_DEFINITION` in the other
  two, and so on). No set such as `ReadOnly` holds them, because they exist only when the runtime has a language
  server.

#### Conformance, examples, documents

- Conformance over HTTP: the `http` column of [`conformance/MATRIX.md`](conformance/MATRIX.md); every runner
  runs each scenario over its own transport and over HTTP, or records it as not applicable there with the
  scenario's reason. New scenarios `http-auth`, `http-status-codes`, `http-subscribe-resume`,
  `workers-remote-tools`, `resolve-modified-file` (an approval invalidated by a file changed meanwhile) and
  `permissions-static-allows`, `-defers`, `-denies-writes`, `-grants` (the decisions of the host-policy
  scenarios with static policies, which also run over HTTP): 50 scenarios.
- [`examples/raw/`](examples/raw): a controller, tools and a model in Ruby, which has no binding, written from
  the specification alone, over a pipe and as remote workers over HTTP, and a host in POSIX `sh` with `curl`
  and `jq`; the exit test of weeks 9 to 12 (`cd examples && python3 -m pytest raw -q`).
- [`docs/release-tests.md`](docs/release-tests.md): every release test of the plan mapped to the tests that
  cover it in each package and transport, with the gaps and their reasons, and where the exit test of weeks 9
  to 12 is proven. New tests for the holes it found: a host program and the runtime binary run without a
  terminal, input or environment (Rust, Go, Python, TypeScript); a version mismatch over HTTP is a protocol
  error with its data (Go, Python, TypeScript); a cancelled model stream stops on its pipe (`examples/raw`).
- [`examples/learner/`](examples/learner/README.md): a harness that improves itself. It repairs projects, is measured on
  them, and then changes its own source; host tools measure each change and decide which version is kept. The rules of
  the search come from recent papers, which its README names. It runs offline with a scripted model
  (`bindings/python/tests/test_learner.py`), and has not been tried with a live one.
- The quick start of the root README also in Rust (`examples/quickstart/main.rs`), Go
  (`bindings/go/examples/quickstart`) and TypeScript (`bindings/typescript/examples/quickstart.ts`).
- [`docs/reference/`](docs/reference): a reference page for each package and binding.
- `bench/` and [`docs/benchmarks.md`](docs/benchmarks.md): the `reins-bench` binary (not published) and
  scripts for the Go, Python and TypeScript bindings, measuring decision latency, time to first model output,
  cancellation delay, memory per session, usage accounting and verified task success with deterministic
  fixtures only; `bench/run.sh` runs them all.
- CI: the job `language-servers` tests `reins-lsp` with the real language servers, in fixed versions, on Linux. `gopls`
  is tested in two versions. `clangd` is one of the servers, for those without a preset, in the version of the image.

### Changed

- Conformance: a scenario can set the lease of remote workers (`runtime.http_lease_ms`, at least 10000). Only the four
  that wait for a renewal or for a lease to end do.
- Go: `ModelTarget` has unexported fields, so a literal without field names no longer compiles. Write
  `ModelTarget{Provider: ..., Model: ...}`.
- Python: `extra` of `ModelTarget` and `ModelBinding` is keyword-only.
- `reins-runtime` refuses settings that can never match, and names the member: an entry of `tools.exec` without a
  program, a name in `workers.allow_env_from` that cannot be a variable, and an origin in `http.cors.origins` that is
  not written as a browser sends it (lower case, no default port, no path).
- `reins-tools`: the git tools fail with `tool_failed` when the workspace is outside of the work tree of its
  repository, for example inside of `.git`.
- `reins-tools`: on Linux, a command without a launcher that is killed takes along the children that left its process
  group.
- `reins-mcp`, **breaking**: `Launcher` has the new members `terminate` and `end_descendants`, and no `==` any more.
  With the launcher of `reins-tools`, a server on Linux now has its `stop_ms` after `SIGTERM`, and what it started in a
  session of its own ends with it.
- `reins-runtime`: a worker whose runtime is dropped takes along the processes that it started in a session of their own.
- `reins-mcp`: a server started without a launcher that closes its input has up to 500 ms to exit by itself before it
  is killed. (`reins-runtime` starts servers through its launcher, which holds their input open.)
- Go, Python and TypeScript: an `Agent` refuses a shared client that serves something else under a name the agent
  needs (`validation_failed`). The name alone decided, and the second agent's runs silently got the first agent's
  controller, tool, model or policy. Make it once for all agents, or name each differently. Go cannot compare
  functions: two closures of one function literal still count as the same.
- Protocol section 7.9 said that fallback bindings retry when a context builder fails. They do not: a fallback replaces
  a provider that failed (section 7.7), as the engine has always done.
- **READMEs for newcomers.** The READMEs of the packages and bindings are short guides now, with examples that the tests
  run or compile. Every setting, limit and error they used to list is in `docs/reference/`. `tests/readmes.rs` checks
  that every link of every page leads somewhere.
- Tests: ten tests of host-served controllers, tools, models and policies, lost when 1.4 phase 4 rewrote
  `runtime/tests/served.rs`, are back as `runtime/tests/host_served.rs`; they pass unchanged. `tests/release_page.rs`
  checks that every test `docs/release-tests.md` and `docs/missing-primitives.md` name exists. The runtime's sandbox
  tests fail instead of skipping under `REINS_REQUIRE_SANDBOX=1`, and CI runs them so.
- **Tests on Windows and macOS.** `.github/workflows/ci.yml` runs the tests of every crate and binding on Linux,
  Windows and macOS, the Linux sandbox tests, the Go race detector, the oldest supported Python and the minimum Rust
  versions. It uses no secret, calls no model provider and publishes nothing.
- Go worker SDK, Windows: `Serve` no longer calls `SetStdHandle`. `os.Stdout` and `syscall.Stdout` still go to
  standard error, so Go code and child processes cannot write into the protocol; C code linked into a worker can.
  No package of this repository makes a foreign call of its own any more.
- `examples/port` runs on Windows and macOS too: its worker ends a command with its process tree where there are no
  process groups, and passes on the variables the toolchains need on Windows.
- Python and TypeScript packages: the READMEs link to the repository with absolute links, which also work on the
  package pages.
- Rust crates: `homepage` is gone from the manifests, because it repeated `repository`.
- Rust crates, 1.4 phase 4: `reins_core::DecideCall` is `#[non_exhaustive]`; code outside `reins-core` builds one
  with `DecideCall::new`. `ToolCall`, `ChatRequest`, `ChatOutput`, `DecideRequest`, `WorkerProvides` and
  `reins_core::context::ContextRequest` (`deadline_ms`) have new members, and the content of a tool result is text
  or a list of `ToolResultPart` (`ToolResultContent`). `reins_mcp::McpOptions::artifacts` and
  `with_artifacts` are deprecated: a large result goes through the call's artifacts handle. The runtime offers
  `run_info` to every peer and lists the host capabilities `provide` and `artifacts` and the worker capabilities
  `provide` and `artifacts` in its `hello`; a peer that does not list them sees no difference.
- Rust crates, 1.4 phase 3: `reins_tools::Executor::available()` lists `sandbox` only when the executor has a
  launcher (`ExecConfig::launcher`) and the sandbox works on this machine; before, it listed it wherever
  `unshare` worked, though nothing contained the command. `reins-mcp` declares `rust-version` 1.88 (was 1.85),
  because its default feature `http` links `reins-models`. The runtime starts its workers through the resident
  launcher of `reins-tools` (`reins_tools::launch`), which replaces its own worker launcher, and a process
  worker whose tools declare `sandbox` now runs in the sandbox (the borderline reading of 1.4 named above).
  `DirWorkspaces` refuses a workspace kind it does not provide with `isolation_unavailable` and `data.reason`
  `workspace`.
- Protocol 1.4, phase 1, `reins-core`: the call of a tool that is not idempotent and that fails with
  `unknown_outcome` is now reconciled during the call. For a tool linked into the engine that does not restrict
  its own errors, the call used to fail with `tool_failed` and `data.cause`; now `applied` completes it,
  `not_applied` gives a retryable `tool_failed`, and `unknown` (the default) gives `unknown_outcome` with
  `data.effect` and `data.cause`. For a tool of a worker, a remote worker, the host or an MCP server the code is
  still `unknown_outcome`, now after an `effect.reconciled` event (`protocol/VERSIONING.md` says why this is not
  breaking).
- `reins-runtime`: the fixed 15 MiB bound on a `finish` output is replaced by the engine's
  `results.result_bytes` (16 MiB less 64 KiB by default), measured on the run's result, and failures are
  bounded too; the run fails with `controller_failed`, `data.reason` `result_too_large`, `limit`, `bound` and
  `size` (before: `data.cause` `internal` and no reason).
- Go, Python, TypeScript: the capabilities offered by default include `deadline`, and a remote worker
  announces `durable_leases`.
- Protocol 1.4, phase 2: the description and error message of the HTTP fixture
  `http/announce/provides-policies.json` say that `provides.policies` needs the worker capability `policies`
  (the status, code and `data` are unchanged); the `not_applicable.http` reasons of the five scenarios whose host
  serves a policy of kind `host` say that the runtime refuses that kind over HTTP and point to
  `permissions-worker-policy`. `adapters/tools/tests/vdiff_fixtures.rs` tolerates no deviation from a fixture
  any more.
- Rust crates, 1.4 phase 2: `reins-coding`, `reins-bench` and the facade `reins` declare `rust-version` 1.89
  (was 1.88), because they depend on `reins-tools`, which needs 1.89. `reins-models` stays at 1.88; `reins-protocol`,
  `reins-core` and `reins-mcp` stay at 1.85.
- Protocol 1.4, phase 2: the reasons of the invalid fixtures
  `invalid/adapter/WorkerHelloReply/provides-policies.json` and
  `invalid/adapter/WorkerAnnouncement/provides-policies.json` now name the missing worker capability
  `policies`; the fixtures themselves are unchanged and stay invalid. The descriptions of `CapabilityName`, and
  of `resume`, `announce`, the host operations and `not_found` in `openapi.yaml`, change.
- Protocol 1.4, phase 1: the invalid fixture `invalid/controller/DecideRequest/extra-member.json`, whose extra
  member was `deadline_ms`, is replaced by `unknown-member.json` (`priority`), as `VERSIONING.md` section 4
  requires when a new capability gives meaning to exactly what made a fixture invalid. The descriptions of
  `EffectReconciled`, `DiffRef.files` and `CapabilityName` change.
- `reins-core` `script`: every decide error has `data.reason`; arguments that cannot be described (not an
  object or `null`, a name or workspace that is not valid, an emit name that is not a name) fail the decide
  call with `bad_arguments` instead of reaching the script as an action error; a state that is not a script's
  state, or an unreadable entry, is `bad_journal`; `not_deterministic` names the journal index in
  `data.step`; the journal bound measures the RFC 8785 form of the state (before: its serde form) and applies
  to the state written for a rejected `finish` too.

- Licence: every package is licensed under the Apache License, Version 2.0 (SPDX `Apache-2.0`). The manifests
  declared `MIT OR Apache-2.0` without any licence text; the text is now `LICENSE` at the root, with a copy in
  every package directory, packed into each crate, the wheel and sdist, the npm package and the Go module.
  `tests/licence.rs` checks the copies.
- `reins-runtime`: the `id` of a leased `invoke` is the bare call ID (`call_<n>`, the `call` of the run's
  events), as on a worker pipe, instead of `<run>/<call>`; two runs' leases may carry the same `id`, and the
  lease tells them apart. The bindings key a leased request by its lease.
- `reins-runtime`: the deltas of a model served by a worker, a remote worker or the host, in a call whose
  `args` are a `ChatRequest`, are validated as `ChatDelta`s; one that is not is dropped and logged instead of
  reaching the event log.
- `reins-runtime`, `reins-core`: a tool with `path_args` (served by a worker, a remote worker or the host) has
  the paths of each call read from its arguments, so `paths` rules match it, its approvals carry the paths and
  are bound to their hashes, and a path outside the workspace fails with `validation_failed` before policy is
  asked.
- `reins-core`: `Tool::paths` defaults to `ToolSpec::paths_in` of the call's arguments.
- The `not_applicable.http` reasons of the host-policy conformance scenarios name the static-policy scenarios
  that cover the same decisions over HTTP.
- `reins-runtime`: no HTTP answer is larger than a message (16 MiB): a larger one is replaced by 500 `internal`,
  as the pipe does with a reply too large for a line (H2); a request whose `Lease` would be larger fails with
  `internal` before it is queued instead of being leased (H3).
- `reins-runtime`: a `finish` whose output is more than 15 MiB of JSON fails the run at the decision
  (`controller_failed`, cause `internal`), so that the run's final event and its `result` still fit in a message.
- `reins-runtime`, `reins-core`: the `data.path` of a refused configuration member (controller options, a worker
  or MCP server entry, the allowlist) starts at `/config`.
- `reins-runtime`: a message or body nested 128 levels deep is accepted; a deeper request fails with
  `invalid_message` and the path of the value at step 7, and the connection stays open (on the pipe, a deeper
  line without a readable `id` is still a fault). `reins-sqlite` reads stored JSON up to 160 levels deep.
- `reins-runtime`: diagnostics are always one line: control and bidirectional characters in a name that a
  peer chose (a remote worker's name, a lease) are escaped.
- `reins-runtime`: `RuntimeOptions::with_http_listener` refuses a listener that is not on a loopback address, as
  `--http` does.
- Go, Python, TypeScript, Ruby (`examples/raw`): a lease is renewed at most every 100 ms whatever
  `expires_in_ms` the runtime answers, and a renewal (in Go, Python and TypeScript) takes no longer than the
  lease has left, at least a second, instead of the request timeout; a request refused with `too_many_requests`
  and a `Retry-After` longer than the request timeout is not waited for: the refusal is the answer (Go,
  Python, TypeScript).
- Python `reins.worker.serve_http` and TypeScript `serveHTTP` remove `REINS_TOKEN` from the environment once
  they have read their settings, so that the processes their handlers start do not inherit the token.
- `npm run build` (and so `prepack`) of the TypeScript package removes `dist/` first, so the outputs of deleted
  sources are never packed; the Python sdist leaves out `tests/` (`prune tests`); the `reins-bench` crate
  package holds its sources only (`include`).

### Fixed

- `reins-tools`, on Windows and macOS: when two runs wrote into one new directory at the same moment, one of them could be
  refused with "names an entry spelled differently on this file system", although the names were the same.
- Found by reviews of the READMEs and of the code they describe:
  - `reins-tools`: the git tools showed more than the workspace. In a copy of a directory without a repository they
    used a repository above the state directory. In a workspace that is a subdirectory of its repository, `git.diff`,
    `git.status`, `git.log` and `git.show` showed files and changes outside of it. They keep to the workspace now, with
    paths relative to it, and a revision must name a commit there: `HEAD:x` is refused, use `path`.
  - `reins-tools`: on Linux without a launcher, a child in a session of its own could stay stopped for good when its
    parent ended at the same moment, and processes of another PID namespace could be killed.
  - `reins-tools`: a check with the counts `unittest` took expected failures and unexpected successes for passed tests.
    It reports `expected_failures` now, and an unexpected success is a failed test.
  - `reins-models`: a price lost its long-context price in JSON and through `.price(..)`, so cost and cost budgets were
    too low for long prompts. Its form is `"long_context": {"threshold_tokens", "input", "output"}`.
  - `reins-coding`: the `context` of a task or a review could close its tag in the first message, and text after it read
    as the harness's own. Such tags are escaped now, as in files, check output and diffs.
  - `reins-core`: the `input` of a child run was not checked for nesting. More than 100 levels fail the decision with
    `controller_failed` (`too_deep`) now, as `start` refuses such an input. An error of a context builder whose `data`
    nests too deeply fails the model call with `model_failed` (`too_deep`), as for a model adapter.
  - `reins-runtime`: a context builder withdrawn during a run fails the model call as an unknown one does:
    `validation_failed`, stage `config`, `data.path` `/config/context/builder`. It was `unsupported_capability`.
  - `reins-runtime` stops workers and MCP servers at the same time, at the end of a run and when it shuts down. One limit
    holds for all of a shutdown (6 s with the default settings). It stopped them one after another, so a few that did
    not exit by themselves held the shutdown up for more than 10 s.
  - `reins-runtime`: the refusal of a policy of kind `host` over HTTP also names a policy of kind `worker`, served by a
    remote worker, which works.
  - `reins-mcp`: when a server exits during its start, the error gives its exit status or signal and says where its
    standard error went. It does not quote that text, which may hold secrets.
  - `reins-core` and `reins-tools`: with a policy rule for some `paths`, a patch that is not a valid diff, such as one
    with wrong line counts, was answered with `denied`, or the owner was asked to approve it, because its paths are
    unknown. A model could not learn what was wrong. A tool can refuse such arguments before the policy is asked now
    (`Tool::check`), and `workspace.apply_patch`, `workspace.read` and `workspace.write` do: `validation_failed`.
  - Python: a handler that called `sys.exit()` ended the event loop. A worker then stood still until the deadline of the
    call, and so did the program of a blocking `Client`. The call fails at once now, as after any other exception.
  - Go, Python and TypeScript: an `Agent` did not serve a model that only a fallback names. In Go,
    `ServedModel(name, model).Target()` makes such a fallback.
  - Go, Python and TypeScript: a served controller that declared its capabilities had to list the base ones (`model`,
    `tool`, `finish`, `fail`), which always apply.
  - Go, Python and TypeScript: a served policy did not work with an HTTP client that has a worker name. The run names it
    as the policy of that remote worker now. Without a worker name, the error says that the client needs one and names
    the option; it spoke of the options of the pipe connection.
  - Go, Python and TypeScript: `disposable` and `local` (Go: `Disposable`, `Local`) take a relative directory, against
    the current directory of the program. The runtime refused it.
  - Go: two functions served as models under one name are refused. Two closures of one function literal counted as the
    same model, and the second was silently not served. For several roles, use the value of one `ServedModel` call.
  - Go: `ModelBinding.Target()` dropped the binding's own fallbacks. A fallback has none, so such a run is refused with
    `invalid_message` now, as in Python.
  - The quick start in Python, TypeScript and Rust ended with an error when a completed run had changed nothing.
  - Conformance: a runner that stood still for a second, as on a busy machine, got a call twice over HTTP and failed a
    scenario that counts calls. The runners use the runtime's own lease (30 s) now instead of one of 1 s.
- Go, Python and TypeScript: agents started at the same time on one shared client could start a run before the runtime
  had taken over what the client newly serves, and the run failed with "unknown model provider". One agent now waits
  for the other. In Python and TypeScript, something the runtime had refused also counted as served from then on.
- Found by the first test runs on Windows and macOS machines and by a newer Linux kernel and Rust toolchain in
  CI, each with a test:
  - `reins-tools`: on a Linux machine whose `core_pattern` pipes core dumps to a program (Ubuntu, Fedora), the
    launcher did not turn them off: there the kernel ignores a core size limit of 0 and only a limit of 1 refuses
    the dump. The launcher now sets 1 on Linux, unless it inherits a hard limit of 0 that it may not raise
    (`adapters/tools/tests/launch.rs`).
  - `reins-tools`, Windows: commands did not get `SystemDrive` and `LOCALAPPDATA`. Without the first rustc does not
    find Microsoft's linker, so the built-in `cargo.test` check failed on a correct project; without the second Go
    has no build cache. Both are now in the baseline (`adapters/tools/tests/toolchains.rs`).
  - `reins-tools`, Windows: a disposable workspace of a git repository was a plain copy without its history,
    because `git clone` does not understand the `\\?\` prefix of a canonical path. Paths that go to other programs
    (git, the working directory of a command) are now given in their ordinary form.
  - `reins-runtime` over HTTP: a request body over the limit was answered and the connection closed at once, so
    on Windows (and now and then elsewhere) the client could lose the answer to a connection reset. The runtime
    now reads and drops the rest of a refused request's body for at most 2 s
    (`http_hardening.rs::a_refused_body_is_read_until_the_client_closes`,
    `::a_refused_body_that_was_read_does_not_delay_the_stop`).
  - `reins-core` and `reins-tools`: the workspace of a run could be opened twice at once, and each opening began by
    deleting what the other had built. Asking for the `result` of a child run at the moment it was started could
    therefore fail the child, or put the original files back over its first changes. A child that was never driven
    is now read without opening its workspace
    (`children.rs::nobody_but_its_driver_opens_the_workspace_of_a_waiting_child`), and an opening that puts content
    in place holds a lock, in one process and between several that share the state directory
    (`across_runs.rs::opens_of_one_workspace_at_once_share_its_content`).
  - `reins-core`: a `start` repeated while the first was still at work opened the same extensions and workspace
    again; it now waits and is told `run_exists`
    (`resilience.rs::a_start_repeated_while_the_first_is_at_work_waits_for_its_outcome`). A `resume`, a `signal` or a
    recovery that arrived between the moment a run was stored and the moment it was active could make it active a
    second time in the same engine (`::a_run_being_started_is_not_recovered_by_its_own_engine`).
  - `reins-runtime` over HTTP: when the client closed its connection, the operation it had asked for was dropped
    halfway. A slow `start` then left its workers running without a run. Operations now run to their end, as they
    do over pipes (`http.rs::a_start_whose_client_disconnects_is_finished`).
  - `reins-core`: a lease renewal that waited while its run finished or began to wait for a person could take the
    lease back. Another engine then could not resume the run until that lease ran out
    (`resilience.rs::a_renewal_does_not_take_back_a_lease_that_was_given_up`).
  - `reins-tools`, Linux: the sandbox was not available where a mount lies on top of another one, which is how
    systemd mounts `binfmt_misc`. It remounted both by the same path, which the kernel refuses; `sandbox` was then
    missing from the levels, and a tool that needs it was refused
    (`sandbox.rs::a_mount_on_top_of_another_does_not_stop_the_sandbox`).
  - `reins-runtime`, Linux: a worker with a `sandbox` tool did not start when the runtime had been started in a
    directory below the home directory, where most projects are: the sandbox hides that directory, which the worker
    inherits. It now starts in `/` then (`reins_tools::launch::Sandbox::any_directory`,
    `containment.rs::a_worker_starts_in_the_sandbox_from_a_project_below_the_home_directory`). When the sandbox hides
    the worker's own program, the error now says so instead of only that the worker exited, and a worker that was
    remembered as sandboxed and no longer starts there is asked again
    (`::a_worker_the_sandbox_hides_fails_with_the_reason_and_is_not_remembered`,
    `::a_remembered_worker_that_no_longer_starts_in_the_sandbox_is_asked_again`).
  - `reins-sqlite` and `reins-tools`, Linux and macOS: a lock file was given up by closing it, but a process that is
    being started at that moment shares the open file until it runs its program, and the lock lasted as long. The
    owner of a closed store could seem alive for a moment, so another engine tried again later to take its runs
    over, and garbage collection of workspaces could skip a round. Locks are now released explicitly
    (`owners.rs::a_closed_owner_has_ended_although_a_child_still_has_its_file`,
    `fsutil.rs::a_dropped_lock_is_free_although_a_child_still_has_the_file`).
  - `reins-mcp`: when a server exited while a process it had started held its output open, its calls ended only at
    their deadline: on Windows always, elsewhere when that process had a session of its own. The server's job object
    is now closed at once (Windows), and its output is read for at most 2 s after it exited
    (`adversarial.rs::a_server_that_exits_while_a_child_holds_its_pipes`,
    `::a_server_that_exits_while_a_detached_child_holds_its_pipes`).
  - `reins-runtime` and `reins-mcp`, Windows: a worker or server program named by its path without `.exe` was not
    found. `program.exe` is now tried too.
  - TypeScript, Windows: `findRuntime` did not find `reins-runtime.exe` on `PATH`. TypeScript and Python now also
    accept a path to the runtime without `.exe`.
  - Go, Python, TypeScript: when the runtime died and writing to it failed before its output ended, the error said
    only that the write failed. It now says how the runtime ended, as it did in the other order (Go
    `TestAFailedWriteSaysHowTheRuntimeEnded`, Python `test_a_failed_write_says_how_the_runtime_ended`, TypeScript
    "a failed write says how the runtime ended").
  - `examples/port`, Windows: the parity worker could not start or stop its commands. It now ends a command with
    what it started, and a child that keeps a command's output open no longer holds the worker
    (`TestTheWorkerEndsWhatAProgramLeftBehind`).
  - Python: a plain-function handler that was cancelled before a thread took it was counted as running for ever, so
    `serve` and `serve_http` waited their whole grace and reported an unclean stop
    (`test_a_handler_cancelled_before_its_thread_starts_is_not_counted_as_running`).
  - The script controllers of every language quoted names in messages as Rust's `Debug` does, which depends on the
    toolchain's Unicode version. One rule now holds in all four: printable ASCII as it is, except that `"` and `\`
    get a backslash; NUL, tab, carriage return and line feed as `\0`, `\t`, `\r`, `\n`; everything else as `\u{…}`.
- Found by a review of how runs start, recover and stop, each with a test that fails without the fix. In the engine
  (`reins-core`, `core/tests/activation.rs`):
  - Two engines asked to start the same run could both open its workspace, and the second deleted the first one's
    copy. `start` now claims the run's identifier right before it opens the workspace
    (`WorkspaceProvider::claim`), asks the store again under the claim, and holds it until the run is stored
    (`a_start_that_was_overtaken_leaves_the_run_its_workspace`, `a_start_waits_for_the_one_in_another_engine`).
  - A `start` that failed after it had opened the workspace left it behind for good. It is now released, unless
    the run may have been stored; and a workspace that cannot be opened for a passing reason is a retryable error
    instead of `validation_failed` (`a_failed_start_releases_the_workspace_it_opened`,
    `a_start_with_an_unknown_outcome_keeps_the_workspace`, `a_start_that_may_succeed_later_says_so`). So it is
    when an extension panics: `start` is then `internal`, and no longer panics in its caller.
  - A `start`, `resume` or `recover_all` that the host stopped waiting for left the workers and the workspace open,
    or the lease held. What was opened is now given back; a run whose creation had begun is created and goes on
    (`a_start_nobody_waits_for_gives_back_what_it_opened`, `a_start_nobody_waits_for_finishes_the_creation_it_began`,
    `a_resume_nobody_waits_for_gives_the_run_back`).
  - One run at a time was made active, so one that was slow to open held up every other recovery and every child.
    Children are now opened each on their own, and up to eight runs are recovered at a time
    (`a_child_that_is_slow_to_open_holds_up_nobody`, `a_run_that_is_slow_to_open_holds_up_no_other_recovery`). A
    child that could not be opened for a passing reason was failed; it is now tried again
    (`a_child_that_cannot_be_opened_for_a_moment_is_tried_again`), with pauses in which others are opened, and
    after those that did not fail (`a_child_that_keeps_failing_does_not_keep_the_others_waiting`,
    `children_that_are_slow_to_fail_rest_like_any_and_let_others_pass`,
    `a_child_that_can_be_opened_has_its_turn_among_the_failing_ones_of_another_parent`), unless these came more than
    a minute later (`a_child_that_failed_once_has_its_turn_in_a_busy_engine`,
    `a_free_place_is_not_kept_for_a_child_that_is_gone`).
  - The lease of a run was not renewed while its workers and workspaces were opened, so another engine could take
    the run over meanwhile and both would drive it. It is now renewed, and confirmed before the run is driven or
    failed and before a tool call forks a workspace (`the_lease_is_renewed_while_the_run_is_opened`,
    `a_child_lost_while_it_was_opened_is_left_to_its_new_owner`, `an_engine_that_lost_its_run_makes_no_fork`). A
    workspace that processes share asks again after the snapshot of a fork, right before it replaces what it finds
    (`Workspace::fork_confirmed`; `an_engine_that_is_stopped_in_a_fork_leaves_that_of_the_next_one_alone`), and a
    call that has ended forks nothing (`a_call_that_is_over_makes_no_fork`). A child that is cancelled while it is
    opened is no longer opened to the end (`a_child_cancelled_while_it_is_opened_is_let_go`).
  - A panic while a run was opened left its workers running, and a child run was opened again at every tick. It is
    now an `internal` error, which fails the child (`a_panic_while_a_run_is_opened_leaves_nothing_open`).
  - A run recovered right after the store had failed could execute a tool that is not idempotent twice, because the
    interrupted call was still ending when the tool was asked about it. The recovery now waits for the call, for at
    most two seconds, after which its outcome is unknown (`a_call_that_is_still_ending_is_not_repeated`,
    `a_call_that_does_not_end_has_an_unknown_outcome`), and keeps the lease until then when it is given up
    (`a_recovery_that_is_given_up_keeps_the_run_while_its_call_is_ending`). `Tool::reconcile` now says what a tool
    has to answer whose work goes on without the future of its call.
  - `shutdown` kept the leases and the workers of runs that were being recovered or waited to be, and gave up the
    lease of a run whose tool call was still ending. It now waits for the call and leaves the lease to run out when
    the call goes on (`a_shutdown_gives_up_the_child_it_was_activating`, `a_shutdown_gives_up_the_run_a_host_resumes`,
    `a_shutdown_keeps_the_lease_of_a_call_that_does_not_end`). A `start` it meets is given up and leaves no run
    (`a_shutdown_gives_up_the_start_it_meets`). It no longer waits without end for a store that does not answer, nor
    for an operation that nobody polls (`a_shutdown_drops_the_start_that_waits_for_the_store`,
    `a_shutdown_does_not_wait_for_an_operation_nobody_polls`,
    `a_shutdown_does_not_wait_for_a_store_that_takes_no_lease_back`), and an engine that has shut down no longer
    cancels runs (`an_engine_that_was_shut_down_changes_no_run`). A `cancel` that has begun is waited for up to two
    seconds, so that a run which is cancelled right before the shutdown does not go on
    (`a_cancel_that_meets_the_shutdown_ends_with_it`, `a_shutdown_waits_for_a_cancel_that_opens_the_workspace`,
    `a_shutdown_waits_for_the_commit_of_a_cancel`); after that it changes nothing any more
    (`a_cancel_that_takes_longer_than_the_shutdown_changes_nothing`).
  - A signal to a child run that was being admitted at that moment could be recorded after the child's first
    decision request had been sent without it (`a_signal_to_a_child_being_admitted_precedes_its_activation`), and a
    run that was given up, recovered, and given up again at once could be left with nobody recovering it.
- The same review, in directory workspaces (`reins-tools`, `adapters/tools/tests/opening.rs`, `commands.rs`):
  - Two processes that share a state directory no longer start the same run twice: `DirWorkspaces` implements
    `WorkspaceProvider::claim` with a lock file per run (`<state>/claims/<run>`), for its fallback provider too.
  - An open that waits for another process ended only after ten minutes and kept a thread busy. It now ends after
    about 5 s with a retryable error and occupies no thread.
  - A copy that was given up let go of its lock while git was still writing. The lock is now held until git has
    ended, and what was placed is removed, the use markers of the run's first open included: they kept the content
    of the snapshot for good. A run is not released while such an open is still at work (a retryable error),
    because what the open writes afterwards would come back (`a_first_open_that_is_given_up_keeps_no_content`,
    `a_run_is_released_once_an_open_that_was_given_up_has_ended`). A snapshot or a change
    that nobody waits for no longer brings the directory of a released run back
    (`work_that_nobody_waits_for_brings_no_released_run_back`, `a_change_does_not_bring_its_root_back`).
    A command whose caller goes away ends with everything it started, as at its deadline.
  - An open that fails removes what it placed, and a start whose workspace cannot be opened leaves no directory of
    the run behind.
  - Runs whose identifiers differ only in the case of their letters shared a directory on Windows and macOS. Capital
    letters are now encoded in directory names (`Fix-1` is `%46ix-1`), and a directory that holds another run's
    workspace is never cleared, reused or reopened. State directories written by earlier builds are not read.
  - Windows: a workspace that a process has open already takes over the file modes another process stored when it is
    opened again.
- The same review, in `reins-runtime` (`runtime/tests/shutdown.rs`):
  - Over HTTP, an operation whose client had left was unknown to the shutdown: one that hung kept the runtime from
    stopping, and one that went on could create a run after `serve_http_until` had returned. Operations now get what
    is left of the 5 s that connections have, and are then ended. Until they end they count against
    `http.limits.requests_in_flight`, which clients that disconnect could exceed before.
  - A worker process that had not answered `hello` yet was left running when the `start`, or the call it was
    restarted for, was dropped. It now ends with it.
  - The watch over leases, the leasing of a request, a worker's `put_artifact` and the startup recovery could go on
    after the runtime had stopped, and the retention sweeper after the endpoint could not listen; dropping the
    future of `serve` left tasks and workers behind, and the output to a host that does not read stayed open. All of
    them now end with the runtime.
  - The startup recovery (`recover`) gave a run up when it failed for a passing reason, a workspace locked by a
    process that hangs, say, and did not say so. It now logs why a run was not recovered (`--log`) and tries again,
    with growing pauses of its own for each run, for ten minutes (`runtime/src/recovery.rs`). So it does with a run
    whose owner gave it up at that moment, as the old runtime of a rolling restart does, with one that another
    process took and gave up again, and when the store fails for a moment. It tries at most eight runs at a time,
    also when many leases lapse together: the workers of all those runs would start at once and miss their
    `hello`. `Engine::recover_each` tells an embedding the same.
  - With `recover`, a recovered run could ask the host before the reply to its `hello`, on a busy machine often; a
    host that waits for that reply first lost the request, and its run stood still
    (`the_reply_to_hello_comes_before_the_requests_of_recovered_runs`). And the runs were recovered before the host
    could `provide` what `hello` cannot carry: one whose controller declares its capabilities was not recovered at
    all, and one with a context builder of the host failed its next model call. The recovery now begins after the
    reply and, for a host that negotiated `provide`, with its first request, or after 2 s when it sends none
    (`a_startup_recovery_waits_for_the_capabilities_a_controller_declares`,
    `a_startup_recovery_waits_for_context_builders_and_observers`). The protocol says so (sections 3.2 and 8.2).
  - A `start` that was given up while a worker started left the run's empty directory behind
    (`a_start_that_is_given_up_while_its_worker_starts_leaves_no_directory`), and one that failed in another process
    took the directory away from a sandboxed worker, which could then write nothing, or was no longer started
    (`a_sandboxed_worker_sees_the_directory_of_its_run_after_another_start_failed`,
    `a_sandboxed_worker_starts_although_the_directory_of_its_run_was_removed`).
  - `reins-sqlite`: a read that was open while `reclaim` gave pages back kept the file from shrinking, for as long as
    nothing more was written, and so did a commit of another process during the checkpoint. It is now repeated for
    up to two seconds (`reclaim_shrinks_the_file_although_a_read_is_in_its_way`,
    `a_checkpoint_that_did_not_shrink_the_file_is_not_done`).
- 1.4 phase 4, found by its review and end-to-end tests (each with a test that fails without the fix):
  `reins-runtime` served a process worker's `artifact` and `put_artifact` requests without a bound, so a worker that
  did not read its replies could make the runtime hold any number of them; at most 16 are now served or answered at
  once and the worker is not read from while none is free (`a_worker_that_does_not_read_its_replies_is_not_read_from`,
  `a_worker_that_does_not_read_its_replies_is_stopped_with_its_run`). A run's observers were flushed one after
  another, each with its own `observers.flush_ms`; they now share one deadline
  (`the_observers_of_a_run_are_flushed_until_the_same_instant`). A wire recording could hold a model identifier
  outside the member `model`; the recorders and the checks refuse it. The Go `Trial` asked to discard a fork again at
  `Close` after the script had discarded it (`TestTrialDiscardedByTheScriptIsNotDiscardedAgain`). The Go HTTP client
  did not route runs to controllers added with `Update`. The Rust `ScriptController` dropped `run_info`. Five
  `put_artifact` answer fixtures stated wrong byte counts.
- 1.4 phase 4, left open by its close: a context builder served by the host or a worker (section 7.9) was sent the
  role's `model_ms` as `deadline_ms` even when the run's `budget.max_elapsed_ms` left less, so it could keep working
  after the engine had stopped waiting. `reins_core::context::ContextRequest` now carries `deadline_ms`, what
  remains of the model call's deadline, which the engine fills, and `reins-runtime` sends the smaller of it and
  `model_ms` (`core/tests/context.rs::the_builder_is_given_what_remains_of_the_model_calls_deadline`,
  `runtime/tests/served.rs::a_host_context_builder_is_given_no_more_than_the_run_has_left`).
  `cargo test -p reins-coding --no-default-features` did not build: `tests/adversarial_context.rs` used the
  feature `tools` in one test, which is now gated on it, and `tests/recorded.rs` is declared with
  `required-features = ["tools"]` like the crate's other agent tests.

- Go, Python, TypeScript: a remote worker counted a lease's time from when it had read and checked the lease
  answer, not from the answer itself, so a large request (1 MB under `go test -race`) could make every renewal
  come after the lease had expired, and the request was leased again for ever. The time now counts from the
  answer's head. Tests: Go `TestHTTPLeaseTimeCountsFromItsAnswer`, Python
  `test_a_lease_counts_its_time_from_its_answer`, TypeScript "a lease counts its time from its answer"; the
  conformance scenario `payloads-large-output` over HTTP now passes under `go test -race`.
- Go, Python, TypeScript: the deltas a remote worker could not post yet were kept without a bound; Go dropped a
  delta whose post failed, where Python and TypeScript retried it. Tests: Go
  `TestLeaseRouteBoundsWaitingDeltas`, `TestHTTPLeaseDeltaBacklogIsBounded`,
  `TestHTTPLeaseDeltasSurviveTransportFailures`; Python
  `test_a_lease_keeps_a_bounded_backlog_of_deltas_while_the_runtime_does_not_take_them`; TypeScript "a lease
  keeps a bounded backlog of deltas while the runtime does not take them".
- Conformance runners (Python, TypeScript): a raw send that the runtime had stopped reading (EPIPE after a
  connection fault) failed `malformed-connection-faults` about once in six runs. Tests:
  `test_a_send_the_runtime_stopped_reading_is_not_a_failure`, "a send the runtime stopped reading is not a
  failure".
- A leased `invoke` carried `<run>/<call>` instead of the call ID of the run's events, so a remote tool could
  not match a call to its events (runtime defect D1, finding F6). Tests:
  `runtime/tests/remote_workers.rs::a_leased_invoke_carries_the_call_id_of_the_events_and_its_lease_keeps_runs_apart`,
  Go `TestHTTPLeasesOfTwoRunsWithTheSameCallIDStayApart`, Python
  `test_leases_of_two_runs_with_the_same_call_id_stay_apart`, TypeScript "the leases of two runs with the same
  call ID stay apart".
- A remote model's deltas were not checked against `ChatDelta` (finding F7). Test:
  `the_deltas_of_a_canonical_model_call_are_chat_deltas_and_others_are_free`.
- `reins_protocol::http::encode_path_segment` left a value made only of dots as it was, so a run ID `.` or `..`
  became a dot segment that HTTP clients and intermediaries remove (client gap a). Tests:
  `protocol/src/http.rs::tests::routes_decode_each_segment_once`, the fixture `http/cancel/dot-segment-run.json`
  (checked by `tools/validate.py`) and `runtime/tests/http.rs::paths_queries_and_versions_are_examined_in_order`.
- The HTTP clients of the Go, Python and TypeScript bindings answered `not_found` to `unsubscribe` of an event
  stream that had already ended, where the runtime answers `{}` on a pipe (client gap b, now stated in protocol
  section 8.5). They remember the last 4096 ended streams. Tests: Go `TestHTTPServedControllerToolAndModel`,
  Python `test_served_controller_tool_and_model` (`tests/test_http.py`), TypeScript "a served controller, tool
  and model" (`test/http.test.ts`).
- `reins-tools`: a `manual_is_multiple_of` warning of Clippy 1.97 in `vdiff`.
- `reins-runtime`: a client that stopped reading (pipelined requests whose answers it never read, an event
  stream it never read) kept its connection for ever, so any client could take every connection (H1). Tests:
  `runtime/tests/http_hardening.rs::a_client_that_stops_reading_does_not_keep_its_connection` (made
  deterministic in the review: its writers never stop writing) and
  `an_event_stream_nobody_reads_gives_its_connection_back`.
- `reins-runtime`: a run's `result` or an `events` page could be larger than 16 MiB (H2), and a lease of a
  request too large for a body was granted and answered 500 for ever (H3). Tests:
  `http_hardening.rs::no_response_body_is_larger_than_the_largest_message`,
  `lease_hardening.rs::a_request_too_large_for_a_lease_fails_and_is_never_leased`.
- `reins-runtime`: in mixed mode (`--stdio` and `http`), a run started over HTTP could use the tools and models
  the pipe host serves, and an HTTP `resume`, `resolve` or `signal` could recover a run whose controller is the
  pipe host's. Tests: `runtime/tests/mixed_mode.rs`.
- `reins-runtime`: a finish output that fit a reply but not the final event made the run's `result` `internal`
  for ever, on both transports. Test: `runtime/tests/adversarial_host.rs::a_result_always_fits_the_line_limit_on_both_transports`.
- `reins-runtime`: the remote-worker steps ignored the query string; a `delta` or reply body shaped as a
  request failed the leased request; a granted lease carried `Retry-After`; a body nested exactly 128 levels
  deep was refused as `not_json`, and a pipe line 128 deep closed the connection; a remote worker's name could
  forge a line of the log. Tests: `remote_workers.rs::remote_worker_steps_take_no_query_and_a_granted_lease_has_no_retry_after`,
  `remote_workers.rs::a_step_whose_body_is_a_request_has_no_effect`,
  `http_hardening.rs::a_body_nests_128_levels_and_a_deeper_one_fails_at_its_value`,
  `adversarial_host.rs::a_message_nests_128_levels_and_a_deeper_request_fails_alone`,
  `http_process.rs::a_peer_cannot_forge_a_line_of_the_log`, `http.rs::a_listener_that_is_not_on_loopback_is_refused`.
- `reins-runtime`: the lease ID was drawn after the request was taken from its queue, so a failure to draw it
  (the system's random source) would have left the request stuck in the leasing state; it is now drawn first.
  No test: the failure cannot be induced.
- `protocol/openapi.yaml`: the `text/event-stream` Media Type Object of `subscribe` had a `description`, which
  OpenAPI 3.1 does not allow there.
- Go: an `HTTPOptions.HTTPClient` of the caller's followed redirects and sent the token to another host; the
  client now uses a copy whose `CheckRedirect` is replaced (G1). Requests use origin form (G2).
- Go, Python, TypeScript: a token that the server echoed back appeared in errors and is now redacted (G3); an
  event stream that skipped a sequence number (G4) or carried another run's event (G5) was accepted; event
  stream data lines were not bounded (G6, G7). Python: a `Retry-After` or `retry:` of hundreds of digits
  raised `OverflowError` (P1, P2), and `vars()` of the endpoint showed the token (P3). TypeScript: a refusal
  whose body never ended was read for ever (T1), a huge `Retry-After` slept for ever (T2), and `util.inspect`
  showed the token (T3). Tests: `http_faults_test.go`, `tests/test_http_faults.py`, `test/http-faults.test.ts`.
- `examples/raw`: the Ruby worker and `host.sh` against a server that misbehaves (compressed, unbounded and
  trickling answers, `Retry-After`, redirects, a token quoted back, handlers that never return, replies larger
  than a message). Tests: `examples/raw/test_raw_http_faults.py`.
- `bench/`: the Python, TypeScript and Go scripts left their HTTP runtime running after SIGTERM or SIGINT, and
  `bench/run.sh` did not pass a signal on to the bench it waited for. Tests: `bench/test_bench.py`.

## [0.1.0] - not published yet

The version every package of the repository carries. No package has been published to a registry; the date
is set when the first release is made ([`docs/releasing.md`](docs/releasing.md)). All packages speak protocol
version 1 (`min` 1, `max` 1), at revision 1.2.

### Added

#### Protocol, version 1, revision 1.2 (`protocol/`)

- The normative wire specification ([`protocol/README.md`](protocol/README.md)): JSON Lines framing with
  `"v": 1` on every message; the three contracts (host and runtime: `hello`, `start`, `events`, `subscribe`
  and `unsubscribe`, `signal`, `resolve`, `cancel`, `resume`, `result`, `artifact`; runtime and controller:
  `decide(input, state, event) → (next_state, action)`; runtime and adapter: `invoke` with deltas,
  cancellation and the worker `hello`); the base capabilities `model`, `tool`, `finish`, `fail` and the
  optional capabilities `input`, `checkpoint`, `signal`, `emit`, `children`, `verify`, `workspaces`, `budget`;
  the closed registry of 28 error codes plus `x_` application codes; execution semantics (one decision per
  revision, durability and recovery, reconciliation of non-idempotent effects, permissions and durable
  approvals bound to arguments, revision and file hashes, budgets, cancellation, the verification gate,
  workspaces, isolation, context provenance); the HTTP mapping and remote-worker leases (section 11, in prose);
  security rules; and how to implement a worker from the specification alone (section 13).
- Version rules ([`protocol/VERSIONING.md`](protocol/VERSIONING.md)) and the revisions so far: 1.0; 1.1
  (`Message.raw` in the canonical chat shapes, and clarifications); 1.2 (hashed `args_hash` fixtures and
  clarifications, no schema change).
- JSON Schemas (draft 2020-12) in `protocol/schema/`; valid, invalid and malformed fixtures, recorded decide
  exchanges and `fixtures/MANIFEST.json` in `protocol/fixtures/`; the offline validator
  `protocol/tools/validate.py`, which also checks that every example quoted in the specification is a fixture
  and every member table matches its schema.

#### Rust crates

- `reins-protocol`: serde types for every message of the three contracts, the schemas embedded in the crate,
  validation (`schema::CompiledSchema`, whose error reports are bounded in cost) and the JSON Lines codec.
- `reins-core`: the engine for runs that execute in-process. The host API of section 8 (`Engine`: `start`,
  `events`, `subscribe`, `signal`, `resolve`, `cancel`, `resume`, `result`, `artifact`, `pending`,
  `recover_all`, `shutdown`); the extension traits `Controller`, `ModelProvider`, `Tool`, `Policy`,
  `ContextBuilder`, `Workspace`/`WorkspaceProvider`, `Store`, `Observer`, `Extensions`; the script controller
  (deterministic journal replay over the decide contract); the `Agent` layer; `MemoryStore`,
  `MemoryWorkspace`, scripted providers, tools and controllers, the reference controllers `OnePass` and
  `Repair`; recovery at every persistence boundary, from an unavailable store and from panicking extensions;
  `testing::store_suite` and `testing::FaultyStore` for store implementations. It does no I/O of its own.
- `reins-models`: live model adapters for the canonical chat shapes: the Anthropic Messages API and
  OpenAI-compatible chat completions, with streaming deltas, retries with backoff, deadlines, cancellation,
  credentials read from the environment only, redirects refused and an Anthropic price table; a role router
  with fallbacks; recording and replay of calls as JSON Lines. Text and tool calls only.
- `reins-tools`: local and disposable directory workspaces with content-addressed revisions and path
  confinement that follows symbolic links; the tools `workspace.*`, `git.*`, `exec.run` and `check`; an
  executor with a scrubbed environment, timeouts, output caps and process-group kill, with isolation levels
  detected at run time (an optional Linux sandbox through `unshare`); check profiles; verified diffs that a
  host checks against every base hash before applying them to its own checkout.
- `reins-sqlite`: a durable `Store` on SQLite with the semantics of `MemoryStore` (it passes the same store
  suite), in one WAL-mode file that several processes on one machine share; schema versioning with
  migrations in code; `fsync` per commit by default. SQLite is compiled into the crate (C compiler needed).
- `reins-mcp`: an MCP client over stdio (revision 2026-07-28, with the `initialize` fallback for 2025-11-25,
  2025-06-18, 2025-03-26 and 2024-11-05) that offers the tools of MCP servers as Reins tools named
  `mcp.<server>.<tool>`, with effects taken from configuration; deadlines, cancellation, progress, restarts,
  large content stored as artifacts. No sampling, elicitation or roots.
- `reins-coding`: the default coding loop (`Repair`, built-in name `coding.repair`) and the read-only reviewer
  (`Review`, `coding.review`) as ordinary controllers built on the public API only; verification presets; the
  repository context builder `RepoContext`; and, behind the default feature `tools`, `CodingAgent` and
  `ReviewAgent` over `reins-tools`.
- `reins-runtime`: the runtime process (binary `reins-runtime`, and a library). It serves one host over JSON
  Lines on standard input and output with every host operation; serves the controllers, tools, models and
  policies the host provides on the same connection; starts and supervises worker processes in any language
  (environment baseline, restarts, process groups, on Linux killed with the runtime); registers the built-in
  store (memory or SQLite), workspaces, tools, model adapters, controllers and MCP servers; enforces
  allowlists for model endpoints, the credential variables each may receive and the variables workers may
  copy; recovers runs left by another process.
- `reins`: the facade crate. It re-exports the crates above as `reins::protocol`, `reins::core`,
  `reins::models`, `reins::tools` and `reins::coding` (default features of the same names), `reins::sqlite`
  (feature `sqlite`) and `reins::mcp` (feature `mcp`).

#### Go module `github.com/aryehlev/reins/bindings/go`

- Package `reins`: `Connect` starts `reins-runtime` (`Attach` speaks over any reader and writer); every host
  operation with typed messages, events and errors; controllers, tools, models and policies served by the Go
  host; the script controller (`Script`), checked against the Rust one on the same journals; the composition
  layer (`New`, `Config`, `Agent`). Packages `reins/tools` (built-in tool names and sets, `Combine`) and
  `reins/coding` (`Repair`, `Review`, `Require`, `RepoContext`). Standard library only; Go 1.24 or later.

#### Python package `reins` (`bindings/python`)

- `reins.aio` (asyncio) and the blocking `reins.Client`: every host operation, typed messages, events and
  errors; served controllers, tools, models and policies; the script controller (`Script`) with trial
  workspaces and structured model calls; the composition layer (`Agent`, `reins.tools`, `reins.coding`); the
  worker SDK (`reins.worker.serve`). The protocol schemas ship in the package (`reins/schema/`) with
  `py.typed`. Standard library only at run time; Python 3.10 or later.

#### TypeScript package `reins` (`bindings/typescript`)

- `Client` with every host operation, typed messages, events and errors; served controllers, tools, models
  and policies; `script` with trial workspaces and structured model calls (`ctx.ask`); `Agent`; the subpath
  exports `reins/tools`, `reins/coding` and `reins/worker` (the worker SDK). ESM with declarations built by
  `tsc`, no runtime dependencies, numbers kept exactly beyond 2^53; Node.js 22.18 or later.

#### Not packaged: conformance suite and examples

- `conformance/`: 41 language-neutral scenarios with their schema, a runner in each of the Rust, Go, Python
  and TypeScript test suites (all four pass every scenario over pipes and the fake-runtime attachment), and
  the generated transport, capability and worker-SDK matrix [`conformance/MATRIX.md`](conformance/MATRIX.md).
- `examples/harness_demo/`: the in-memory Python prototype of the plan, with controller workers in Python,
  TypeScript, Perl and jq.
- `examples/port/`: the Go-to-Rust migration harness: a Go host and controller, a Python parity worker and a
  scripted editor model, with a two-process exit test on SQLite.

### Known limitations of 0.1.0

- Child runs (capability `children`, actions `spawn` and `join`) and `budget.max_concurrency` are specified but
  not implemented: the engine does not offer `children` and rejects `spawn` and `join` with
  `unsupported_action`. See [`docs/roadmap.md`](docs/roadmap.md). (Step 8, phase 3 under Unreleased
  implements them.)
- The HTTP binding and remote workers of protocol section 11 are specified in prose only; the runtime speaks
  JSON Lines over standard input and output. (Step 7 work under Unreleased addresses this; the release
  procedure reconciles this entry with it.)
- The Go binding has no worker SDK and no script helpers for trial workspaces or structured model calls.
  (Step 8 work under Unreleased adds the worker SDK in phase 1 and the script helpers in phase 4.)
- Tested on Linux only. `reins-tools` does not support Windows; workers are tied to the runtime's lifetime
  (`PR_SET_PDEATHSIG`) on Linux only; macOS and Windows are not tested. (Step 8 work under Unreleased gives
  `reins-tools` its Windows rules, tested on Linux, and builds and links every crate for Windows and
  type-checks macOS; step 9 runs the tests on both in CI. Since phase 3 every worker starts through a
  resident launcher that ends with the runtime: by a parent poll on Linux and macOS, by kill-on-close job
  objects on Windows.)
- The live smoke tests against model APIs are opt-in and were not run for this version; every other test is
  offline and deterministic.
- The gaps in the public API that are still open are listed in
  [`docs/missing-primitives.md`](docs/missing-primitives.md).
