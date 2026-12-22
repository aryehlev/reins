# Versioning of the Reins protocol

This document is normative. It defines what the version number of the protocol means, what may change without
changing it, how features are added, how packages relate to the protocol, and how a mismatch is reported. The
key words MUST, MUST NOT, SHOULD and MAY are used as in [README.md](README.md), section 1.

## 1. The three version numbers

| Number | Where it appears | Current value | Changes when |
|---|---|---|---|
| Protocol major version | the member `v` of every message; the range `protocol: {min, max}` in `hello`; the `/v1/` segment of every schema `$id`; the `/v1` prefix of HTTP paths | `1` | the protocol changes in a breaking way (section 3) |
| Protocol revision | this document's change log and package documentation; never on the wire | `1.4` | the documents of a major version gain something (section 4) |
| Configuration version | the member `version` of the run configuration | `1` | the configuration format changes in a breaking way |

`v` is an integer. There is no minor version on the wire: two peers find out what they have in common by
negotiating *capabilities*, not by comparing numbers.

The configuration version is separate from `v` because a configuration is persisted with a run and may be read
by a later runtime. A runtime MUST refuse to start a run with a configuration whose `version` it does not
know (section 7).

## 2. What never changes

The following holds in every major version, so that a peer can always report a mismatch to a peer that speaks
another version:

1. A message is one JSON object on one line, encoded as UTF-8 and terminated by a line feed.
2. Every message has the member `v`, an integer.
3. Every request, reply and stream item has the member `id`, a string, and a reply carries the `id` of its
   request.
4. An error reply has the member `error`, an object with the string members `code` and `message`.
5. The code `unsupported_version` and its `data` members `received` and `supported` keep their meaning.
6. The first exchange on a connection is `hello`, and its request states `protocol: {min, max}`.

## 3. Breaking changes

A change is *breaking* if a conforming peer of the old kind and a conforming peer of the new kind, negotiating
only what both know, can misunderstand each other or reject each other's messages. A breaking change requires
a new major version. In particular, each of these is breaking:

* removing or renaming a member, an operation, an action type, an event type, a capability or an error code;
* changing the JSON type, the format, the unit or the meaning of an existing member;
* adding a required member to an existing message, or making an optional member required;
* adding a member, even an optional one, to an existing message without gating it by a capability, because
  the schemas are closed and a strict receiver rejects members it does not know;
* allowing a sender to send values that the old schema rejects (a wider pattern, a larger limit, a new enum
  value) without a capability, or forbidding values that the old schema accepts;
* changing a default: what an absent member means;
* changing which codes an existing situation produces, or whether a code is retryable;
* changing the framing, the classification of messages, the order of validation, or the negotiation rule;
* changing the base capability set;
* changing an ordering or durability guarantee of the event stream or of the execution semantics;
* giving a different meaning to a name that was used before, including the name of a removed feature.

Not breaking, and therefore allowed within a major version:

* adding a capability, and with it new operations, action types, controller events, members or error codes
  that are used only when the capability is negotiated (section 4);
* adding a host-facing event type. Hosts MUST ignore event types they do not know, so this needs no
  negotiation. The members of an *existing* event type do not change within a major version; new information
  about a run is published as a new event type;
* adding a member to the `data` object of an error, or to another free-form slot the protocol defines;
* adding a definition to a schema file, or restructuring a schema file, without changing which documents
  each existing definition accepts;
* clarifying the specification without changing the behaviour it requires;
* adding fixtures.

A correction of a defect is judged by the same rule: if the fix can make two conforming peers disagree, it is
breaking, however small.

## 4. Capabilities: how features are added

Everything that is added to a major version is added as a named **protocol capability**.

1. A capability has a name that matches `^[a-z][a-z0-9_]{0,63}$` and a definition in
   [README.md](README.md), section 3.3, that says exactly which operations, action types, events and members
   it permits.
2. Both peers list the capabilities they support in `hello`. The negotiated set is the base set plus the names
   that appear in both lists. A peer MUST ignore names it does not know.
3. A peer MUST NOT send anything a capability permits unless that capability is in the negotiated set. A
   peer that never offers a capability therefore never sees what it adds, and a strict validator built from
   an older revision of the schemas keeps accepting everything it receives.
4. A capability, once published in a revision, is never removed, renamed or redefined within the major
   version. If its design turns out wrong, a new capability with a new name replaces it and the old one stays
   valid.
5. A capability MUST NOT change the meaning of anything that exists without it.
6. A capability MAY require another one. The definition says so, and a peer that lists the first without the
   second is treated as not having listed the first.
7. The base set (`model`, `tool`, `finish`, `fail`) is fixed for the major version. Nothing is ever added to
   it, so the smallest conforming controller stays conforming.
8. Capability names that start with `x_` are for private agreements between peers. The protocol never assigns
   one. The same holds for extension members (`x_…`) and application-defined error codes (`x_…`).

Version 1 defines no capability that alters a host operation or its result. Should one be added, a host opts
in through the `capabilities` of its `hello`; over HTTP, where a host sends no `hello`, the mechanism to opt in
is defined together with that capability and the default is always *off*. A host that does not opt in never
receives a member it does not know.

Revision 1.3 adds the first capability of kind *host* (README.md, section 3.3), `remote_workers`. A host
capability is negotiated only in a host's `hello` and only permits something the *host* sends: with
`remote_workers`, a worker entry of kind `remote` in the configuration of `start`. It changes nothing the host
receives, so the rule above is kept: over HTTP every host capability is in effect, and a host that does not
know one never sends what it permits and never sees anything new. The runtime never offers a host capability to
a worker.

Revision 1.4 adds the capability kind *worker*. It is negotiated between the runtime and a worker only (in the
worker's `hello`, or an announcement and its response) and governs only what the two exchange about that
worker: what the worker says it serves, the requests the runtime may then send it, and, with `artifacts`, the
requests the worker may send the runtime while a call is in flight. The runtime never offers
it to a host, and it is not part of the set that governs a run. A worker that does not know a worker capability
never lists it, so it never sends what the capability permits and never receives what it announces.

**Revisions.** Each published state of the version 1 documents has a revision number `1.n`. A revision can only
add: capabilities, event types, fixtures and clarifications. Revision `1.0` is the capability table of
README.md section 3.3 as first published. Revisions exist for people; a program MUST NOT infer a peer's
revision and MUST NOT behave differently because of a peer's name or package version, both of which are
diagnostic.

**Schemas and fixtures.** The schema files under `schema/` always describe the complete vocabulary of the
latest revision, and every `$id` stays under `…/protocol/v1/schema/` for the whole major version. Within a
major version:

* a document that an existing definition accepted is still accepted, with the same meaning;
* a valid fixture is never changed and never becomes invalid;
* an invalid fixture stays invalid unless a new capability gives meaning to exactly what made it invalid; such
  a fixture is replaced in the same change, and the change log names it;
* the three fixtures that are the literal examples of the project plan are pinned by digest in
  `fixtures/MANIFEST.json` and never change.

A new major version gets its own directory of schemas with `$id`s under `…/protocol/v2/schema/`. The version 1
files stay in place for as long as version 1 is supported.

## 5. The compatibility promise

1. **Any two revisions of the same major version interoperate.** A peer written against revision `1.a` and a
   peer written against `1.b` complete the handshake and work together with the capabilities both implement.
   Neither needs to know that the other is older or newer.
2. **Old messages stay valid.** A message that is valid in revision `1.a` between peers that negotiated only
   capabilities of `1.a` is valid, and means the same, in every later revision of version 1.
3. **A minimal controller keeps working.** A controller that implements the base profile
   (`DecideRequestBase`, `DecideReplyBase`) and nothing else works with every version 1 runtime, with or
   without a handshake.
4. **Hosts keep their place in the event stream.** Sequence numbers and the meaning of existing event types do
   not change. A host skips event types it does not know and still advances its cursor.
5. **Deprecation before removal.** A feature can be marked deprecated in a revision. It keeps working for the
   rest of the major version and can be removed only in the next one.
6. **Overlap between major versions.** Version negotiation exists so that the two ends of a connection can be
   upgraded one at a time. A Reins runtime release that introduces major version *N + 1* MUST still speak
   version *N*, and the official packages keep speaking version *N* for at least twelve months after the first
   stable release that speaks *N + 1*.

What the promise does not cover: the programming interfaces of the packages (section 6), the on-disk format of
a store, the content of free-form slots, which is an agreement between a host and its controllers and tools,
and anything in an `x_` extension.

## 6. Packages and the protocol

The protocol and the packages that implement it (the Rust crates, the language bindings, the runtime binary)
are versioned independently.

* Every package follows [Semantic Versioning](https://semver.org/) for **its own** programming interface. A
  package can make a breaking change to its interface without any change of the protocol, and it can add
  support for a new protocol revision in a minor release.
* A package release MUST document: the protocol major versions it speaks (`min` and `max`), the capabilities
  it implements, and the transports it was tested with (linked in-process, pipes, HTTP). The project publishes
  this as one matrix per package.
* A package MUST NOT tie its major version to `v`. Version 3 of a binding may speak protocol version 1.
* Dropping a protocol major version, or a capability the package implemented before, is a breaking change of
  the package and requires a new major version of that package.
* Adding support for a capability is a minor release of the package. Because of rule 3 of section 4 it cannot
  change what existing peers see.
* The `name` and `version` that a host, runtime or worker reports in `hello` identify the package for logs and
  support. They are not part of negotiation.
* A package claims conformance to a revision by passing every entry of `fixtures/MANIFEST.json` of that
  revision: it accepts each valid fixture, rejects each invalid fixture and each malformed line, and its
  controllers reproduce the recorded exchanges. Later steps of the project add a behavioural conformance
  suite; it is versioned with the same revision numbers.

## 7. How a version mismatch is reported

**In the handshake.** Each side states the range of major versions it speaks. The `hello` request is framed
with `v` equal to the sender's `protocol.min`.

* If the ranges overlap, the responder selects the highest common version, returns it as `protocol` in the
  result, and both sides use it for every later message.
* If they do not overlap, the responder replies with an error and the connection is not used:

      {"v":1,"id":"hello","error":{"code":"unsupported_version","message":"…","data":{"received":2,"supported":{"min":1,"max":1}}}}

  `data.received` is the `v` of the rejected message and `data.supported` is the responder's own range. The
  error is framed with the highest version the responder speaks; by section 2 its `id`, `error.code` and
  `error.data` are readable for every peer.

**After the handshake, or without one.** A receiver that gets a message whose `v` is not the version of the
connection (for a worker without a handshake: not 1) MUST NOT process it.

* If the message is a request, the receiver replies `unsupported_version` with the same `data`.
* If it is a reply or a stream item, it cannot be answered. The receiver treats the request it belongs to as
  failed with `unsupported_version`; for a `decide` reply this fails the run with `controller_failed` and the
  cause recorded in `error.data.cause`.
* If it is a notification, the receiver discards it and describes the problem on its diagnostic channel.

**In a configuration.** The schemas of version 1 accept `"version": 1` only, so a `start` request whose
configuration has another version does not validate: the runtime replies `invalid_message` with `data.path`
`/params/config/version` and creates no run.

**Over HTTP.** The major version is the first path segment. A server that does not speak the requested version
answers HTTP 400 with `{"error": {"code": "unsupported_version", …}}`.

**In the schemas and fixtures.** The schemas of version 1 accept `"v": 1` only. Every message definition of
the three contracts has an invalid fixture named `version-2.json` that differs from a valid message in `v`
alone, and `fixtures/valid/common/ErrorReply/unsupported-version.json` shows the reply.

`unsupported_version` is never retryable: sending the same message again cannot help. The remedy is to upgrade
one of the two peers or to configure it to speak a version in the other's range.

## 8. Change log

| Revision | Changes |
|---|---|
| 1.0 | First publication. Base capabilities `model`, `tool`, `finish`, `fail`; optional capabilities `input`, `checkpoint`, `signal`, `emit`, `children`, `verify`, `workspaces`, `budget`. |
| 1.1 | Canonical chat shapes (README.md section 7.7): `Message` gains the optional member `raw`, provider content sent back unchanged on later turns, with fixtures `valid/model/ChatRequest/assistant-raw.json`, `invalid/model/ChatRequest/raw-array.json` and `invalid/model/ChatRequest/raw-string.json`. Clarifications, with no change of behaviour: the input counts of `ModelUsage` do not overlap (section 5.1); a context builder keeps a `ChatRequest` canonical (section 7.7); the reference controllers of section 6.7 send task-shaped model arguments, not chat requests; `WorkspaceSpec.options` holds settings for every workspace kind, not only implementation-defined ones; a line whose string holds an unpaired surrogate escape is a JSON text, not a malformed line, and fails its message at step 7 of section 2.7 (section 2.6); an `artifact` chunk of a text kind whose bytes are not valid UTF-8 is returned as `base64`, because `content` is always the stored bytes and revision 1.0 could not keep both rules for such an artifact (section 8.11), with fixture `valid/host/ArtifactReply/log-not-utf8.json`. |
| 1.2 | Fixtures and clarifications only, no message or schema changed. The examples of sections 7.8, 8.5, 8.10 and 8.14 carry the real `args_hash` of their `args` (revision 1.0 gave an illustrative value), with seven new valid fixtures `<name>-hashed.json`, each differing from a 1.0 fixture in that digest alone (the 1.0 fixtures stay unchanged and are listed in README.md section 14), and `tools/validate.py` checks every other `args_hash` next to an object `args`. A runtime SHOULD answer `events` for a run in a final state at once, whatever its `wait_ms` (section 8.4). Whether the runtime sends `cancel` for the requests in flight on a connection it closes after a fault is not specified, and a peer must not rely on it (section 2.7). A tool served by a host or a worker runs in that peer: the runtime checks that the isolation level it declares is available but does not contain its execution (section 10.12). |
| 1.4 | Complete and still unreleased: built over four phases, all four done, which this entry records; it is released with the first release of the packages that ships it ([`docs/releasing.md`](../docs/releasing.md)). **Phase 1.** **Script controllers and the journal** (README.md section 6.8, new): the layout of a script controller's `state` (`journal`, `pending`), the `args` digest (an `input` hashes `{"prompt"}` and its `"schema"` when it has one), replay from the start, custom events of the last step only, errors with code `internal` and `data.reason` (`not_deterministic` with `step`, `unexpected_event`, `bad_journal`, `bad_arguments`, `awaited_outside`, `journal_limit` with `limit` and `size`), a bound on the RFC 8785 length of the state (1 MiB by default, configurable within 1 KiB to 8 MiB), the reference script `journal-echo`, and 6.8.9 reserved for `spawn` and `join`; new definitions `ScriptState`, `JournalEntry` and `JournalPending` (controller), with valid and invalid fixtures; conversations under `fixtures/journal/` with the manifest member `journal`, written by `tools/journal_fixtures.py` and checked by `tools/validate.py`. **Capabilities** (section 3.3): the kind *worker*; the optional protocol capability `deadline`, which permits the member `deadline_ms` of the decide request (section 6.1), the time the runtime waits for the reply, so a decide request sent again is identical apart from it (sections 6.5, 10.3, 11.6); the worker capability `durable_leases`, with which the lease of a call of a tool that is not idempotent survives a restart of the runtime and its reply decides the reconciliation (section 11.6), with the HTTP fixtures `http/renew/after-restart-durable.json` and `http/renew/after-restart-not-durable.json`. The invalid fixture `invalid/controller/DecideRequest/extra-member.json`, whose extra member was `deadline_ms`, is **replaced** by `invalid/controller/DecideRequest/unknown-member.json` (section 4, "Schemas and fixtures"); new fixtures `valid/controller/DecideRequest/deadline.json`, `invalid/controller/DecideRequest/deadline-zero.json`, `deadline-string.json` and `invalid/controller/DecideRequestBase/deadline.json`. **Policy queries** (section 7.8): `deadline_ms` is the time the runtime waits for the decision, and the runtime sends `cancel` for a query it stops waiting for. **Refusals by settings** (sections 4.3, 8.3): `denied` at `start` carries `data.source` `settings`, `data.reason` (`endpoint_not_allowed`, `key_env_not_allowed`, `env_not_allowed`, `process_workers_not_allowed`, `remote_worker_not_allowed`) and `data.path`, with the fixture `valid/common/ErrorReply/denied-settings.json`; the description of `start` in `openapi.yaml` says so. **Nesting** (sections 2.5, 4.3, 12 rule 8): a runtime accepts free-form values of at least 100 levels (controller `state` 112) and delivers them in every message it derives from them, which add at most 16 levels; it MAY refuse a deeper value where it enters, with `data.reason` `too_deep`: an error reply of a tool or model adapter whose `data` is too deep becomes `tool_failed` or `model_failed` with `data.cause` the error without its `data`; the `schema` of an `input` action is bounded like a free-form value; and a `delta` deeper than 100 levels may be dropped. **Reconciliation** (sections 8.14, 10.3, 4.3): a call to a tool that is not idempotent that fails during the call with `unknown_outcome` is reconciled at once, and `not_applied` ends it with a retryable `tool_failed` instead of executing again; `unknown_outcome` carries `data.effect` and `data.cause`; the description of `EffectReconciled` says so; and a paragraph says how to audit exactly-once execution from the event log. **Result bounds** (sections 4.3, 5.3, 5.4, 8.4, 8.10, 8.14): evidence may be bounded per item and per revision (`validation_failed`, `data.reason` `evidence_limit`); `DiffRef.files` is omitted when the list exceeds the runtime's limit (with its description in `common.schema.json`); an `events` page holds fewer than `limit` events when more would not fit; a result and its `run.completed` event fit in one message, or the run fails with `controller_failed` and `data.reason` `result_too_large`, and a `fail` action or an error reply to `decide` whose failed result would not fit is bounded the same way; a host applies `diffs`, never a diff in `output`. **Limits in `data`** (section 4.3): `limit` is a number for every code but `budget_exceeded`, `bound` names the bound, `size` is the measured value. `openapi.yaml` `info.version` is `1.4`. Sections 14 and 15 gain the rows of these changes. **Phase 2.** **Verified diffs** (README.md section 5.6, new; a pointer in 5.4): a diff artifact whose first line starts with `reins-diff: ` states the digest and mode of every path it changes before and after, followed by a git-style unified diff of text and binary patches (binary literals are zlib streams of stored blocks only, in git's base85, of at most 1 GiB); the apply algorithm checks the header, the paths, the body, the current state, the base (`stale_revision` with `data.paths` and `data.expected`), the result of applying the hunks at their exact positions and the confinement of paths and symbolic links, and writes nothing unless every check passes; its other refusals are `validation_failed` with `data.stage` `input`, `data.reason` `bad_format`, `bad_path`, `not_regular` or `digest_mismatch`, and the new member `data.file` (section 4.3); paths and the targets of links are refused when they name `.git` or a name NTFS or HFS+ reads as `.git`, a link target when it contains a NUL byte, and a verification line when a string holds an escaped unpaired surrogate; an applier SHOULD check the directories above a path again just before it writes; an applier MAY refuse for a limit of its own or of its platform with a `data.reason` of its own (the appliers of this repository use `too_large`, `links_unsupported` and `windows_name`); self-describing fixtures under `fixtures/vdiff/` with the manifest member `vdiff`, which `tools/validate.py` plays through an applier of its own. **Revisions across runs** (section 10.10): within one store a runtime SHOULD give equal content equal revision identifiers in every run; a tool MAY accept a revision of another run of the same store and MUST then refuse one whose workspace had another `root`, with `not_found` and `data.revision`; a linked tool MAY discard a fork, never the default workspace (a request to discard that fails with `validation_failed` and `data.reason` `default_workspace`), after which a `tool` action that names the fork fails with `not_found` and `data.workspace` (`revision` and `workspace` are new members of the `data` of `not_found`, section 4.3), and a `finish` whose candidate is the fork is rejected by the verification gate, as one whose candidate the run never had (section 10.9). The description of `RevisionId` is unchanged. **Retention** (section 10.3): a runtime MAY reclaim the workspaces of a final run and MAY remove final runs after retention periods it documents; a removed run is `not_found`. **Ownership** (sections 4.3, 8.9, 10.3): `conflict` with `data.reason` `run_owned` carries `data.retry_after_ms`, the time until the owner's lease expires, with the fixture `valid/common/ErrorReply/conflict-run-owned.json`; a runtime MAY treat the lease of a process as released when the operating system guarantees that the process has ended, and then takes the run over at once; a lease whose owner's state cannot be determined is honoured until it expires. The description of `resume` in `openapi.yaml` says so. **Principals** (section 11.2): a runtime records which principal started each run over HTTP; the settings MAY restrict a host principal to the runs it started, every other run being `not_found` for it as an unknown run is, and MAY restrict which remote workers its runs may name (`denied` at `start`); the HTTP fixture `http/events/not-own-run.json`; the descriptions of the host operations and of their `not_found` response in `openapi.yaml` say so. **Stores** (sections 8.3, 9): where runs are kept is a setting of the runtime process, not part of a run. **Policies served by workers** (sections 3.3, 7.2, 7.8, 9, 11.4, 11.6, 13): the worker capability `policies`, which permits the member `policies` of a worker's `provides` (new in `WorkerProvides`; `WorkerHelloResult` and `WorkerAnnouncement` accept it only when `capabilities` lists `policies`) and policy queries to that worker; the host capability `worker_policies`, which permits a policy of kind `worker` (the new definition `WorkerPolicy` in `config.schema.json`, a new alternative of `Policy`) and `provides.policies` in a worker entry with `handshake: false`; at `start` the worker must provide the policy, otherwise `validation_failed` with `data.path` `/config/policy/worker` or `/config/policy/name`; a policy query to a remote worker is leased as an `invoke`; a remote worker announces the members a worker capability permits only after a response lists that capability, two announcements of one worker differ only in such members, and an announcement that negotiates the capability but leaves the members out keeps those of the announcement it replaces, so that the first announcement of a restarting instance does not withdraw them from its name. New fixtures `valid/adapter/WorkerHelloReply/policies.json`, `valid/adapter/WorkerAnnouncement/policies.json`, `valid/adapter/Lease/policy-query.json`, `valid/config/RunConfig/worker-policy.json`, `invalid/config/RunConfig/worker-policy-without-worker.json`, `worker-policy-extra-member.json`, `invalid/adapter/WorkerAnnouncement/policies-without-capability.json` and `http/announce/policies.json`. The fixtures `invalid/adapter/WorkerHelloReply/provides-policies.json`, `invalid/adapter/WorkerAnnouncement/provides-policies.json` and `http/announce/provides-policies.json` stay invalid, because they list policies without the capability; the reasons of the first two, and the description and error message of the third, now say so. The descriptions of `CapabilityName` and of `announce` in `openapi.yaml` say so. Sections 14 and 15 gain the rows of these changes. **Phase 3.** **Child runs** (README.md section 10.11, rewritten; 6.2, 6.4, 8.14, 10.8, 10.9, 10.10): the validation of a `spawn`, in a fixed order, each refusal `validation_failed` with `data.stage` `input`, a `data.path` into the action and a `data.reason`: `fan_out` (with `bound` `children.per_spawn`, `children.per_run` or `children.depth`, the numeric `limit` and the `size` asked for), `duplicate_key`, `grant_not_held`, `unknown_controller`, `budget` (with `bound` the Budget member and `limit` the largest value the parent can give) and `run_exists`; the run ID of a child, derived from the effect of the `spawn` and the child's key (`<effect>/<key>`, with a hashed long form), which a controller does not parse; creation of every child at once, with admission under `max_concurrency`, a child waiting for the host keeping its slot; reservation of the children's budgets, and shares for the limits a child does not name; the parent's `usage` includes its ended children (10.8); join results in the order of the spawns, the refusals `not_a_child`, `already_joined` and `too_large` (with `limit` and `size` in bytes), and the bound on a child's `finish` output (`controller_failed` whose cause is `validation_failed` with `data.stage` `output` and `data.reason` `too_large`); evidence joined from a child keeps the child's binding (10.9); cancellation of the children of a run whenever it ends, with the reason `the parent run <id> ended`; what the host sees (`child.started`, `child.finished`). New `data` member `reserved` of `budget_exceeded`. Section 10.10's promise that equal revision identifiers denote identical content extends to a run and its descendants, and so does the description of `RevisionId`. New fixtures `valid/controller/DecideRequest/spawn-error-fan-out.json`, `spawn-error-grant.json`, `join-error-not-a-child.json` and `join-value-results.json`, `valid/events/RunCancelled/parent-ended.json` and `valid/events/RunFailed/budget-reserved.json`. **The journal of child runs** (section 6.8.9, filled; 6.8.1 to 6.8.4, 6.8.7, 6.8.8): entries and pending actions of type `spawn` and `join` (the `type` enums of `JournalEntry` and `JournalPending` gain both values), without `name`; their `args` is the digest of `{"children": [...]}` or of `{"runs": [...]}` (`{}` without `runs`); `bad_arguments` covers an empty or malformed `children` and an empty, repeated or malformed `runs`; join values count against the journal bound; `journal-echo` gains the steps `spawn`, `join` and `mcp_call`, the input loop of a tool of an MCP server that asks for input (elicitation as an `input` action, sampling as a `model` action, the companion tool `mcp.<server>`, at most `max_rounds` rounds); the conversations `echo-spawn-join`, `echo-spawn-join-refused`, `echo-spawn-join-bad-arguments`, `bad-children-not-deterministic`, `echo-mcp-call` and `echo-mcp-call-ends`, and four more cases in `args-digests.json`. **Isolation** (sections 4.3, 5.2, 10.12, 12 rule 6): the levels are defined by what the runtime guarantees (the description of `IsolationLevel` says so); a process worker runs contained by the runtime at the highest level its tools declare; the level that a host or a remote worker declares for its tool is accepted as that peer's claim unless the runtime's settings refuse such claims; `isolation_unavailable` carries `data.isolation`, `data.tool` and `data.reason` (`machine`, `not_contained` or `workspace`), with the fixture `valid/common/ErrorReply/isolation-unavailable-not-contained.json`; the reference runtime provides `sandbox` on Linux only, and `process` on Windows with job objects and without resource limits. **Phase 3, settled at its close** (sections 6.4, 6.8.3, 6.8.8, 10.3, 10.4, 10.8, 10.11, 10.12): the reference runtime's long form of a child run ID, above 179 characters; `grants: []` names no grant and an absent `grants` the parent's, so an encoder keeps an empty array; a reader of a `spawn` or `join` entry treats a `null` `error` of a child result, `null` `bytes`, `digest` or `files` of a diff and `null` `summary`, `workspace` or `revision` of an evidence item as absent; a `spawn` with a child the `ChildSpec` schema refuses (a budget below a minimum, a grant named twice) is `bad_arguments` in every implementation, with two more runs in `echo-spawn-join-bad-arguments`; an input request of a kind the client did not declare fails the call with `undeclared_input`; a final state recorded by a process that does not hold the run ends its lease; an approval's binding is verified before the first start of the call only; what a parent has left for its children (its limit, less what counts as used, and for `max_steps` less the two steps it keeps, before named values as well as shares), named values capped in order, integer shares rounded down, and a `max_cost_usd` capped to 0 or a share of 0 refusing the `spawn`; a child's first activation appends no `run.resumed`, a child that cannot be activated fails, nothing of the children is recorded while the parent waits for a decision, a pending request of a child whose parent ended is invalidated (`request_not_pending`), and the children of a process that died are recovered like any run; joined evidence is bounded like a tool's (`too_large` at `/runs` with `bound` `results.evidence_item_bytes` or `results.revision_evidence_bytes`); `process` ends only the descendants that stay in the call's process group (a `setsid` descendant is reached at `sandbox`, and on Windows by the job), *no network* does not cover a Unix-domain socket on a readable path (the reference runtime hides `/run`, `/var/run` and `XDG_RUNTIME_DIR` and removes the variables that name session sockets), and a sandboxed worker writes every workspace of its own run, also those created after it starts. `openapi.yaml` is unchanged. Section 15 gains the rows of these changes. **Phase 4.** **Run information** (README.md sections 3.3, 6.1, 6.8.1, 9, 10.3): the optional protocol capability `run_info`, which permits the member `run_info` of the decide request, after `deadline_ms`, in every request once negotiated: the run's tools, the chat features of each model role, `verify`, `grants` and the controller's `options`, without credentials, bounded by `controllers.run_info_bytes` (a `start` over it fails with `validation_failed`, `data.stage` `config`, `data.path` `/config/tools`, `data.reason` `too_large`); it is an input of a script like `input`, not journaled, and is rebuilt when a run is activated again; new definitions `RunInfo` and `RoleFeatures` (controller), `ChatFeature` and `ChatFeatures` (common); section 9's `options` is sent only as `run_info.options`. **Capabilities per controller** (sections 3.2, 3.3, 7.2, 11.6): a controller served by a host or a worker may declare the capabilities it handles (`ProvidedController.capabilities`), and its runs are governed by the base set plus its declaration intersected with the runtime's list; new definitions `ProvidedController` and `ProvidedModel` (common); `WorkerProvides.controllers` and `models` items are those, and `WorkerProvides` gains `context_builders` and `observers`; the worker capabilities `provide`, which permits a controller's `capabilities`, a model's `features`, `context_builders` and `observers` (`WorkerHelloResult` and `WorkerAnnouncement` accept them only when `capabilities` lists `provide`), and `artifacts`; the host capabilities `provide` and `artifacts`; a `handshake: false` worker's configured `provides` ignores the members that need `provide` (section 3.4); a remote worker that is refused its second announcement announces plainly again; a leased `decide` is checked against the controller's own set. **`provide`** (sections 8.1, 8.2, 8.12, 8.15, 11.4): a host operation on the pipe that adds, replaces and withdraws what the host serves, all or nothing, bounded by `host.max_*` settings; active runs keep what they resolved, and a withdrawn item is missing for them from then on; a runtime that recovers runs for a host that connects sends no request before its reply to `hello` and SHOULD let the `provide` that follows it come first (sections 3.2, 8.2); new definitions `HostProvision`, `HostWithdrawal`, `ProvideParams`, `ProvidedNames`, `ProvideResult`, `ProvideRequest` and `ProvideReply` (host). **Served context builders and observers** (sections 7, 7.2, 7.9, 9, 10.13, 12): `invoke` of `context:<name>` with `ContextArgs` and a `ContextValue` reply, a handle of the default workspace with at most `fs.read`, the value checked (`context.items`); `invoke` of `observer:<name>` with `ObserverArgs`, redacted committed events, scoped by the provider, batched and bounded (`observers.*`), at most once; `verifier:` stays reserved, with the reason; new definitions `ContextArgs`, `ContextValue` and `ObserverArgs` (adapter). **Artifacts of a call** (sections 2.2, 4.3, 5.4, 7.10, 8.16, 11.6, 12): the worker requests `artifact` and `put_artifact`, the host operation `put_artifact` and the lease steps `artifact_read` (`GET /v1/workers/{worker}/leases/{lease}/artifacts/{ref}`) and `artifact_put` (`POST /v1/workers/{worker}/leases/{lease}/artifacts`), behind the capability `artifacts`; a peer reads by reference only and creates `json`, `text`, `log` and `binary`, never `diff`; the reply to a put follows the durable write; bounds per call and per run and activation (`artifacts.*`); new definitions `ArtifactPut` (common), `WorkerArtifactParams`, `WorkerArtifactRequest`, `WorkerArtifactReply`, `PutArtifactParams`, `WorkerPutArtifactRequest` and `WorkerPutArtifactReply` (adapter), `PutArtifactRequest` and `PutArtifactReply` (host); `tools/validate.py` checks a query parameter that is not an integer against its declared schema. **Structured output and media** (sections 6.8.3, 7.7): `ChatRequest.structured` (`StructuredRequest`, not combined with `tools`) and `ChatOutput.structured`; the blocks `image` and `document` with `MediaSource` (`base64`, `artifact`, `text`), `image` also in `tool_result` content; the chat features `structured`, `image` and `document`, declared by providers and checked for the role before the call; artifact sources resolved by the runtime and bounded (`media.*`); the tool convention of the ask helpers documented (Python, TypeScript and, new, Go, all writing the same bytes); the helper `structured(role, name, fields, schema)` writes an ordinary `model` entry, with the conversation `fixtures/journal/echo-structured.jsonl` and one more case in `args-digests.json`; the ask and trial helpers write ordinary `model` and `tool` entries, with the conversation `fixtures/journal/echo-trial-ask.jsonl` and five more cases in `args-digests.json`; a `structured` of `null` is an answer, which the schema decides, and the script helpers read it as none (`no_structured_output`); new definitions `StructuredRequest`, `ImageBlock`, `DocumentBlock` and `MediaSource` (model). **Errors** (section 4.3): `validation_failed` gains the member `feature` and the reasons `too_many` and `unsupported_feature`, and `too_large` for `run_info`, artifacts and media; `model_failed` gains `reason` (`no_structured_output`); `conflict` gains `invoke`, `lease` and the reason `not_in_flight`. **Fixtures:** valid and invalid fixtures for every new definition, the error replies `provide-unsupported-capability`, `put-artifact-not-in-flight`, `artifact-not-referenced` and `put-artifact-too-large` under `common/ErrorReply`, and HTTP fixtures under `http/artifact_read/`, `http/artifact_put/` and `http/announce/per-controller-capabilities.json`; `tools/validate.py` checks that every answer to a put fixture states the length, and the digest when it has one, of the content put, and that every chunk of a read fixture holds `next - offset` bytes (README.md section 14 names four chunks of revision 1.0 whose sizes are illustrative). The invalid fixtures `invalid/model/ChatRequest/unknown-block-type.json` and `invalid/host/HostHelloRequest/provides-observers.json` keep their bytes and stay invalid; their reasons are reworded (an image block needs `source`; observers cannot be provided in a host's `hello`). **Isolation** (section 10.12): on Linux the reference runtime's resident launcher is a child subreaper, and every live descendant of the launcher, whether it left the call's process group with `setsid` or not, is ended when the call's process ends, at its deadline and on cancellation (and before the runtime ends a process worker's group); not reached are the descendants of a launcher killed outright and processes that do not descend from it; macOS has no subreaper. The runtime removes the empty run directory of a sandboxed worker after a failed `start` and when the run closes. `openapi.yaml` gains the two lease paths. Section 15 gains the rows of these changes. |
| 1.3 | The HTTP binding and remote workers (README.md section 11), completed and published as `openapi.yaml`. Section 11 keeps every statement of 1.0 and adds 11.2 to 11.7: principals and bearer tokens as runtime settings; the order in which a request is examined, path encoding, query syntax, media types, empty bodies and what a non-protocol answer means; bodies of every host operation, host-served extensions unavailable over HTTP; SSE selection, cursor, heartbeats, slow readers and reconnection; the remote-worker steps in full (announcement lifetime, queues, lease states and the order of checks, duplicate and late replies, expiry, cancellation, worker and runtime restarts); limits and `Retry-After`. The 500 row of the status table is spelled out. New host capability `remote_workers` (section 3.3, a new kind *host*) and the optional member `kind` (`process` or `remote`) of a `workers` entry (section 9). New `data` members: `reason` and `limit` of `invalid_message`, `reason` and `lease` of `lease_expired`, `reason` of `unauthorized`. New schema definitions: `LeaseId`, `ErrorBody` and `Empty` (common); `WorkerAnnouncement`, `LeaseParams`, `Lease` and `LeaseRenewal` (adapter); `ResolveResponse`, `SignalBody`, `ResolveBody` and `CancelBody` (host). `ResolveParams.response` refers to `ResolveResponse`, which accepts what the inline `oneOf` accepted. Fixtures for every new definition, two new valid and three new invalid `RunConfig` fixtures, HTTP fixtures under `fixtures/http/` with the manifest member `http`, and `tools/validate.py` checks for `openapi.yaml`, the status table and the HTTP fixtures. Also in 1.3, from implementing a controller and tools in a language without a binding from this document alone (`examples/raw`): the optional member `path_args` of `ToolSpec` (section 5.2), JSON Pointers into the arguments that name the paths a call touches, so that `paths` rules and approvals apply to tools the runtime does not know, with fixtures `valid/common/ToolSpec/path-args.json` and five invalid `path-args-*` fixtures. Clarifications: a call ID is unique within a run only, a leased `invoke` carries the bare call ID, and the host connection's `invoke` ids are not call IDs (sections 7.3, 8.12, 11.6, `CallId`); the deltas of a model call whose `args` are a `ChatRequest` are `ChatDelta`s, and the runtime drops one that is not (section 7.4); a model adapter may use `x_` codes like a tool (section 4.4); a tool call without the handle or grant it needs fails with `tool_failed` and `data.missing` (sections 4.3, 7.6); a worker answers `not_found` with `data.controller` to a `decide` for a controller it does not provide (sections 4.3, 13); `unsubscribe` of a subscription that already ended succeeds while the runtime remembers it (section 8.5); a host that re-reads events skips or re-answers requests that are no longer pending (section 8.7); which model providers are built in is implementation-defined (section 9); a path parameter made only of dots is percent-encoded completely, and `tools/validate.py` checks that of the HTTP fixtures, with the new fixture `http/cancel/dot-segment-run.json` (section 11.3); how a remote worker treats every answer it can receive (section 11.6); a worker reads its pipe as bytes and decodes UTF-8 itself (section 13); the `path` of a `validation_failed` of stage `config` points into the params of `start`, so it starts with `/config` on both transports (section 4.3); a runtime that serves a pipe host and HTTP at once offers the pipe host's extensions only to runs a pipe operation starts or recovers (section 11.4); the remote-worker steps take no query parameters (section 11.3), with the new fixture `http/lease/query-parameter.json`; a `delta` or `reply` body with `op` is a request and is refused as on a pipe, without effect (section 11.6), with the new fixture `http/reply/request-shaped.json` and `unsupported_op` listed for `stream` and `reply` in `openapi.yaml`; `Retry-After` goes with a 204 of `lease` only (section 11.6); the description of the event stream in `openapi.yaml` belongs to its Response Object, not to its Media Type Object, where OpenAPI 3.1.1 allows none, and `tools/validate.py` checks the fields of every Media Type Object; a receiver that limits JSON nesting accepts at least 128 levels, the message object included, and a deeper message whose `id` can be read fails at step 7 with `invalid_message` and `data.path`, over HTTP too, rather than as a line that is not well-formed or a body that is not JSON (sections 11.3, 11.7, 12). |

**Why 1.1 is not breaking.** The canonical chat shapes of section 7.7 describe the content of the `args` of a
`model` action and the `value` of its event, which the wire protocol treats as free-form slots (section 3): no
wire message, no schema that validates a wire message and no existing fixture changed, and `raw` is optional,
so every chat request of revision 1.0 is still valid with the same meaning. What 1.1 adds is a value that a
receiver built strictly against the 1.0 `Message` definition (which is closed) would reject. A controller
therefore sends `raw` only back to the adapter that produced it, which documents that it reads it; an adapter
that does not know `raw` never produced one, and a conversation without `raw` stays valid in every revision.
The `artifact` clarification changes no message either: `encoding` is a required member of every 1.0
`artifact` reply and `base64` one of its two values, so a host that decodes `content` as `encoding` says, which
1.0 already requires, reads such a chunk correctly. A 1.0 runtime that replaced the bytes it could not send as
`utf8` sent content that was not the artifact.

**Why 1.2 is not breaking.** No schema and no existing fixture changed, and a valid fixture of 1.0 stays valid:
its digest has the form of a digest, which is all a schema checks. A runtime that answers a read of a final run
at once returns what it would have returned after waiting, since no event could arrive meanwhile. The other two
entries say what implementations already do.

**Why 1.3 is not breaking.** Every document an existing definition accepted is still accepted with the same
meaning, and no existing fixture changed. The `Worker` definition is restructured: an entry without `kind` is
checked by exactly the rules of 1.2 (`command` required, `provides` exactly when `handshake` is false), and only
an entry with `kind` `remote` is new. A host sends such an entry only after negotiating `remote_workers` on a pipe;
a runtime that does not know the capability never offers it, so it never receives one. `ResolveParams.response`
moved into the definition `ResolveResponse` unchanged. The other definitions are new and describe HTTP bodies and
remote-worker exchanges, which revision 1.0 named in section 11 without fixing their shape; the messages a
remote worker handles (`decide`, `invoke`, their replies and stream items) are those of the pipe, unchanged. The
new `data` members are additions to a free-form slot (section 3). No HTTP endpoint of an earlier revision was
published: the rules and tables of section 11 in 1.0 are kept word for word (only its introduction, which said
that `openapi.yaml` was not published yet, changed), and what 1.3 adds settles what they left open. The
manifest gains the member `http`; readers of the manifest that ignore members they do not know, as every reader
in this repository does, are unaffected.

`path_args` is optional, so every tool declaration of 1.2 is still valid with the same meaning: a tool without
it has calls whose paths are unknown, as before. What it adds is, as with `raw` in 1.1, a member that a receiver
built strictly against the 1.2 `ToolSpec` (which is closed) refuses: a runtime of an earlier revision refuses a
`hello` reply, a host `hello` or a run configuration that declares it. A worker or host that must also work with
such runtimes leaves `path_args` out. Remote workers are unaffected, since announcements exist only from 1.3
on. The new valid fixtures differ from existing ones only by the new member. The clarifications describe what
the reference runtime and the bindings do, or settle what the earlier text left open: a peer that did something
else had no rule it could rely on. The only behaviour of the reference runtime they change is that of revision
1.3 itself, whose earlier state had not been published: a leased `invoke` now carries the call ID, as the
fixtures of `fixtures/http/` always showed, and model deltas that are not `ChatDelta`s are dropped. The
percent-encoding of a dot-only path parameter is a stricter rule for clients only; a server decodes `%2E` as
before.

**Why 1.4 is not breaking.** Each change of the four phases, with the reason it keeps every document an
existing definition accepted, with the same meaning.

Phase 1:

* *The journal (section 6.8) and its definitions.* It concerns what a controller keeps in its own free-form
  `state`. The runtime treats `state` as opaque, as before. It adds conventions, not obligations, for
  controllers that are not scripts. `ScriptState`, `JournalEntry` and `JournalPending` are new definitions that
  no message refers to, which is "adding a definition to a schema file without changing which documents each
  existing definition accepts". The journal fixtures and the manifest member `journal` are added fixtures; the
  manifest stays format `1`, as when `http` was added in 1.3.
* *The kind worker and `durable_leases`.* A new kind is a definition, like *host* in 1.3, and new capability
  names are ignored by peers that do not know them (rule 2 of section 4). `durable_leases` changes which answer
  a situation produces only for workers that announced the capability; a worker without it is answered after a
  restart exactly as in 1.3, as the fixture `http/renew/after-restart-not-durable.json` records.
* *`deadline` and `deadline_ms`.* The member is gated by a capability that no 1.3 peer offers, and
  `DecideRequestBase` is unchanged. The rule that a request sent again is identical keeps holding for peers that
  did not negotiate it. `extra-member.json` is replaced because the capability gives meaning to exactly what
  made it invalid (section 4, "Schemas and fixtures"); its replacement is invalid for a member that means
  nothing.
* *Policy queries.* `deadline_ms` keeps its meaning (the time within which the receiver has to send the final
  reply); its value was always the runtime's choice. `cancel` of an `invoke` exists since 1.0.
* *`denied` with `source` `settings`.* Members are added to the `data` of an error, a free-form slot. The code
  is unchanged: 1.3 already answers `denied` in these cases, and `openapi.yaml` already lists it for `start`.
* *Nesting.* Rule 8 already excluded free-form slots from the 128-level guarantee and said a sender cannot rely
  on such a message being accepted. 1.4 turns an unpredictable later failure into a guaranteed floor plus a
  defined early refusal. **Borderline:** a deployment where a 101–124-level value used to get through (for
  example an in-process controller and a pipe host) now sees it refused. An error reply of a tool or model
  adapter, or of a context builder, whose `data` is too deep becomes the code of a failed call (`tool_failed` or
  `model_failed`, codes every controller handles), with the adapter's error, without the `data` that could not
  be delivered, as `data.cause`. A dropped `delta` changes nothing a peer relies on: deltas could always be
  merged or dropped (section 7.4).
* *In-call reconciliation.* The event type exists and its members are unchanged. For worker tools (always
  `unknown`, section 10.3) the code the controller sees is unchanged (`unknown_outcome`); only an
  `effect.reconciled` event is added before `tool.failed`, and hosts already handle that event after restarts.
  A tool linked into the runtime is part of the runtime, not a peer, so the code its calls end with was
  always the runtime's choice within section 10.3. When such a tool reports `unknown_outcome` during a call,
  the reference runtime now reconciles at once: `not_applied` gives `tool_failed` (retryable), the code a
  tool that does not restrict its own errors gave before (section 4.4); `applied` completes the call with the
  reconstructed result; and `unknown`, the outcome for a tool that cannot reconcile (the default), gives
  `unknown_outcome` with `data.effect` and `data.cause` where 1.3 gave `tool_failed` with `data.cause`. A tool
  that restricts its own errors, such as an MCP tool, already passed `unknown_outcome` through in 1.3. This is
  not breaking: `unknown_outcome` is a code every controller handles since 1.0, because a call interrupted by a
  restart ends with it (section 10.3), and the code of 1.3 reported a call whose effect may have happened as
  an ordinary failure, which invited a controller to run it again. The audit paragraph is a clarification. The
  new description of `EffectReconciled` is not a validation keyword.
* *Result bounds.* Bounding evidence is a resource limit under rule 8 ("budgets and deadlines bound
  everything"); 1.3 bounded it implicitly through the line limit, with an unreadable result as the failure
  mode. `DiffRef.files` was optional already ("when the runtime has listed them"). Section 8.4 already called
  `limit` a maximum. A result that does not fit in a message fails with the code of 1.3 for outputs that are too
  large (`controller_failed`), now with reason members; the case it adds, a run that completed but whose
  result could not be written, was a defect. The same holds for a `fail` action or an error reply to `decide`
  whose failed result would not fit: 1.3 stored a `run.failed` event that no reader could receive.
* *Limits in `data`.* `limit`, `bound`, `size` and the new `reason` values are members of the free-form `data`
  of an error. Where 1.3 defined `limit` (`invalid_message`, a number of bytes) its meaning is unchanged;
  `budget_exceeded` keeps the shape of 1.0.

Phase 2:

* *Verified diffs (section 5.6) and their fixtures.* Section 5.6 describes the content of an artifact that 1.3
  left unspecified ("a unified diff"); a diff artifact without the `reins-diff: ` line means what it meant. No
  message changes and no runtime obligation is added for other diffs. A host MAY apply a verified diff; nothing
  is required of hosts. `data.file` and the `reason` values `bad_format`, `bad_path`, `not_regular` and
  `digest_mismatch` are members of the free-form `data` of `validation_failed`, the code of 1.3 for an input a
  tool refuses; `stale_revision` keeps its members. The refusals of aliases of `.git`, of a NUL byte in a link
  target and of escaped unpaired surrogates only narrow what an applier writes, and no filesystem could hold
  such a link target. Reasons of an applier's own are further values of the same free-form member. The `vdiff`
  fixtures and the manifest member are added fixtures; the manifest stays format `1`.
* *Revisions across runs (section 10.10).* The MUST "within a run" is unchanged. The SHOULD and the MAYs add no
  obligation; a tool that accepts revisions of other runs restricts itself to the same `root`, which only narrows
  what it may do. Discarding a fork happens only through linked tools that a host chooses to offer, the default
  workspace is never discarded, and an action that names a discarded workspace answers what an action that names
  an unknown one always answered: `not_found` for a `tool` action, and the verification gate's
  `verification_failed` for a `finish` whose candidate it is. `revision` and `workspace` are added `data` members, and
  `default_workspace` a new `reason` of `validation_failed`, a code a tool could always answer for arguments it
  refuses. The description of `RevisionId` is unchanged.
* *Retention (section 10.3).* A MAY. A removed run answers what an unknown run always answered (`not_found`).
  The reference runtime removes nothing unless its settings say so.
* *Ownership (sections 4.3, 8.9, 10.3).* `retry_after_ms` is a member added to the `data` of an error. Taking
  over a run whose owner has ended was already allowed: section 10.3 forbids effects only for a run that another
  **live** process owns, and the rule that a lease is honoured until it expires is kept wherever the owner's
  state cannot be determined. The code a host sees for a run that is still owned is unchanged (`conflict`,
  `run_owned`).
* *Principals scoped to their runs and remote workers (section 11.2).* No message changes, and the default is
  unchanged: without the settings, a principal reaches every run and may name any remote worker, as in 1.3. The
  answers the settings produce already exist for these situations: `not_found` is what an unknown run answers,
  and `denied` is what a `start` that the settings do not allow answers since 1.3, whose section 11.2 already
  said that the settings MAY restrict what an HTTP host may configure.
* *Where runs are kept (sections 8.3, 9).* A clarification: no version of `RunConfig` named a store.
* *Policies served by workers.* `policies` and `worker_policies` are new capability names, which peers that do
  not know them ignore (rule 2 of section 4). `worker_policies` is a host capability and permits only what a
  host sends (`WorkerPolicy`, a new alternative of `Policy`, and `provides.policies` in a worker entry with
  `handshake: false`); a host that does not know it never sends either. The worker capability `policies`
  permits `provides.policies` in a `hello` result or an announcement only when `capabilities` lists it, so
  `WorkerHelloResult` and `WorkerAnnouncement` accept no document they refused in 1.3 apart from those that
  list the new capability. The existing invalid fixtures that list policies without it stay invalid, and the
  HTTP fixture still answers 400 with `invalid_message` and the same `data`; only the reason texts of two of
  them and the description and error message of the third change, which are free text (section 4.1). The rule that the announcements of one worker are identical is kept for every worker that
  does not list a worker capability that permits members, which is every 1.3 worker; for a worker that lists
  one, keeping the members of the announcement in effect until the worker lists them again only removes a
  window in which a restarting instance withdrew them from its siblings. The new descriptions of
  `CapabilityName`, of `announce` and of `resume` are not validation keywords.

Phase 3:

* *Child runs (section 10.11).* The capability `children` keeps its definition: its actions, events and members
  are those of 1.0, and no message schema accepts or rejects anything it did not. What 1.4 adds fills in
  behaviour that 1.0 to 1.3 left to the runtime, and no runtime offered `children` before (the reference runtime
  filtered it from its offer), so no host or controller observed another behaviour. The refusals use the code of
  1.0 for a `spawn` or `join` the runtime refuses (`validation_failed` in the event); `bound`, `limit`, `size`
  and the `reason` values are members of its free-form `data`, with the meanings phase 1 gave `bound`, `limit`
  and `size`. `reserved` is a new member of the free-form `data` of `budget_exceeded`, whose `limit` stays a
  name. Run IDs were always the runtime's choice and opaque to controllers. Cancelling the children of a run
  that ends, rather than only of one that is cancelled, concerns only children, which did not exist before.
  `usage` including the children's consumption makes the existing rule of section 10.8 visible in the result.
* *Revisions of a run and its descendants (section 10.10).* Extending the promise to descendants gives hosts and
  controllers more information and takes none away: within one run it is unchanged. The new description of
  `RevisionId` is not a validation keyword.
* *`spawn` and `join` in the journal (section 6.8.9).* `JournalEntry` and `JournalPending` are definitions of 1.4,
  which no message refers to; their `type` enums gain two values before 1.4 is released, so no released
  definition changes. A journal of the first two phases reads the same, and a script controller that does not
  negotiate `children` never writes such an entry. The step `mcp_call` of `journal-echo` is a test convention:
  it uses the actions `tool`, `input` and `model` as they are, and nothing on the wire changes.
* *Isolation (sections 4.3, 5.2, 10.12, 12 rule 6).* `isolation`, `tool` and `reason` are members added to the
  free-form `data` of `isolation_unavailable`, a code of 1.0 for exactly these situations. The description of
  `IsolationLevel` makes "filesystem and network containment" concrete without loosening it, and is not a
  validation keyword. By default the runtime accepts the level that a host or a remote worker declares, as 1.3
  did, so `not_contained` arises only where an operator's settings refuse such claims. **Borderline:** a process
  worker that declares a `sandbox` tool but needs the network, or writes outside its workspaces and its private
  temporary directory, worked in 1.3 and fails in 1.4. It follows its own declaration: 1.3 trusted the worker
  to contain itself, and 1.4 contains it. A tool that needs the network belongs in a worker that declares no
  `sandbox` tool.

Phase 4:

* *`run_info` (E1).* A new optional capability and the decide-request member it permits, used only when it is
  negotiated (section 3, first "allowed" bullet). Without it nothing changes (section 4, rule 5), and
  `DecideRequestBase` still rejects the member. Section 9's `options` is still not sent to a controller that did
  not negotiate `run_info`.
* *Capabilities per controller, and the worker capabilities `provide` and `artifacts` (E2).* New capability names
  of the kind *worker*, negotiated only between the runtime and a worker and governing only what the worker
  sends. A worker sends the new members only after the runtime listed `provide`, so a 1.3 runtime never sees
  them. `WorkerProvides` accepts everything it accepted before (section 4, "Schemas and fixtures"). A
  per-controller set applies only to controllers that declared one; the set of the connection is unchanged.
* *`provide` (E3).* A new operation permitted by a host capability the host opts into in its `hello` (section
  4, the paragraph on host capabilities); it permits only what the host sends. `hello` and `HostProvides` are
  unchanged, and a host that never sends `provide` sees no difference. A withdrawn item is missing for active
  runs, as an item a remote worker stops announcing already was in 1.3.
* *Served context builders and observers (E4).* The adapter capabilities `context:<name>` and
  `observer:<name>` were reserved for exactly this in 1.0, and the pattern of `AdapterCapability` already
  accepts them. A runtime sends such an `invoke` only to a peer that provided the item, which needs `provide`.
* *Artifacts of a call (E5).* All of it is permitted by the capability `artifacts` (kinds worker and host),
  which a 1.3 peer never lists, so it never sees a request it does not know. Section 2.2's "a worker sends no
  requests" and section 5.4's "only the runtime creates artifacts" remain true for every peer that does not
  negotiate it (section 4, rule 5). The HTTP paths are new paths; no existing path, status or body changes.
* *Structured output and media (E6).* The canonical chat shapes describe the free-form `args` and `value` of
  model calls (README section 7.7); they gained `Message.raw` the same way in 1.1. The runtime never sends a
  request that uses a chat feature to a provider that did not declare it, and a 1.3 provider declares none. A
  controller learns the features only through `run_info`, that is, from a 1.4 runtime. A controller that sends
  `structured` to a 1.3 runtime without asking gets what that runtime's adapter does with an unknown member, and
  must treat an output without `structured` as an error. `ContentBlock` and the content of `ToolResultBlock`
  accept more; every document they accepted keeps its meaning.
* *Error data (E7).* Members and values added to the free-form `data` of existing codes ("adding a member to the
  `data` object of an error").
* *`handshake: false` (E8).* The members that need `provide` could not be configured in 1.3, because the schema
  refused them; the rule says only what a 1.4 runtime does with a configuration a 1.4 schema accepts.
* *Fixtures (E9, E10).* Fixtures are added. The two invalid fixtures whose reasons are reworded keep their bytes
  and stay invalid (`ContentBlock`'s `oneOf` refuses the first, the unchanged `HostProvides` the second);
  section 4 asks that the change log name them, which it does. No valid fixture changes.
* *Decisions (E11)* are documentation; *`openapi.yaml` (E12)* gains new paths only.
* *The subreaper (section 10.12).* It describes what the reference runtime does on Linux beyond the guarantee of
  `process`, which is unchanged.

Revision 1.4 has two borderline readings: the nesting floor of phase 1, and the containment of process workers
that declare the isolation level `sandbox` (phase 3), after which such a worker runs contained by the runtime
instead of being trusted to contain itself.
