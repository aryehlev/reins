# Reins protocol, version 1

This document is the normative specification of the Reins wire protocol. Together with the JSON Schemas in
[`schema/`](schema) it is sufficient to implement a controller worker, a tool worker or a host in any language that
can read and write JSON. No Reins package is needed.

Reins is a headless SDK for building coding harnesses. A *host* application starts a task, a *controller* decides
what happens next, and *adapters* (models, tools, policies) do the work. The *runtime* sits in the middle: it owns
state, permissions, budgets, durability and the event log. The protocol has three contracts.

| Contract | Between | Purpose | Schema |
|---|---|---|---|
| 1 | host and runtime | Start, observe, steer and resume runs | [`host.schema.json`](schema/host.schema.json), [`events.schema.json`](schema/events.schema.json), [`config.schema.json`](schema/config.schema.json) |
| 2 | runtime and controller | `decide(input, state, event) → (next_state, action)` | [`controller.schema.json`](schema/controller.schema.json) |
| 3 | runtime and adapter | Invoke a named capability with a call ID, arguments, a deadline and scoped handles | [`adapter.schema.json`](schema/adapter.schema.json), [`model.schema.json`](schema/model.schema.json) |

Types used by more than one contract are defined once, in [`common.schema.json`](schema/common.schema.json).
Version rules are in [`VERSIONING.md`](VERSIONING.md).

## Contents

1. [Conventions](#1-conventions)
2. [Framing](#2-framing)
3. [Versions and capabilities](#3-versions-and-capabilities)
4. [Errors](#4-errors)
5. [Shared data types](#5-shared-data-types)
6. [Contract 2: runtime and controller](#6-contract-2-runtime-and-controller)
7. [Contract 3: runtime and adapter](#7-contract-3-runtime-and-adapter)
8. [Contract 1: host and runtime](#8-contract-1-host-and-runtime)
9. [Run configuration](#9-run-configuration)
10. [Execution semantics](#10-execution-semantics)
11. [HTTP mapping and remote workers](#11-http-mapping-and-remote-workers)
12. [Security rules](#12-security-rules)
13. [Implementing a worker from this document](#13-implementing-a-worker-from-this-document)
14. [Schemas, fixtures and validation](#14-schemas-fixtures-and-validation)
15. [Decisions recorded by this specification](#15-decisions-recorded-by-this-specification)

## 1. Conventions

The key words MUST, MUST NOT, REQUIRED, SHALL, SHALL NOT, SHOULD, SHOULD NOT, RECOMMENDED, MAY and OPTIONAL are to
be interpreted as described in [RFC 2119](https://www.rfc-editor.org/rfc/rfc2119) and
[RFC 8174](https://www.rfc-editor.org/rfc/rfc8174) when, and only when, they appear in capitals.

The schemas define the shape of every message. This document defines behaviour. If the two disagree about a shape,
the schema is authoritative and the disagreement is a defect of this document.

Terms used throughout:

| Term | Meaning |
|---|---|
| host | The application that embeds Reins. It owns the user experience and all authorization decisions. |
| runtime | The Reins engine. It may be linked into the host (Rust), run as a private child process, or be reached over HTTP. |
| controller | The function `decide(input, state, event) → (next_state, action)`. It selects the next action and the stopping condition. |
| adapter | Something the runtime invokes by name: a tool, a model provider, a policy, and from revision 1.4 a context builder or an observer. |
| worker | A process, other than the host, that serves controllers or adapters to the runtime. |
| peer | The other end of a connection. |
| run | One execution of a task. It has a run ID, a status, a controller state and an ordered event log. |
| step | One accepted decision of the controller. |
| revision | The number of decisions accepted so far in a run. It starts at 0. |
| effect | What an accepted action causes. Each has a stable effect ID. |
| call | One attempt to invoke an adapter. Each has a call ID. |
| pending request | An approval request or an input request that waits for the host. Not to be confused with a request *message*. |

Examples in this document that are preceded by a `fixture:` comment are exact copies of files under
[`fixtures/`](fixtures), and the member tables that are preceded by a `members:` comment list the members of
the named schema definition. `tools/validate.py` fails when a copy or a table drifts. Most fixture files are
pretty-printed for reading. On a pipe every message is a single line (section 2.1).

## 2. Framing

### 2.1 Lines

Over process pipes the protocol is [JSON Lines](https://jsonlines.org/).

1. A message is one JSON object ([RFC 8259](https://www.rfc-editor.org/rfc/rfc8259)) serialized on one line.
2. A sender MUST encode the line as UTF-8 without a byte order mark and MUST terminate it with a single line feed
   (U+000A). The JSON text MUST NOT contain a raw line feed or carriage return; inside strings they are written
   `\n` and `\r`.
3. A receiver MUST split the stream on the byte 0x0A only. It MUST NOT use a line-splitting routine that also
   splits on U+2028, U+2029, U+0085 or other characters, because those may appear unescaped inside strings.
   A receiver MUST tolerate a carriage return directly before the line feed.
4. A sender MUST NOT send empty lines. A receiver SHOULD ignore a line that is empty or holds only JSON whitespace.
5. A line, including its line feed, MUST NOT be longer than 16 MiB (16 777 216 bytes). A receiver MUST accept
   lines up to that size. Larger content travels as an artifact reference (section 5.4).
6. A sender MUST flush after every line.
7. A sender MUST NOT send an object with two members of the same name. A receiver SHOULD reject such a line as
   malformed.

A line that is not valid UTF-8, is not a JSON text, is not a JSON object, or exceeds the size limit is
*malformed*. Section 2.7 says what a receiver does with it. The files under
[`fixtures/malformed/`](fixtures/malformed) are lines that a receiver MUST NOT accept as a message.

### 2.2 Message classes

Every message carries the member `v` with the protocol major version, which is `1`. There are four classes.

| Class | Has `op` | Has `id` | Payload | Answered |
|---|---|---|---|---|
| Request | yes | yes | members defined per `op` | by exactly one reply |
| Reply | no | yes, the `id` of the request | exactly one payload form, see below | never |
| Stream item | no | yes, the `id` of the request | `delta` | never |
| Notification | yes | see below | members defined per `op` | never |

A reply carries exactly one of four payload forms:

| Form | Members | Answers |
|---|---|---|
| result | `result` | every host operation, and `hello` in both directions |
| decision | `state` and `action`, optionally `emit` | `decide` |
| value | `value`, optionally `evidence` | `invoke` |
| error | `error` | any request |

Stream items exist only for `invoke`: zero or more may precede the final reply of that request.

Version 1 has three notifications, and only the runtime sends them: `event` and `end` belong to a subscription
and have no `id`; `cancel` carries the `id` of the in-flight request it asks the receiver to stop. None is answered.

One exception keeps the smallest possible controller simple: a `decide` request MAY omit `op` when it has the
member `event`. The runtime always sends `"op":"decide"`. A controller worker MUST accept both forms.

A receiver classifies a parsed object as follows.

* The runtime: an object with `op` is a request. An object without `op` is a stream item if it has `delta`, and
  a reply otherwise.
* A worker or a host: an object with `op` equal to `event`, `end` or `cancel` is a notification; an object with
  any other `op` is a request. An object without `op` that has `event` is a `decide` request. For a host, any
  other object without `op` is a reply to a request the host sent. A worker sends no requests, except the
  requests of the worker capability `artifacts` (section 7.10, revision 1.4): for a worker that negotiated it,
  such an object is the reply to one of its requests; for any other worker it is invalid and the worker answers
  `invalid_message`. A runtime that did not negotiate `artifacts` with a worker answers a request from it with
  `unsupported_capability` and `data.capability` `artifacts`.

The word `cancel` therefore names two different messages, distinguished by who sends them. Sent by a host to the
runtime it is the host operation of section 8.8, a request with `params`. Sent by the runtime it is the
notification of section 7.5, without `params`.

<!-- fixture: fixtures/valid/host/ResumeRequest/minimal.json -->
```json
{
  "v": 1,
  "id": "r1",
  "op": "resume",
  "params": {
    "run": "run_42"
  }
}
```

<!-- fixture: fixtures/valid/host/ResumeReply/awaiting-approval.json -->
```json
{
  "v": 1,
  "id": "r1",
  "result": {
    "run": "run_42",
    "status": "awaiting_approval",
    "seq": 19
  }
}
```

<!-- fixture: fixtures/valid/adapter/InvokeDelta/text.json -->
```json
{
  "v": 1,
  "id": "call_11",
  "delta": {
    "text": "Here is"
  }
}
```

<!-- fixture: fixtures/valid/adapter/CancelNotification/cancel-call.json -->
```json
{
  "v": 1,
  "op": "cancel",
  "id": "call_7"
}
```

### 2.3 Connections and correlation

A connection is a pair of ordered byte streams, one per direction. Over pipes a worker reads requests on its
standard input and writes replies on its standard output; a runtime started by a host does the same towards the
host. Standard error is a diagnostic channel: the peer MAY log it and MUST NOT parse it. A process MUST NOT write
anything but protocol lines to its standard output. When its input reaches end of file a worker or runtime MUST
stop accepting work and exit promptly.

`id` correlates a reply and its stream items with a request. Identifiers are scoped per direction of one
connection: a host's request `"id":"h1"` and a runtime's request `"id":"h1"` on the same pipe are unrelated.
A sender MUST NOT reuse the `id` of a request on the same connection.

Requests are multiplexed. A sender MAY have several requests in flight, and replies MAY arrive in any order.
Stream items of one request arrive in the order they were sent and before its final reply. Exactly one reply
closes a request. Anything that later arrives with that `id` is handled as section 10.7 describes.

### 2.4 Identifiers and names

An identifier is an opaque string of 1 to 200 printable ASCII characters (U+0021 to U+007E; no space, no control
character). Receivers MUST NOT parse identifiers or derive meaning from them. The different kinds (run, pending
request, call, effect, signal, subscription, artifact, workspace, workspace revision) are listed in
[`common.schema.json`](schema/common.schema.json).

One convention is fixed because it makes logs readable: the runtime SHOULD form the `id` of a `decide` request
as `<run>/<revision>`. Controllers and hosts still MUST treat it as opaque.

A name identifies a controller, tool, model role, model provider, policy, worker, evidence item or custom event.
Names match `^[A-Za-z0-9_][A-Za-z0-9_.-]{0,127}$`. Names and identifiers are ASCII so that they survive every
log, URL, header and database key unchanged. Content is not restricted in this way (section 2.6).

### 2.5 Strictness, extension members and free-form slots

The schemas are closed: an object MUST NOT contain a member its schema does not define. Three kinds of object
additionally accept *extension members*, whose names start with `x_`:

1. the top-level object of every message,
2. every host-facing event object,
3. the top-level object of the run configuration.

A receiver MUST ignore an extension member it does not understand and MUST NOT fail because of one. A sender MUST
NOT rely on a peer acting on an extension member. Extension members never carry credentials (section 12).
Nested objects are closed without exception.

Free-form JSON is permitted only in designated payload slots:

| Slot | JSON type | Where |
|---|---|---|
| `input` | any value | task input; signal input; child input |
| `state` | object | controller state |
| `args` | object | action arguments; invoke arguments |
| `value` | any value | results of effects, invoke replies, input responses |
| `output` | any value | output of `finish` |
| `data` | object in an error, any value elsewhere | error details; evidence details; custom event payload |
| `options` | object | configuration options |
| `delta` | any value | stream items |

The protocol never interprets the content of a free-form slot, with the exceptions stated explicitly in this
document (`args` are validated against a tool's `input_schema`, for example).

How deeply a free-form value may nest is set by section 12, rule 8: a runtime accepts at least 100 levels
(controller `state` 112) and MAY refuse a deeper value where it enters (revision 1.4). The `schema` of an
`input` action is bounded the same way, and a `delta` deeper than 100 levels MAY be dropped.

### 2.6 Strings and numbers

Strings are sequences of Unicode scalar values. Every scalar value is legal in a free-form slot, in any Unicode
plane, including combining marks, right-to-left text and format characters. A sender MAY write characters
directly as UTF-8 or as JSON escapes; characters outside the Basic Multilingual Plane are escaped as a surrogate
pair. The two spellings are the same string. A sender MUST NOT emit an unpaired surrogate escape.

A line that holds one anyway (`"\ud83d"` alone, as `JSON.stringify` writes for half of a pair) is still a JSON
text, so it is not malformed (section 2.1), but the string it spells is not a sequence of scalar values. A receiver
that can read the message's `id` rejects the message at step 7 of section 2.7 with `invalid_message`, `data.path`
pointing at the string (at the object, when the escape is in a member name): a request gets an error reply, a
reply or stream item fails its request, and the connection stays open. An unpaired escape in the `id` itself
leaves no `id` to read: a failure of step 2. The runtime does this on every connection; a host or worker that
cannot read such a line MAY treat it as a fault of the connection.

Implementations MUST preserve strings exactly: they MUST NOT normalize (NFC, NFD or otherwise), trim, change
case or reorder them, and they compare strings code point by code point. `"é"` and `"é"` are different
strings. A stream of text deltas MAY split a user-perceived character between two deltas, but never a code point.

Integers MUST be within ±(2^53 − 1) so that every JSON implementation represents them exactly. Durations are
integers in milliseconds and end in `_ms`. Points in time are [RFC 3339](https://www.rfc-editor.org/rfc/rfc3339)
strings and SHOULD be in UTC.

### 2.7 Validation and what to do with bad input

The runtime validates every inbound message against the schemas and never sends a member or a type outside the
negotiated capability set (section 3). Workers and hosts SHOULD validate inbound messages; at minimum they MUST
perform the checks of this section that apply to them.

A receiver examines an inbound line in this order and stops at the first failure.

| Step | Check | On failure |
|---|---|---|
| 1 | The line is well-formed (section 2.1). | No reply is possible. See below. |
| 2 | A string `id` can be read, unless the object is an `event` or `end` notification. | No reply is possible. See below. |
| 3 | `v` is a version the receiver speaks. | `unsupported_version` |
| 4 | For a request: `op` is known to the receiver. | `unsupported_op` |
| 5 | For a reply or stream item: `id` belongs to a request that is in flight. | Section 10.7 |
| 6 | Capability checks (section 3.3): action type, then gated members. | `unsupported_action`, `unsupported_capability` |
| 7 | The message validates against its schema. | `invalid_message` |

A failure at step 3, 4, 6 or 7 of a *request* is reported with an error reply to that request. A failure of a
*reply* cannot be answered; the receiver treats the request as failed with that code. For a `decide` reply this
fails the run (section 6.5); for an `invoke` reply it fails the effect.

A failure at step 1 or 2 is a fault of the connection, because the receiver cannot tell which request the line
belonged to. The receiver MUST discard the line, MUST NOT act on any part of it, and SHOULD describe the problem
on its diagnostic channel. In addition the runtime MUST fail every request it has in flight on that connection
with `invalid_message` and close the connection; a host or worker MAY close the connection. Whether the runtime
sends a `cancel` notification (section 7.5) for such a request before it closes the connection is not specified:
it MAY, and a peer MUST NOT rely on receiving one. A closed connection does not lose runs: their state is in the
store (section 10.3).

## 3. Versions and capabilities

### 3.1 The member `v`

`v` is the protocol major version. It changes only when a change is breaking; [`VERSIONING.md`](VERSIONING.md)
defines what that means. Everything that is added without breaking is a named *protocol capability* that two
peers negotiate. A receiver that gets a message with a `v` it does not speak MUST answer `unsupported_version`
(when the message is a request) and MUST NOT process the message.

<!-- fixture: fixtures/valid/common/ErrorReply/unsupported-version.json -->
```json
{
  "v": 1,
  "id": "hello",
  "error": {
    "code": "unsupported_version",
    "message": "protocol version 2 is not supported",
    "data": {
      "received": 2,
      "supported": {
        "min": 1,
        "max": 1
      }
    }
  }
}
```

### 3.2 Handshake

The first exchange on a connection is `hello`. It fixes the protocol version and the capability set of the
connection. Who sends it depends on the contract:

* the host sends `hello` to the runtime (section 8.2);
* the runtime sends `hello` to a worker (section 7.2), unless the worker is configured with `handshake: false`.

The side that receives `hello` sends no request of its own before its reply: what a runtime asks the host for a
run it recovers comes after it.

Both sides state the range of versions they speak as `protocol: {min, max}`. The responder selects the highest
version in both ranges and returns it as `protocol`; if the ranges do not overlap it replies
`unsupported_version` with `data.supported` set to its own range. Both sides list the protocol capabilities they
support. The *negotiated capability set* of the connection is

    base ∪ (capabilities of the request ∩ capabilities of the reply)

where base is `model`, `tool`, `finish`, `fail`. The base capabilities are always negotiated, whether a peer
lists them or not. A peer SHOULD list them anyway. A receiver MUST ignore capability names it does not know;
this is how a newer peer offers features to an older one.

A controller that a host or a worker serves MAY declare the capabilities it handles
(`ProvidedController.capabilities`, section 7.2), once the runtime has listed `provide` (section 3.3): a host
in `provide` (section 8.15), a process worker in its `hello` result, a remote worker in an announcement
(section 11.6). The set that governs the runs of such a controller is

    base ∪ (capabilities the controller declares ∩ capabilities the runtime listed in that negotiation)

It may contain capabilities the connection did not negotiate. A peer that declares per-controller sets SHOULD
offer in its `hello` only the capabilities that every controller it serves handles, so that a runtime without
`provide` governs every controller by a set each of them handles. A controller without `capabilities` keeps
the set of the connection or announcement. Revision 1.4.

So that a mismatch can always be reported, the `hello` request is framed with `v` set to the lowest version
its sender speaks (`protocol.min`). Its reply is framed with the selected version, and an
`unsupported_version` reply with the highest version the responder speaks. Every later message on the
connection carries the selected version. With only version 1 in existence all of these are `1`.

### 3.3 Protocol capabilities of version 1

| Capability | Kind | What it permits |
|---|---|---|
| `model` | base | Action `model`; event `model`. |
| `tool` | base | Action `tool`; event `tool`. |
| `finish` | base | Action `finish`. |
| `fail` | base | Action `fail`. |
| `input` | optional | Action `input`; event `input`. |
| `checkpoint` | optional | Action `checkpoint`; event `checkpoint`. |
| `signal` | optional | Member `signals` of the decide request. The host operation `signal` requires it of the run's controller. |
| `emit` | optional | Member `emit` of the decide reply. |
| `children` | optional | Actions `spawn` and `join`; events `spawn` and `join`. |
| `verify` | optional | Event `finish`, which reports a `finish` that the verification gate rejected. Without it such a run fails. |
| `workspaces` | optional | Member `workspace` of the `tool` and `finish` actions. |
| `budget` | optional | Member `budget` of the decide request. |
| `deadline` | optional | Member `deadline_ms` of the decide request. Added in revision 1.4. |
| `run_info` | optional | Member `run_info` of the decide request: the run's tools, its model roles' chat features, `verify`, `grants` and the controller's `options` (section 6.1). Added in revision 1.4. |
| `remote_workers` | host | Worker entries of kind `remote` in the run configuration of `start` (sections 9 and 11.6). Added in revision 1.3. |
| `worker_policies` | host | A policy of kind `worker` in the run configuration of `start`, and `provides.policies` in a worker entry with `handshake: false` (sections 7.8 and 9). Added in revision 1.4. |
| `durable_leases` | worker | A lease of a call of a tool that is not idempotent survives a restart of the runtime (section 11.6). Added in revision 1.4. |
| `policies` | worker | Member `policies` of the worker's `provides`, and policy queries (`invoke` with `capability` `policy:<name>`) to that worker (sections 7.2 and 7.8). Added in revision 1.4. |
| `provide` | host | The host operation `provide` (section 8.15). Added in revision 1.4. |
| `provide` | worker | The members `capabilities` of a controller item, `features` of a model item, and `context_builders` and `observers` in the worker's `provides` (sections 7.2, 7.9 and 11.6). Added in revision 1.4. |
| `artifacts` | host | The host operation `put_artifact` for an `invoke` in flight on the host connection (sections 7.10 and 8.16). Added in revision 1.4. |
| `artifacts` | worker | The worker requests `artifact` and `put_artifact`, and the lease steps `artifact_read` and `artifact_put` (sections 7.10 and 11.6). Added in revision 1.4. |

The capability set that governs a run is the one negotiated with whoever serves the run's controller: the
controller's own set when it declared one (section 3.2, revision 1.4), otherwise the set of the worker's
connection or announcement, or of the host's connection for a host-provided controller. A controller built into
the runtime supports every capability. `provide` and `artifacts` exist as a host and as a worker capability:
the kind is the connection's, so a host's `provide` permits the host operation and a worker's `provide` the
members of the worker's `provides`.

A capability of kind *host* is negotiated only in the `hello` of a host connection (section 8.2), by the same
rule, and governs only what the host may send in its own requests. The runtime never offers it to a worker, it
is not part of the set that governs a run, and a peer that does not know it ignores it like any unknown name.
Over HTTP, where a host sends no `hello`, every host capability is in effect (section 11.4). A `start` on a
pipe whose configuration needs a host capability that was not negotiated fails with `unsupported_capability`
and `data.capability` its name.

A capability of kind *worker* (revision 1.4) is negotiated only between the runtime and a worker, by the same
rule: in the worker's `hello` (section 7.2), or in the announcement of a remote worker and its response
(section 11.6). It governs what the runtime and that worker exchange about the worker itself: what the worker
says it serves, and the requests the runtime may then send it. The runtime never offers it to a host, it is not
part of the set that governs a run, and a peer that does not know it ignores it like any unknown name.

Rules for the runtime:

* It MUST NOT send an event type or a member that requires a capability outside the negotiated set.
* When a decide reply proposes an action whose `type` is not a string it knows, or requires a capability that
  was not negotiated, it MUST reject the reply with `unsupported_action` (`data.type` holds the type).
* When a decide reply carries a member that requires a capability that was not negotiated (`emit`, or
  `workspace` on an action), it MUST reject the reply with `unsupported_capability` (`data.capability`).
* When a host calls `signal` for a run whose controller did not negotiate `signal`, it MUST reply
  `unsupported_capability`.

The schemas describe the full version 1 vocabulary. Two additional definitions, `DecideRequestBase` and
`DecideReplyBase`, describe exactly what is legal when only the base capabilities are negotiated. A minimal
controller needs nothing else.

### 3.4 Workers without a handshake

A worker configured with `handshake: false` never receives `hello`. The connection speaks version 1 with the
base capabilities only, and what the worker provides is taken from the run configuration (section 9). This
exists so that a filter program with no notion of a session, such as a `jq` script, can be a controller.
Nothing is negotiated, so no worker capability is in effect: the runtime takes the names of what the
configured `provides` lists and ignores the members that require `provide` (a controller's `capabilities`, a
model's `features`, `context_builders` and `observers`; revision 1.4).

## 4. Errors

### 4.1 The error object

<!-- members: schema/common.schema.json#/$defs/Error -->
| Member | Type | Required | Meaning |
|---|---|---|---|
| `code` | ErrorCode | yes | Error code: a member of the closed version 1 registry, or an application-defined code starting with `x_` (permitted only in `fail` actions and in errors returned by tools and model adapters). |
| `message` | string | yes | Human-readable explanation. It MUST NOT contain credentials. |
| `retryable` | boolean | no | True when repeating the same request may succeed. Absent means false. |
| `data` | object | no | Machine-readable details. Members defined per code in the specification; otherwise free-form. |

An error reply is `{"v":1,"id":<id of the request>,"error":<error>}`. The same object appears wherever a failure
is reported: in controller events, in host-facing events, in results and in `fail` actions.

`message` is for people. Programs MUST branch on `code`, and on the members of `data` this section defines,
never on `message`.

### 4.2 Registry

The registry is closed in version 1: no other code is valid, except application-defined codes (section 4.4).
"Retry" says whether sending the same thing again can help; "as flagged" means the emitter sets `retryable`.

| Code | Meaning | Emitted by | Retry |
|---|---|---|---|
| `invalid_message` | The message is malformed, has a wrong type, a missing or unknown member, or more than one payload form. | any receiver | no |
| `unsupported_version` | `v` is not spoken by the receiver, or the `hello` ranges do not overlap. | any receiver | no |
| `unsupported_op` | The receiver does not know the `op`. | any receiver of requests | no |
| `unsupported_action` | A decision proposes an action type that is unknown or not negotiated. | runtime | no |
| `unsupported_capability` | Something requires a protocol capability that was not negotiated, or an `invoke` names an adapter capability the receiver does not provide. | runtime, workers, hosts | no |
| `mismatched_reply` | A reply's `id` matches no request that is in flight or was closed by a deadline or a cancellation. | runtime | no |
| `not_found` | A run, pending request, subscription, artifact, tool, model role, controller, worker or workspace does not exist. | runtime | no |
| `conflict` | The operation does not fit the current state: the run ID is taken, the run is in a final state, `hello` is missing or repeated, or another process owns the run. | runtime | no |
| `stale_revision` | A workspace operation was based on a revision or a file hash that is no longer current. | runtime, workspace tools | no; read again and propose anew |
| `request_not_pending` | `resolve` names a request that is no longer pending, and the response is not a repetition of the recorded one. | runtime, to hosts | no |
| `already_resolved` | `resolve` repeats the response that was already recorded. | runtime, to hosts | no; treat as success |
| `request_expired` | A pending request reached its deadline. The action did not run. | runtime, to controllers | no; a new proposal creates a new request |
| `request_invalidated` | Something an approval was bound to changed. The action did not run. | runtime, to controllers | no; a new proposal creates a new request |
| `denied` | Policy, the grants or the host refused the action. Final for that exact action in that run. | runtime, to controllers | no |
| `budget_exceeded` | A limit of the run was reached. | runtime | no |
| `deadline_exceeded` | A request was not answered within its deadline. | runtime | as flagged |
| `cancelled` | The work stopped because the run or the call was cancelled. | runtime, workers | no |
| `isolation_unavailable` | The tool requires an isolation level this runtime cannot provide here. | runtime | no |
| `validation_failed` | Content failed a declared schema or a semantic check. | runtime, adapters | no |
| `verification_failed` | `finish` was rejected: required evidence is missing for the candidate revision. | runtime | no; produce the evidence, then finish again |
| `tool_failed` | The tool ran and failed, or its adapter broke. | tool adapters, runtime | as flagged |
| `model_failed` | The model adapter could not produce output. | model adapters, runtime | as flagged |
| `controller_failed` | The controller did not produce an acceptable decision. The run fails. | runtime | no |
| `unknown_outcome` | An effect that is not idempotent started, its result was not recorded, and reconciliation could not determine what happened. | runtime, to controllers | no; MUST NOT be retried blindly |
| `lease_expired` | A remote worker used a lease that is no longer valid. | runtime (HTTP) | no |
| `unauthorized` | The transport credentials are missing or invalid, or the identity may not perform the operation. | runtime (HTTP) | no |
| `blocked` | The controller gave up. Conventional code of a `fail` action. | controllers | no |
| `internal` | An unexpected failure inside the emitter. | any | as flagged |

### 4.3 Members of `data`

`data` is free-form except for the members below, which an emitter MUST provide in the stated form when it
provides them at all, and SHOULD provide whenever it has the information.

| Code | Member | Content |
|---|---|---|
| `invalid_message` | `path`, `reason`, `limit`, `bound`, `size` | JSON Pointer to the offending member. Over HTTP (section 11.3) `reason` is `content_type`, `not_json` or `too_large`, and `limit` is the size limit in bytes for `too_large`. `reason` `too_deep` (revision 1.4): a free-form value nests deeper than the runtime accepts (section 12, rule 8); `limit` is the number of levels and `path` points to the first array or object nested too deeply. A `provide` that would exceed a bound of the runtime (section 8.15; revision 1.4) has `reason` `too_large`, `limit` the bound, `bound` its setting and `path` the kind. |
| `unsupported_version` | `received`, `supported` | The `v` that was received; `{min, max}` of the emitter. |
| `unsupported_op` | `op` | The unknown `op`. Over HTTP, the method and path that match no operation (section 11.3). |
| `unsupported_action` | `type` | The action type. |
| `unsupported_capability` | `capability` | The protocol capability or adapter capability name. |
| `not_found` | `run`, `request`, `ref`, `tool`, `sub`, `controller`, `revision`, `workspace` | Whichever identifies what was not found. `controller` is the controller a `decide` named that the worker or host does not provide (section 13). `revision` is a revision a tool cannot reach, for example one of another run whose workspace had another `root`, and `workspace` a workspace that a `tool` action names and the run does not have or has discarded (section 10.10; revision 1.4). |
| `conflict` | `reason`, `run`, `status`, `retry_after_ms`, `invoke`, `lease` | `reason` is `hello_required`, `hello_repeated`, `run_exists`, `run_final`, `run_owned` or (revision 1.4) `not_in_flight`; `status` is the run status for `run_final`. `retry_after_ms`, for `run_owned`: milliseconds until the owning process's lease expires as this runtime sees it; absent when unknown (section 10.3; revision 1.4). `not_in_flight`: an `artifact` or `put_artifact` names an `invoke` or `decide` that is not in flight on that connection, or one that does not allow it, for example a `put_artifact` during a `decide` (section 7.10); `invoke` is the id it named, and over HTTP `lease` the lease. |
| `stale_revision` | `expected`, `actual`, `paths` | Revision IDs; the paths whose hashes differ. |
| `request_not_pending` | `state` | `resolved`, `expired` or `invalidated`. REQUIRED. |
| `denied` | `source`, `request`, `rule`, `reason`, `path` | `policy`, `host`, `grants`, `previous` or `settings`; the request ID for `host`; the rule index for `policy`; for `settings`, `reason` is one of `endpoint_not_allowed`, `key_env_not_allowed`, `env_not_allowed`, `process_workers_not_allowed`, `remote_worker_not_allowed`, and `path` points into the params of `start` (section 8.3; revision 1.4). |
| `budget_exceeded` | `limit`, `max`, `used`, `reserved` | `max_steps`, `max_tokens`, `max_elapsed_ms` or `max_cost_usd`. `limit` is REQUIRED. This is the one code whose `limit` is a name, not a number (see below). `reserved` (revision 1.4): the part of `used` that the run holds in reserve for its children that have not ended (section 10.8). |
| `deadline_exceeded` | `deadline_ms` | The deadline that passed. |
| `isolation_unavailable` | `isolation`, `tool`, `reason` | The level a tool requires; the tool; and (revision 1.4) why the level is not provided: `machine` (it is not available on this machine), `not_contained` (the process that serves the tool is not contained at that level, section 10.12) or `workspace` (the kind of workspace a `start` asks for is not available, section 8.3; `isolation` and `tool` are then absent). |
| `validation_failed` | `stage`, `path`, `reason`, `limit`, `bound`, `size`, `file`, `feature` | `stage` is `input`, `output`, `response` or `config`. `path` is a JSON Pointer into what failed: the tool's arguments, its output, the response, and for `config` the params of `start`, so that it starts with `/config`, as on both transports (protocol 1.3). `reason` (revision 1.4) is `too_deep` (a value nests deeper than `limit` levels; section 12, rule 8), `evidence_limit` (a tool's evidence exceeds a bound of section 5.3) or `too_large` (a value exceeds a size bound of the runtime); an applier of a verified diff (section 5.6) refuses with `bad_format`, `bad_path`, `not_regular` or `digest_mismatch`, or with a reason of its own for a limit of its own or of its platform (the appliers of this repository use `too_large` with `limit` and `size`, `links_unsupported` and `windows_name`), and `file` is then the workspace path concerned, `/`-separated; a tool asked to discard the default workspace refuses with `default_workspace` (section 10.10) (revision 1.4). For a `spawn` or a `join` (sections 6.2 and 10.11; revision 1.4), `stage` is `input`, `path` points into the action, and `reason` is one of `duplicate_key`, `grant_not_held`, `unknown_controller`, `budget`, `fan_out` and `run_exists` (`spawn`) or `not_a_child`, `already_joined` and `too_large` (`join`). Revision 1.4 also adds: `too_large` with `limit`, `bound` and `size` for a `run_info` over `controllers.run_info_bytes` (at `start`, `stage` `config` and `path` `/config/tools`; section 6.1), an artifact over `artifacts.put_bytes`, `artifacts.call_bytes` or `artifacts.run_bytes` (section 7.10) and media over `media.item_bytes` or `media.call_bytes` (section 7.7); `too_many` with `limit` and `bound` for puts over `artifacts.call_puts` and reads over `artifacts.call_reads` (section 7.10) and context items over `context.items` (section 7.9); and `unsupported_feature` with `feature`, the chat feature (section 7.7) that a model call uses and its role's bindings do not all declare (`stage` `input`, `path` the member or block that uses it). With `budget`, `bound` is the member of `Budget` and `limit` the largest value the parent could give; with `fan_out`, `bound` names the bound of the runtime that the `spawn` exceeds, `limit` is its value and `size` the number the `spawn` would reach; with `too_large`, `limit` and `size` are bytes. A child whose `finish` output is larger than the runtime accepts fails with `controller_failed`, whose `cause` is `validation_failed` with `stage` `output`, `path` `/output`, `reason` `too_large`, `limit` and `size`. |
| `verification_failed` | `missing`, `revision` | Evidence names that lack a passing item; the candidate revision. `missing` is REQUIRED. |
| `controller_failed`, `tool_failed`, `model_failed` | `cause` | The error object that caused it, when there is one. |
| `controller_failed` | `reason`, `limit`, `bound`, `size` | `reason` `result_too_large` (revision 1.4): the result of an accepted `finish`, or the failure a controller gave (a `fail` action or an error reply to `decide`), would not fit in one message (section 8.10). |
| `tool_failed`, `model_failed` | `reason`, `limit`, `path` | `reason` `too_deep` (revision 1.4): the `data` of an error reply of a tool, a model adapter or a context builder nests deeper than `limit` levels (section 12, rule 8); `path` points into that error (`/data/…`) and `cause` is the error without its `data`. |
| `model_failed` | `reason` | `no_structured_output` (revision 1.4): the request had `structured` and the output has none (section 7.7). |
| `unknown_outcome` | `effect`, `cause` | The effect whose outcome is unknown; the error that interrupted the call, when there is one (section 10.3; revision 1.4). |
| `tool_failed` | `missing` | What a call lacked (section 7.6, obligation 3): the effect classes its workspace handle does not grant, or `["workspace"]` when it has no usable workspace handle. |
| `lease_expired` | `reason`, `lease` | `unknown`, `answered` or `expired` (section 11.6); the lease. |
| `unauthorized` | `reason` | `token_missing`, `token_invalid`, `not_permitted` or `identity_not_allowed` (section 11.2). |

**Limits** (revision 1.4). For `invalid_message`, `validation_failed`, `controller_failed`, `model_failed` and
`tool_failed`, `data.limit` is always a number: bytes, a count or levels, as the `reason` says. `data.bound`
names the bound when more than one bound can produce the same `reason`: the path of a runtime setting (for
example `results.result_bytes`, section 8.10) or the member of `Budget` for a budget. `data.size` is the
measured value, when there is one. `budget_exceeded` keeps the shape of revision 1.0, in which `limit` names the
budget and `max` and `used` are the numbers.

### 4.4 Application-defined codes

A controller in a `fail` action, and a tool or model adapter in an error reply, MAY use a code of its own. Such a
code MUST match `^x_[a-z0-9_]{1,62}$`. The runtime passes it through unchanged to events and results. No other
party may introduce codes.

To keep a broken or hostile adapter from imitating a decision of the runtime, the runtime restricts what an
adapter's error reply can turn into:

* From a tool it passes through `tool_failed`, `validation_failed`, `stale_revision`, `not_found`, `cancelled`,
  `isolation_unavailable`, `internal` and `x_` codes. Any other code is delivered to the controller as
  `tool_failed` with the original error in `data.cause`.
* From a model adapter it passes through `model_failed`, `validation_failed`, `cancelled`, `internal` and `x_`
  codes. Any other code is delivered as `model_failed` with the original error in `data.cause`.

<!-- fixture: fixtures/valid/common/ErrorReply/application-code.json -->
```json
{
  "v": 1,
  "id": "call_3",
  "x_trace": "4bf92f35",
  "error": {
    "code": "x_corpus_missing",
    "message": "the baseline corpus has not been captured yet"
  }
}
```

## 5. Shared data types

All of these are defined in [`common.schema.json`](schema/common.schema.json).

### 5.1 Usage

<!-- members: schema/common.schema.json#/$defs/Usage -->
| Member | Type | Required | Meaning |
|---|---|---|---|
| `steps` | integer ≥ 0 | yes | Accepted decisions. |
| `input_tokens` | integer ≥ 0 | yes | Input tokens of all model calls. |
| `output_tokens` | integer ≥ 0 | yes | Output tokens of all model calls. |
| `cost_usd` | number ≥ 0 | yes | Cost in US dollars; 0 when the providers report no price. |
| `elapsed_ms` | integer ≥ 0 | yes | Active time in milliseconds. Time spent waiting for approval or input is not counted. |

A model call reports its own consumption as `ModelUsage`: `input_tokens` and `output_tokens` (required), and
optionally `cache_read_tokens`, `cache_write_tokens`, `reasoning_tokens` and `cost_usd`. The input counts do not
overlap: `input_tokens` counts the input tokens the provider processed without its cache, tokens served from a
cache are counted only in `cache_read_tokens` and tokens written to a cache only in `cache_write_tokens`, so the
whole input of a call is the sum of the three. `reasoning_tokens` is part of `output_tokens`. A run's
`input_tokens`, and with it the `max_tokens` budget, sums the calls' `input_tokens` as reported: cached input
does not count against `max_tokens`, and `cost_usd` covers it when the adapter knows the price.

### 5.2 Tool specification

<!-- members: schema/common.schema.json#/$defs/ToolSpec -->
| Member | Type | Required | Meaning |
|---|---|---|---|
| `name` | Name | yes | Name of a controller, tool, model role, model provider, policy, worker, evidence item or custom event: 1 to 128 characters from A-Z a-z 0-9 _ . - and not starting with . or -. |
| `description` | string | yes | What the tool does. It may be shown to a model. |
| `input_schema` | JsonSchema | yes | Schema the arguments are validated against before the call. |
| `output_schema` | JsonSchema | no | Schema the value is validated against after the call. |
| `effects` | EffectClasses | yes | Every side-effect class the tool can cause. Empty for a pure tool. |
| `idempotent` | boolean | yes | True when executing the same call again is harmless. The runtime never blindly repeats a call to a tool that declares false. |
| `isolation` | IsolationLevel | no | Absent means `none`. `none`: the tool may run inside a trusted process. `process`: a separate process with a scrubbed environment, its own process group, a deadline and output caps, ended with the runtime. `sandbox`: also no network, its own process namespace, and a file system that is read-only outside the call's workspace and a private temporary directory, with the home directory hidden. Section 10.12 says who provides each level (revision 1.4). |
| `path_args` | array of string | no | JSON Pointers into `args`, each to a string or an array of strings that holds a workspace-relative path the call touches: the paths P of section 10.4. Absent: the runtime cannot tell which paths a call touches. |

`effects` uses the side-effect classes that policy reasons about: `fs.read`, `fs.write`, `exec`, `net`, `model`.
`input_schema` and `output_schema` are JSON Schema draft 2020-12 documents. They MUST be self-contained: the
runtime never fetches a schema over the network.

`path_args` (protocol 1.3) lets a tool that no runtime knows, such as a worker's, say which paths a call
touches. Each member is a JSON Pointer ([RFC 6901](https://www.rfc-editor.org/rfc/rfc6901)) into the
arguments, which the runtime has already validated against `input_schema`. P is the set of every string a
pointer resolves to and of every string in an array one resolves to; a pointer that resolves to nothing adds
nothing. If a pointer resolves to anything else, P is unknown for that call. P is then what policy rules with
`paths` match (section 10.4) and what `approval.requested` and the policy query carry as `paths`. Every path in
P MUST be relative, use `/` separators and have no empty, `.` or `..` segment; a call whose P breaks that fails
with `validation_failed` before policy is consulted, so that a path cannot leave the workspace or slip past a
glob. A tool without `path_args` cannot tell P: rules with `paths` do not match its calls, and its approval
requests carry no `paths`. A runtime's built-in tools can tell P without `path_args`. The runtime SHOULD also
refuse a call of such a tool with `validation_failed` before policy is consulted when the arguments alone show
that it cannot succeed, such as a patch that is not a diff: P is unknown for it, so policy would answer `denied`
or ask for an approval where the model needs to know what is wrong with its patch.

<!-- fixture: fixtures/valid/common/ToolSpec/path-args.json -->
```json
{
  "name": "docs.edit",
  "description": "Replace the text of one document and of the documents it links to.",
  "input_schema": {
    "type": "object",
    "properties": {
      "path": {
        "type": "string"
      },
      "linked": {
        "type": "array",
        "items": {
          "type": "string"
        }
      },
      "text": {
        "type": "string"
      }
    },
    "required": [
      "path",
      "text"
    ],
    "additionalProperties": false
  },
  "effects": [
    "fs.read",
    "fs.write"
  ],
  "idempotent": true,
  "path_args": [
    "/path",
    "/linked"
  ]
}
```

<!-- fixture: fixtures/valid/common/ToolSpec/parity.json -->
```json
{
  "name": "parity",
  "description": "Run the Go and the Rust implementation on the same corpus and compare their outputs.",
  "input_schema": {
    "type": "object",
    "properties": {
      "package": {
        "type": "string"
      },
      "baseline": {
        "type": "string"
      }
    },
    "required": [
      "package",
      "baseline"
    ],
    "additionalProperties": false
  },
  "output_schema": {
    "type": "object",
    "properties": {
      "passed": {
        "type": "boolean"
      }
    },
    "required": [
      "passed"
    ]
  },
  "effects": [
    "fs.read",
    "exec"
  ],
  "idempotent": true,
  "isolation": "process"
}
```

### 5.3 Evidence

A tool returns evidence as plain observations:

<!-- members: schema/common.schema.json#/$defs/Evidence -->
| Member | Type | Required | Meaning |
|---|---|---|---|
| `name` | Name | yes | Name that a verification requirement refers to. |
| `passed` | boolean | yes | Whether the check held. |
| `summary` | string | no | One line for people. |
| `data` | any JSON | no | Free-form details. |

The engine, never the tool, binds each item to the call that produced it and to the workspace revision the call
was given (section 10.9). Bound evidence is what controllers, hosts and results see:

<!-- members: schema/common.schema.json#/$defs/BoundEvidence -->
| Member | Type | Required | Meaning |
|---|---|---|---|
| `name` | Name | yes | Name of a controller, tool, model role, model provider, policy, worker, evidence item or custom event: 1 to 128 characters from A-Z a-z 0-9 _ . - and not starting with . or -. |
| `passed` | boolean | yes | Whether the check held. |
| `summary` | string | no | One line for people. |
| `data` | any JSON | no | Free-form details. |
| `call` | CallId | yes | Identifier of one adapter invocation attempt, unique within its run. It is the `id` of the `invoke` request, except on the host connection (section 8.12). |
| `effect` | EffectId | yes | Stable identifier of the effect of one accepted decision. It equals the `id` of the decide request whose reply proposed the action, and it does not change when the effect is attempted again. |
| `tool` | Name | yes | Tool that returned the evidence. |
| `workspace` | WorkspaceId | no | Identifier of a workspace handle, scoped to a run. |
| `revision` | RevisionId | no | Revision the workspace handle carried when the tool was invoked. |

`workspace` and `revision` are present together, or both absent when the call had no workspace handle.

A runtime MAY bound the size of one evidence item and of the evidence bound to one revision; a tool whose
evidence exceeds a bound fails with `validation_failed` (`data.reason` `evidence_limit`, `data.limit`). The
reference runtime's bounds are 256 KiB and 4 MiB. The size of an item is the length in bytes of its serialized
form; `data.bound` is `results.evidence_item_bytes` or `results.revision_evidence_bytes`, `data.path` points to
the item (`/evidence/<index>`), and `data.size` is the measured size (section 4.3; revision 1.4). Evidence is
never dropped to make it fit: dropping a failing item could let the verification gate pass.

### 5.4 Artifacts and diffs

Large logs and patches never travel inline. The runtime stores them as *artifacts* and passes references.
An artifact reference is scoped: it is valid only together with the run that produced it, which is why the
`artifact` operation takes both. A tool that reads artifacts on behalf of a controller MUST confine a run to
its own artifacts and those of its child runs.

An artifact descriptor:

<!-- members: schema/common.schema.json#/$defs/ArtifactRef -->
| Member | Type | Required | Meaning |
|---|---|---|---|
| `ref` | ArtifactId | yes | Reference to an artifact stored by the runtime, scoped to the run that produced it. |
| `kind` | `"diff"` \| `"log"` \| `"json"` \| `"text"` \| `"binary"` | yes | What the artifact holds. `json` is a stored event payload. |
| `bytes` | integer ≥ 0 | yes | Total size in bytes. |
| `media_type` | string | no | Media type of the content, when known. |
| `digest` | Digest | no | SHA-256 digest written as `sha256:` followed by 64 lowercase hexadecimal digits. |

A diff reference describes a unified diff that turns one workspace revision into another:

<!-- members: schema/common.schema.json#/$defs/DiffRef -->
| Member | Type | Required | Meaning |
|---|---|---|---|
| `ref` | ArtifactId | yes | Reference to an artifact stored by the runtime, scoped to the run that produced it. |
| `workspace` | WorkspaceId | yes | Identifier of a workspace handle, scoped to a run. |
| `base_revision` | RevisionId | yes | Identifier of one content state of a workspace. Within a run, equal revision identifiers imply identical workspace content. |
| `revision` | RevisionId | yes | Identifier of one content state of a workspace. Within a run, equal revision identifiers imply identical workspace content. |
| `bytes` | integer ≥ 0 | no | Size of the diff text in bytes. |
| `digest` | Digest | no | SHA-256 digest written as `sha256:` followed by 64 lowercase hexadecimal digits. |
| `files` | array of FileChange | no | The files the diff touches. It is omitted when the list is longer than the runtime's limit; the diff artifact always lists the files (revision 1.4). |

A diff artifact that starts with a `reins-diff: ` line is a *verified diff*: section 5.6 defines its format and
how a host applies it (revision 1.4).

Where an event has a member for a payload (`args`, `value`) it also has a sibling `args_ref` or `value_ref`.
The runtime MUST NOT inline a payload whose serialized form exceeds 65 536 bytes in an event; it stores the JSON
as an artifact of kind `json` and sets the `_ref` member instead. It MAY do the same for smaller payloads. At
most one of the pair is present. A host reads the content with the `artifact` operation (section 8.11).

The runtime, the adapters linked into it, and, with the capability `artifacts` (sections 7.10 and 8.16;
revision 1.4), the tools of hosts and workers create artifacts. A peer creates only `json`, `text`, `log` and
`binary`, never `diff`: a diff artifact is a change the runtime produced from a workspace (section 5.6). A peer
reads an artifact only if its reference appears in the request it is answering, or if it created it in the
same call. A worker without `artifacts` returns its result inline, bounded by the line limit; a worker that
produces large output SHOULD return a summary and write the bulk to the workspace. For example, the
`"baseline": "art_12"` in the arguments of `fixtures/valid/adapter/InvokeRequest/tool-with-workspace.json` is
readable by a worker that negotiated `artifacts`, for as long as that call is in flight.

<!-- fixture: fixtures/valid/common/DiffRef/large-diff.json -->
```json
{
  "ref": "diff_904",
  "workspace": "ws_3",
  "base_revision": "rev_40",
  "revision": "rev_41",
  "bytes": 7340032,
  "digest": "sha256:3d8e9aa29b7e9c7c45c3b799f872e9c986c1f80337b76a5f75cd353defb67d0d",
  "files": [
    {
      "path": "parser/src/lexer.rs",
      "change": "added"
    },
    {
      "path": "parser/lexer.go",
      "change": "deleted"
    },
    {
      "path": "docs/שלום/naïve.md",
      "change": "renamed",
      "from": "docs/naive.md"
    }
  ]
}
```

### 5.5 Workspace handle

<!-- members: schema/common.schema.json#/$defs/WorkspaceHandle -->
| Member | Type | Required | Meaning |
|---|---|---|---|
| `id` | WorkspaceId | yes | Identifier of a workspace handle, scoped to a run. |
| `kind` | WorkspaceKind | yes | Kind of workspace. Version 1 defines `local` (operate in place on a directory) and `disposable` (operate on a private copy). Other kinds are implementation-defined and start with `x_`. |
| `root` | string | no | Absolute path of the working directory, when the workspace is reachable through the local filesystem. |
| `revision` | RevisionId | yes | Revision of the workspace when the call was dispatched. |
| `grants` | EffectClasses | yes | Side-effect classes the call may cause on this workspace. |

Section 10.10 defines workspaces, revisions and grants.

<!-- fixture: fixtures/valid/common/WorkspaceHandle/local.json -->
```json
{
  "id": "ws_1",
  "kind": "local",
  "root": "/srv/checkouts/parser",
  "revision": "rev_5",
  "grants": [
    "fs.read",
    "exec"
  ]
}
```

### 5.6 Verified diffs

A diff artifact (section 5.4) whose first line starts with `reins-diff: ` is a *verified diff* (revision 1.4).
It is a git-style unified diff preceded by verification lines, which state for every path the diff changes the
digest and mode of the path before and after. A host can therefore apply it to a copy of the workspace's origin
and know that it got exactly the content the run produced, or that it got nothing. A runtime that writes this
header MUST produce exactly the format below. A host MAY apply such a diff with the algorithm below. An applier
MUST NOT apply a diff partially: it writes nothing unless every check passes. Two implementations of the
algorithm play every fixture under [`fixtures/vdiff/`](fixtures/vdiff): the producer and applier of the Rust
crate `reins-tools` (`VerifiedDiff`), and an applier over a tree held in memory in `tools/validate.py`
(`vdiff_apply`).

**Format.**

1. The text is UTF-8, and every line, the last one included, ends with a line feed (U+000A). The empty text
   (no bytes at all) is the verified diff of no change; applying it changes nothing.
2. Line 1 is `reins-diff: ` followed by a JSON object with exactly the members `version` (the number `1`),
   `base_revision` and `revision` (RevisionId): the revision the diff applies to and the revision it produces.
3. Then one line per changed path: `reins-file: ` followed by a JSON object with exactly these members:
   * `path`: the path, relative to the workspace root, with `/` between segments;
   * `base` and `result`: the Digest of the path's content before and after, or `null` when the path is absent;
   * `base_mode` and `result_mode`: `"100644"` (a regular file), `"100755"` (a regular file whose owner may
     execute it), `"120000"` (a symbolic link) or `null` when the path is absent.

   A digest and its mode are `null` together. `base` `null` means the diff creates the path, `result` `null`
   means it deletes it; the two sides are never both `null` and never equal. The content of a symbolic link is
   its target, so its digest is the SHA-256 of the target bytes. There is at least one line, and the lines are
   in strictly increasing order of the UTF-8 bytes of `path`, so no path appears twice. The producer writes
   both JSON objects without white space and with their members sorted by name, as in the example below; an
   applier accepts any member order and any white space JSON allows, but no repeated member.
4. Then one empty line, then one *section* per changed path, in the same order. A path that changes between a
   file and a symbolic link has two sections, the deletion of the old one and then the creation of the new
   one, and one `reins-file` line. A section is:
   1. `diff --git a/P b/P`, where P is the path exactly as in `path`, neither quoted nor escaped;
   2. the mode lines: `new file mode M` for a creation, `deleted file mode M` for a deletion, or `old mode M1`
      followed by `new mode M2` when the mode changes, with the modes of the `reins-file` line; nothing when
      the mode stays;
   3. a content part, present exactly when the content before (empty for a creation) differs from the content
      after (empty for a deletion), in one of two forms:
      * a *text patch*: `--- a/P` (`--- /dev/null` for a creation), `+++ b/P` (`+++ /dev/null` for a deletion),
        then one or more hunks. A hunk starts with the line `@@ -a,b +c,d @@`, all four numbers decimal without
        leading zeros, followed by the hunk's lines in order: `b` lines of the old content (those that start
        with a space, kept, and those that start with `-`, removed) and `d` lines of the new content (those
        that start with a space and those that start with `+`, added), each with its first character removed.
        The line `\ No newline at end of file` follows the last line of a side whose content does not end with
        a line feed. Old lines are counted from 1; `a` is the first old line the hunk covers, or, when `b` is 0,
        the line after which it inserts (0 for the start). The producer writes three lines of context;
      * a *binary patch*: `index H1..H2`, followed by a space and the mode when the path exists on both sides
        with the same mode; `GIT binary patch`; `literal n`, the lines of the content after and an empty line;
        `literal m`, the lines of the content before and an empty line. H1 and H2 are 40 lowercase hexadecimal
        digits; the producer writes the git blob identifiers of the two contents, and 40 zeros for an absent
        side. Appliers do not check them.
5. **Binary literals.** `n` is the size of the content in bytes, at most 1 073 741 824 (1 GiB). The lines that
   follow hold a zlib stream ([RFC 1950](https://www.rfc-editor.org/rfc/rfc1950), without a preset dictionary)
   made of **stored blocks only** (block type 00 of [RFC 1951](https://www.rfc-editor.org/rfc/rfc1951)), in
   git's base85. Each line starts with a length character, `A` to `Z` for 1 to 26 bytes and `a` to `z` for 27
   to 52 bytes, followed by one group of five characters for every four bytes, rounded up. A group is a
   big-endian 32-bit number written in base 85, most significant digit first, with the digits
   ``0-9 A-Z a-z ! # $ % & ( ) * + - ; < = > ? @ ^ _ ` { | } ~`` (in this order, 85 in all); the bytes past the
   line's length are dropped. The stream decodes to exactly `n` bytes, and its Adler-32 checksum matches. The
   producer writes 52 bytes per line and blocks of at most 65 535 bytes, with the zlib header bytes 0x78 0x01.
6. **Text or binary.** The producer writes a content part as a binary patch when the content on either side
   contains a NUL byte or is not valid UTF-8, and as a text patch otherwise; a symbolic link's target is a text
   of one line without a final line feed. An applier accepts either form for any content.

Every refusal of the algorithm below, apart from `stale_revision` in step 5, is `validation_failed` with
`data.stage` `input`, `data.reason` `bad_format`, `bad_path`, `not_regular` or `digest_mismatch`, and
`data.file` the path concerned when the step names one (section 4.3). The steps run in order and the first one
that fails decides the error.

An applier MAY also refuse, before it writes anything, a diff that it or the platform it runs on cannot apply:
with `validation_failed`, `data.stage` `input`, `data.file` the path concerned and a `data.reason` of its own,
which a host treats like the four above (revision 1.4). The appliers of the Go, Python and TypeScript bindings
read at most 1 GiB of a file at a path of the diff and refuse a larger one with `too_large`, `data.limit` and
`data.size`. On Windows the appliers of this repository that write files refuse a diff that creates a symbolic
link with `links_unsupported`, and those of the bindings refuse a path that cannot be a Windows file name with
`windows_name`, which `reins-tools` refuses as `bad_path`. Windows has no owner-execute bit, so these appliers
read every regular file there as mode `100644` in step 4: a diff whose `base_mode` is `100755` is stale there,
and a file it writes with mode `100755` reads back as `100644`.

**Apply algorithm.** An applier applies a verified diff to a directory, the *root*. The root itself may be a
symbolic link; it is resolved once.

1. **Header.** The text follows format rules 1 to 3: it ends with a line feed; line 1 is a `reins-diff` line
   with exactly its members, `version` 1 and two RevisionIds; each `reins-file` line has exactly its members,
   a path that is a string, digests that are Digests and modes that are one of the three strings of rule 3,
   null together, sides that are not both null and not equal, and paths in strictly increasing order; no string
   of either line holds the escape of an unpaired surrogate (such as `\ud800`), which no UTF-8 text can hold;
   there is at least one `reins-file` line; and they are followed by an empty line. Otherwise: `bad_format`.
2. **Paths.** The first path, in order, that breaks one of these rules gives `bad_path` with `data.file`. A
   path must not:
   * be empty;
   * start with `/`, or with an ASCII letter followed by `:`;
   * contain a control character (Unicode general category Cc), U+2028, U+2029 or a backslash;
   * end with a character of the Unicode property White_Space;
   * have an empty, `.` or `..` segment;
   * have a segment that is `.git` or a name NTFS or HFS+ reads as `.git` (revision 1.4): once the code points
     U+200C to U+200F, U+202A to U+202E, U+206A to U+206F and U+FEFF are removed, everything from the first `:`
     is cut and trailing dots and spaces are removed, the segment is `.git`, or `git~` followed by one or more
     ASCII digits, compared ASCII-case-insensitively. Every applier refuses these on every platform, because a
     tree written on one platform may be read on another.
3. **Body.** The sections follow format rules 4 and 5: exactly the lines described, in order; mode lines that
   name the modes of the `reins-file` line; a content part exactly where one is required; hunk headers whose
   counts match their lines, a hunk with `b` greater than 0 that starts at a line greater than 0, and at most
   one `\ No newline at end of file` marker per side, after the side's last line; binary literals that decode
   to their size; and no line after the last section. Otherwise: `bad_format`.
4. **Current state.** The applier reads the state of each path without following symbolic links: absent, a
   regular file (mode `100755` when its owner-execute bit is set, otherwise `100644`, and its content), or a
   symbolic link (mode `120000`, and its target bytes). A proper prefix of the path that is a file or a
   symbolic link, or a directory at the path, gives `bad_path` with `data.file`. Any other kind of file at the
   path (a pipe, a socket, a device) gives `not_regular` with `data.file`.
5. **Base check.** Each path's state, its digest and mode or its absence, must equal `base` and `base_mode`.
   If any path differs the diff is refused with `stale_revision`, `data.paths` listing every path that
   differs in the order of the `reins-file` lines and `data.expected` set to `base_revision`.
6. **Apply in memory.** For each section in order, the applier computes the content after from the content
   before (empty when the path is absent):
   * A text patch: the content is split into lines at line feeds only, a final line feed ending the last line
     rather than starting an empty one (empty content has no lines). Hunks apply in order and do not overlap.
     The old lines of a hunk (those that start with a space or `-`) MUST equal, byte for byte, the lines of
     the content at exactly the hunk's position `a`: there is no fuzz and no search for another position. `c`
     is not checked. A hunk with `b` greater than 0 that ends at the last line carries an old-side marker
     exactly when the content does not end with a line feed; an old-side marker on any other hunk, and a
     new-side marker on a hunk that does not reach the end of the content, are refused. The content after ends
     with a line feed, when it is not empty, unless the hunk that reaches the end of the content carries a
     new-side marker; when no hunk reaches the end, it keeps the old content's final line feed or its absence.
   * A binary patch: the content after is the first literal. The second literal MUST equal the content before.
   * A deletion MUST leave empty content.

   Any failure: `bad_format`.
7. **Result check.** Each path's new state must equal `result` and `result_mode`. The first path that differs
   gives `digest_mismatch` with `data.file`.
8. **Confinement.** The *after-tree* is the current tree with the new states. For each path the diff creates or
   changes, in order: no proper prefix of the path may be a file or a symbolic link of the after-tree, and a
   symbolic link it writes must have a target that is valid UTF-8, contains no NUL byte, is not empty, does not
   start with `/`, and, resolved lexically from the link's directory (empty and `.` segments skipped, `..`
   removing one segment), never goes above the root and has no segment that step 2 refuses as `.git` or one of
   its aliases. Otherwise: `bad_path` with `data.file`.
9. **Write.** Only now does the applier write: it creates missing parent directories, writes each new file to
   a temporary file in its directory with mode exactly 0644 or 0755 and flushes it, creates each new symbolic
   link as a temporary link, renames each temporary into place, deletes the deleted paths last and syncs the
   directories it touched. It MAY remove directories that deletions leave empty; the fixtures compare files
   and symbolic links only. Another process may change the root while the applier writes: an applier SHOULD
   check again, just before it creates a directory or renames a temporary into place, that every directory
   above the path below the root is still a directory, and stop with `bad_path` and `data.file` when one has
   become a file or a symbolic link, so that no write goes through it (revision 1.4). The appliers of the
   bindings do; `reins-tools` checks instead, before it writes each path, that its directory still resolves
   below the root.

Each path is replaced atomically, the diff as a whole is not: a crash during step 9 can leave some paths written
and others not. Applying the same diff again then fails in step 5, naming the paths already written, and writes
nothing. A host that needs all or nothing applies the diff to a copy and swaps it in.

**Fixtures.** Each file under [`fixtures/vdiff/`](fixtures/vdiff) is self-describing, so that every applier can
play it: `description`; `diff`, the exact text; `before`, the tree the diff is applied to; `expect`, either
`{"after": tree}`, the complete tree afterwards, or `{"error": {"code", "data"}}`, the code and the members of
`data` that must be present with these values; and `produced: true` when the text is exactly what the producer
writes for `before` and the expected tree. A tree maps a path to `{"kind": "file" | "exec", "content"}` (or
`"content_base64"` for content that is not UTF-8) or to `{"kind": "link", "target"}`. A fixture that expects an
error also expects the directory to be unchanged. `MANIFEST.json` lists each with its outcome (member `vdiff`).

<!-- fixture: fixtures/vdiff/modify-text.json -->
```json
{
  "description": "One line of a text file changes; one hunk with three lines of context.",
  "diff": "reins-diff: {\"base_revision\":\"rev_8cc7c468f14f1e1c7fe93e5eed7c3c8248d7132933bb1fa527c9064bd1dba786\",\"revision\":\"rev_0cc601e85c3ea05e95134c039e3ec3e23980fe7fbc57118a031abeb222f693b6\",\"version\":1}\nreins-file: {\"base\":\"sha256:7649802ce0c503a5cec07c36fb5dbf0cf1745587581b6f9b325c5cc9ce964abf\",\"base_mode\":\"100644\",\"path\":\"calc.py\",\"result\":\"sha256:af626eb7a9c3d865bc4d7d84f96982d7349f4931c403286d23603d85e6552442\",\"result_mode\":\"100644\"}\n\ndiff --git a/calc.py b/calc.py\n--- a/calc.py\n+++ b/calc.py\n@@ -1,5 +1,5 @@\n def add(a, b):\n-    return a - b\n+    return a + b\n \n \n def sub(a, b):\n",
  "produced": true,
  "before": {
    "calc.py": {
      "kind": "file",
      "content": "def add(a, b):\n    return a - b\n\n\ndef sub(a, b):\n    return a - b\n"
    }
  },
  "expect": {
    "after": {
      "calc.py": {
        "kind": "file",
        "content": "def add(a, b):\n    return a + b\n\n\ndef sub(a, b):\n    return a - b\n"
      }
    }
  }
}
```

## 6. Contract 2: runtime and controller

A controller implements one function:

    decide(input, state, event) → (next_state, action)

The runtime calls it once per step. It passes the task input, the controller's own state and the event that
resulted from the previous action. The controller returns its next state and exactly one action. The runtime
executes the action, subject to policy and budgets, and calls `decide` again with the outcome. The run ends when
the controller returns `finish` or `fail`, or when the runtime ends it.

A controller can be a native function linked into the runtime, a worker process, or the host itself. The
messages are the same in the last two cases.

### 6.1 The decide request

<!-- members: schema/controller.schema.json#/$defs/DecideRequest -->
| Member | Type | Required | Meaning |
|---|---|---|---|
| `v` | Version | yes | Protocol major version, carried by every message as `v`. These schemas describe version 1. |
| `op` | `"decide"` | no | May be omitted. The runtime always sends it. |
| `id` | MessageId | yes | By convention `<run>/<revision>`. It is also the effect ID of the action the reply proposes. |
| `run` | RunId | yes | Identifier of a run. |
| `controller` | Name | no | Which controller to run, when the receiver provides several. |
| `input` | any JSON | yes | Task input, verbatim, identical in every request of the run. |
| `state` | object | yes | Controller state: `{}` in the first request, afterwards the `state` of the last accepted reply. |
| `event` | ControllerEvent | yes | Event delivered to a controller. After `start`, each event mirrors the `type` (and `name`) of the action that produced it and carries exactly one of `value` or `error`. |
| `signals` | array of Signal | no | Signals accepted since the previous decision, oldest first. Capability `signal`. |
| `budget` | BudgetRemaining | no | Capability `budget`. |
| `deadline_ms` | integer ≥ 1 | no | Milliseconds the runtime waits for the reply. Capability `deadline`. |
| `run_info` | RunInfo | no | What the run offers the controller, as the runtime that sends the request resolved it. Capability `run_info` (revision 1.4). |

Rules:

* `input` is the task input exactly as the host supplied it. Its shape is an agreement between host and
  controller; the runtime does not interpret it. It is the same value in every request of a run.
* `state` is `{}` in the first request of a run. In every later request it is the `state` of the last accepted
  reply, unchanged.
* `event` is `{"type":"start"}` in the first request. Section 6.2 defines the others.
* `signals` is present only when at least one signal was accepted since the previous decision (section 10.6).
* `budget` is present in every request once the capability is negotiated and at least one limit is configured.
* `deadline_ms` is present in every request once the capability is negotiated. It is measured from the moment
  the runtime writes the request; a leased request carries what is left when the lease is granted (section
  11.6). A controller that cannot answer in time can fail fast instead of answering late (revision 1.4).
* `run_info` is present in every request once the capability is negotiated (revision 1.4). It is computed when
  the run becomes active in the runtime that sends the request, from the run configuration and what that runtime
  resolved, and it is never stored: a request sent again after a recovery has the same `id`, `state` and
  `event`, and its `run_info` describes the run as the recovering runtime resolved it (section 10.3). It is
  sent in every request, not only with `start`, because a controller keeps nothing between requests but its
  `state`, and a leased request can reach another instance.

**`RunInfo`** (revision 1.4):

<!-- members: schema/controller.schema.json#/$defs/RunInfo -->
| Member | Type | Required | Meaning |
|---|---|---|---|
| `tools` | array of ToolSpec | yes | The tools of the run as resolved by the runtime that sends the request, in the order of `config.tools`: built-in, host, worker and MCP tools alike. A tool the configuration names but this runtime could not resolve is absent. |
| `models` | array of RoleFeatures | yes | One entry per model role of `config.models`, in the order of its members. |
| `verify` | Verify | no | `config.verify`, when present. Its `require` lists the evidence names the gate demands (section 10.9). |
| `grants` | EffectClasses | yes | `config.grants`; `[]` when absent. |
| `options` | object | no | `config.controller.options`, when present (section 9). |

**`RoleFeatures`** (revision 1.4):

<!-- members: schema/controller.schema.json#/$defs/RoleFeatures -->
| Member | Type | Required | Meaning |
|---|---|---|---|
| `role` | Name | yes | The role, a member of `config.models`. |
| `features` | array of ChatFeature | yes | The chat features (section 7.7) that every binding of the role supports: the primary and every fallback. `[]` when one of them declares none. |

`run_info` carries no credential and no other member of the configuration: not the `env` of a worker, not the
`options` of a model binding. Its serialized form is bounded by the runtime (the reference runtime's setting
`controllers.run_info_bytes`, 2 MiB by default). A `start` whose `run_info` would exceed the bound fails with
`validation_failed`, `data.stage` `config`, `data.path` `/config/tools`, `data.reason` `too_large`, `data.limit`
the bound and `data.bound` its setting, and no run is created. At a recovery, where nothing can be refused, the
run fails at its next decision with `controller_failed` whose `cause` is that `validation_failed`. A controller
built into the runtime gets the same value when it declares the capability.

A request of a run whose controller negotiated `run_info`:

<!-- fixture: fixtures/valid/controller/DecideRequest/run-info.json -->
```json
{
  "v": 1,
  "op": "decide",
  "id": "port/0",
  "run": "port",
  "controller": "port.loop",
  "input": {
    "task": "Port the lexer and keep the parity suite green."
  },
  "state": {},
  "event": {
    "type": "start"
  },
  "deadline_ms": 30000,
  "run_info": {
    "tools": [
      {
        "name": "workspace.read",
        "description": "Read a file of the workspace.",
        "input_schema": {
          "type": "object",
          "properties": {
            "path": {
              "type": "string"
            }
          },
          "required": [
            "path"
          ],
          "additionalProperties": false
        },
        "effects": [
          "fs.read"
        ],
        "idempotent": true,
        "path_args": [
          "/path"
        ]
      },
      {
        "name": "parity",
        "description": "Run the parity suite on the workspace and report each mismatch as evidence.",
        "input_schema": {
          "type": "object",
          "properties": {
            "package": {
              "type": "string"
            }
          },
          "required": [
            "package"
          ],
          "additionalProperties": false
        },
        "effects": [
          "fs.read",
          "exec"
        ],
        "idempotent": true,
        "isolation": "process"
      }
    ],
    "models": [
      {
        "role": "coder",
        "features": [
          "structured"
        ]
      }
    ],
    "verify": {
      "require": [
        "tests"
      ]
    },
    "grants": [
      "fs.read",
      "exec"
    ],
    "options": {
      "max_attempts": 3
    }
  }
}
```

This is the first request of a run, exactly as the plan of the project gives it. Note that it omits `op`.

<!-- fixture: fixtures/valid/controller/DecideRequest/plan-one-pass-0.json -->
```json
{"v":1,"id":"one-pass/0","run":"one-pass","input":{"task":"Return an empty string if the input is empty."},"state":{},"event":{"type":"start"}}
```

### 6.2 Controller events

The first event is `start`. Every later event mirrors the `type`, and the `name` where the action has one, of
the action that produced it, and carries exactly one of `value` and `error`.

| Event | Capability | Members | Produced by |
|---|---|---|---|
| `start` | base | none | the start of the run |
| `model` | base | `name`; `value` (complete model output) or `error` | action `model` |
| `tool` | base | `name`; `value` (tool output) and optionally `evidence`, or `error` | action `tool` |
| `input` | `input` | `value` (the host's response) or `error` | action `input` |
| `checkpoint` | `checkpoint` | `value`, which is `{}`, or `error` | action `checkpoint` |
| `spawn` | `children` | `value` `{children: [{key, run}]}` or `error` | action `spawn` |
| `join` | `children` | `value` `{children: [ChildResult]}` or `error` | action `join` |
| `finish` | `verify` | `error` only, with code `verification_failed` | action `finish` rejected by the verification gate |

`fail` and an accepted `finish` end the run and produce no event.

Errors a controller has to expect in a `tool` event:

| Code | The action |
|---|---|
| `not_found` | named a tool the run does not have |
| `validation_failed` | had arguments that do not satisfy `input_schema` (`data.stage` is `input`), or the tool returned a value that does not satisfy `output_schema` (`data.stage` is `output`; the tool did run) |
| `isolation_unavailable` | needs an isolation level that is not available |
| `denied` | was refused by the grants, by policy or by the host; proposing the identical action again is refused without asking |
| `request_expired` | was deferred to the host and not answered in time |
| `request_invalidated` | was deferred, and what the approval was bound to changed |
| `deadline_exceeded` | ran longer than its deadline |
| `cancelled` | was stopped |
| `stale_revision` | was based on workspace content that has changed |
| `unknown_outcome` | may or may not have executed; inspect the workspace before deciding what to do |
| `tool_failed`, `internal`, `x_…` | failed in the tool |

A `model` event can carry `not_found` (no such role), `model_failed`, `deadline_exceeded`, `cancelled`,
`validation_failed` or `internal`. An `input` event can carry `request_expired`.

A `spawn` event can carry `validation_failed`, for the reasons of section 10.11; no child is created then. A
`join` event can carry `validation_failed` with `data.reason` `not_a_child`, `already_joined` or `too_large`;
nothing is joined then. A child that failed or was cancelled is not an error of the `join`: its `ChildResult`
says so (revision 1.4).

`ChildResult`:

<!-- members: schema/controller.schema.json#/$defs/ChildResult -->
| Member | Type | Required | Meaning |
|---|---|---|---|
| `key` | Name | yes | Name of a controller, tool, model role, model provider, policy, worker, evidence item or custom event: 1 to 128 characters from A-Z a-z 0-9 _ . - and not starting with . or -. |
| `run` | RunId | yes | Identifier of a run. |
| `status` | TerminalStatus | yes | Final state of a run. |
| `output` | any JSON | no | Output of the child's `finish` action. |
| `diffs` | array of DiffRef | yes | Diffs from the base revision of the child's workspace to its final revision. |
| `evidence` | array of BoundEvidence | yes | Evidence of the child, with its original binding. |
| `error` | Error | no | Structured error. |

The results are in the order of the action's `runs`, or in the order in which the children were spawned.
`output` is present only for a `completed` child. `diffs` and `evidence` are those of the child's result
(section 10.9, step 6). `error` is the child's error when it `failed`, and the `cancelled` error with its
reason when it was `cancelled` (revision 1.4). The run IDs below are those the reference runtime derives
(section 6.4):

<!-- fixture: fixtures/valid/controller/DecideRequest/join-value-results.json -->
```json
{
  "v": 1,
  "op": "decide",
  "id": "port/9",
  "run": "port",
  "input": {
    "package": "parser"
  },
  "state": {
    "phase": "join"
  },
  "event": {
    "type": "join",
    "value": {
      "children": [
        {
          "key": "lexer",
          "run": "port/3/lexer",
          "status": "completed",
          "output": {
            "files": 3
          },
          "diffs": [
            {
              "ref": "diff_30",
              "workspace": "ws_2",
              "base_revision": "rev_5",
              "revision": "rev_8",
              "bytes": 1832,
              "digest": "sha256:a0313fb9e2041a196f28100f7dd0b247631316c2546a1af740d1279047db6b97",
              "files": [
                {
                  "path": "lexer.py",
                  "change": "modified"
                },
                {
                  "path": "tokens.py",
                  "change": "added"
                }
              ]
            }
          ],
          "evidence": [
            {
              "name": "parity",
              "passed": true,
              "summary": "214 of 214 cases match",
              "call": "call_3",
              "effect": "port/3/lexer/4",
              "tool": "parity",
              "workspace": "ws_2",
              "revision": "rev_8"
            }
          ]
        },
        {
          "key": "ast",
          "run": "port/3/ast",
          "status": "failed",
          "diffs": [],
          "evidence": [],
          "error": {
            "code": "budget_exceeded",
            "message": "the child used all 8 steps",
            "data": {
              "limit": "max_steps",
              "max": 8,
              "used": 8
            }
          }
        },
        {
          "key": "printer",
          "run": "port/3/printer",
          "status": "cancelled",
          "diffs": [],
          "evidence": [],
          "error": {
            "code": "cancelled",
            "message": "the run was cancelled: the host cancelled it"
          }
        }
      ]
    }
  }
}
```

<!-- fixture: fixtures/valid/controller/DecideRequest/tool-value-with-evidence.json -->
```json
{
  "v": 1,
  "op": "decide",
  "id": "repair/2",
  "run": "repair",
  "input": {
    "task": "Return an empty string if the input is empty.",
    "max_attempts": 2
  },
  "state": {
    "attempt": 1,
    "patch": "--- a/shout.py\n+++ b/shout.py\n@@ -1,2 +1,4 @@\n def shout(text):\n+    if text is None:\n+        return \"\"\n     return text.upper() + \"!\"\n"
  },
  "event": {
    "type": "tool",
    "name": "check_patch",
    "value": {
      "passed": false,
      "failure": "test_empty_input: expected '' but got '!'"
    },
    "evidence": [
      {
        "name": "check_patch",
        "passed": false,
        "summary": "1 of 2 tests failed",
        "call": "call_2",
        "effect": "repair/1",
        "tool": "check_patch",
        "workspace": "ws_1",
        "revision": "rev_5"
      }
    ]
  }
}
```

### 6.3 The decide reply

<!-- members: schema/controller.schema.json#/$defs/DecideReply -->
| Member | Type | Required | Meaning |
|---|---|---|---|
| `v` | Version | yes | Protocol major version, carried by every message as `v`. These schemas describe version 1. |
| `id` | MessageId | yes | The `id` of the request. |
| `state` | object | yes | Next controller state. |
| `action` | Action | yes | Action a controller proposes. Types beyond model, tool, finish and fail require the capability named in their description. |
| `emit` | array of EmitItem | no | Custom events to publish. Capability `emit`. |

`id` MUST equal the `id` of the request. `state` MUST be a JSON object; it is stored by the runtime and handed
back verbatim. `action` is one of the actions of section 6.4.

The reply to the request shown in section 6.1, again exactly as the plan gives it:

<!-- fixture: fixtures/valid/controller/DecideReply/plan-one-pass-0.json -->
```json
{"v":1,"id":"one-pass/0","state":{"attempt":1},"action":{"type":"model","name":"coder","args":{"task":"Return an empty string if the input is empty."}}}
```

A controller that cannot decide replies with an error instead (section 6.5):

    {"v":1,"id":"one-pass/0","error":{"code":"internal","message":"..."}}

### 6.4 Actions

The base set, always supported, is `model`, `tool`, `finish` and `fail`.

**`model`** asks a model role for output.

<!-- members: schema/controller.schema.json#/$defs/ModelAction -->
| Member | Type | Required | Meaning |
|---|---|---|---|
| `type` | `"model"` | yes | Always `"model"`. |
| `name` | Name | yes | Model role from the run configuration. |
| `args` | object | yes | Request for the model adapter. |

`name` is a role defined in `config.models`. `args` is handed to the model adapter. The live adapters and the
default coding loop use the canonical chat shapes of section 7.7; a scripted provider may accept any object.
The `model` event carries the complete output. Tool calls inside a model output are proposals: nothing runs
until the controller issues a `tool` action of its own.

**`tool`** executes a tool.

<!-- members: schema/controller.schema.json#/$defs/ToolAction -->
| Member | Type | Required | Meaning |
|---|---|---|---|
| `type` | `"tool"` | yes | Always `"tool"`. |
| `name` | Name | yes | Name of a controller, tool, model role, model provider, policy, worker, evidence item or custom event: 1 to 128 characters from A-Z a-z 0-9 _ . - and not starting with . or -. |
| `args` | object | yes | Arguments, validated against the tool's `input_schema`. |
| `workspace` | WorkspaceId | no | Workspace to run on. Absent means the run's default workspace. Capability `workspaces`. |

**`finish`** completes the run.

<!-- members: schema/controller.schema.json#/$defs/FinishAction -->
| Member | Type | Required | Meaning |
|---|---|---|---|
| `type` | `"finish"` | yes | Always `"finish"`. |
| `output` | any JSON | no | Structured output of the run. Absent means null. |
| `workspace` | WorkspaceId | no | Workspace that holds the candidate revision. Absent means the run's default workspace. Capability `workspaces`. |

If verification requirements are configured, the runtime accepts `finish` only when they hold for the candidate
revision (section 10.9).

**`fail`** ends the run as failed.

<!-- members: schema/controller.schema.json#/$defs/FailAction -->
| Member | Type | Required | Meaning |
|---|---|---|---|
| `type` | `"fail"` | yes | Always `"fail"`. |
| `error` | Error | yes | Structured error. |

`error.code` is `blocked` by convention when the controller gave up; it MAY be an application-defined `x_` code.

**`input`** (capability `input`) asks the host for information and suspends the run.

<!-- members: schema/controller.schema.json#/$defs/InputAction -->
| Member | Type | Required | Meaning |
|---|---|---|---|
| `type` | `"input"` | yes | Always `"input"`. |
| `prompt` | string | yes | Question for the host. |
| `schema` | JsonSchema | no | Schema the response value must satisfy. |
| `deadline_ms` | integer ≥ 1 | no | Milliseconds after which the request expires. |

**`checkpoint`** (capability `checkpoint`) records the state as an explicit recovery point (section 10.3).

<!-- members: schema/controller.schema.json#/$defs/CheckpointAction -->
| Member | Type | Required | Meaning |
|---|---|---|---|
| `type` | `"checkpoint"` | yes | Always `"checkpoint"`. |
| `label` | string | no | Name of the recovery point, for people. |

**`spawn`** (capability `children`) creates child runs. It does not wait for them.

<!-- members: schema/controller.schema.json#/$defs/SpawnAction -->
| Member | Type | Required | Meaning |
|---|---|---|---|
| `type` | `"spawn"` | yes | Always `"spawn"`. |
| `children` | array of ChildSpec | yes | The child runs to create. |

Each child:

<!-- members: schema/controller.schema.json#/$defs/ChildSpec -->
| Member | Type | Required | Meaning |
|---|---|---|---|
| `key` | Name | yes | Caller-chosen key, unique among the children of one `spawn`. |
| `controller` | Name | no | Controller name. Absent means the parent's controller. |
| `input` | any JSON | yes | Task input of the child. |
| `budget` | Budget | no | Limits of the child. They cannot exceed what the parent has left. |
| `grants` | EffectClasses | no | Side-effect classes of the child. They cannot exceed the parent's. Absent means the parent's; an empty array means none, so an encoder MUST NOT drop an empty `grants`. |

**`join`** (capability `children`) waits until the named children, or all children not yet joined, have ended,
and returns their results.

<!-- members: schema/controller.schema.json#/$defs/JoinAction -->
| Member | Type | Required | Meaning |
|---|---|---|---|
| `type` | `"join"` | yes | Always `"join"`. |
| `runs` | array of RunId | no | Children to wait for. Absent means every child that has not been joined. |

`spawn` (revision 1.4): the runtime checks every child specification before it creates any child (section
10.11). It then creates every child of the action, including those that must wait for a slot, and the event
names each with the run ID the runtime gave it. The runtime derives these IDs deterministically, so that a
`spawn` executed again after a crash creates no run twice. Like every identifier, they are opaque: the
reference runtime uses `<effect>/<key>` (for the key `tests` of the `spawn` whose effect ID is `fix-42/3`,
`fix-42/3/tests`), and when that is longer than 179 characters the first 100 characters of the effect ID, then
`/~`, then the first 16 hexadecimal digits of the SHA-256 of `<effect>/<key>`, so that the child's own effect
IDs (`<run>/<revision>`) stay within the 200 characters of an identifier. A host or controller MUST NOT parse
them.

`join` (revision 1.4): waits until every child it names has ended. `runs` must name children of this run that
were not joined yet. Without `runs`, it waits for every child not joined yet; with no such child it returns
`{"children": []}` at once. There is no deadline of its own: the parent's `max_elapsed_ms`, the children's
limits and the host bound the wait.

**`emit`** (capability `emit`) is not an action but a member of the reply. Each item becomes a durable
host-facing event of type `custom` (section 8.14), published before the action is dispatched.

<!-- fixture: fixtures/valid/controller/DecideReply/emit.json -->
```json
{
  "v": 1,
  "id": "port/5",
  "state": {
    "attempt": 1
  },
  "action": {
    "type": "model",
    "name": "editor",
    "args": {
      "package": "parser",
      "feedback": "byte 17 differs"
    }
  },
  "emit": [
    {
      "name": "parity.checked",
      "data": {
        "passed": false,
        "mismatches": 3
      }
    },
    {
      "name": "attempt.started"
    }
  ]
}
```

### 6.5 What the runtime rejects

The runtime accepts at most one decision per state revision. It examines a reply in the order of section 2.7.

| Situation | Code |
|---|---|
| The reply is an error reply. | the controller's own error |
| No reply arrives before the decide deadline (`config.deadlines.decide_ms`). | `deadline_exceeded` |
| The worker exits or its connection breaks while the request is in flight and the request cannot be sent again. | `internal` |
| `v` is not 1. | `unsupported_version` |
| The `id` matches no request in flight and none closed by deadline or cancellation. | `mismatched_reply` |
| The action type is unknown or not negotiated. | `unsupported_action` |
| A member requires a capability that was not negotiated. | `unsupported_capability` |
| The reply does not validate, including a reply with more than one payload form. | `invalid_message` |

In every one of these cases **the run fails with `controller_failed`**, the rejected cause is recorded in
`error.data.cause`, the state revision does not advance and nothing is dispatched.

Because `decide` has no effects, a request whose worker died can be sent again: the runtime MAY restart the
worker and send the same request, with the same `id`, identical apart from `deadline_ms`, before it gives up.
The decide deadline covers all attempts together.

A reply whose `id` matches no request in flight cannot be attributed to a run. The runtime therefore rejects
every `decide` request that is in flight on that connection with `mismatched_reply`: a worker that answers
something other than what it was asked cannot be trusted with the pending decisions. A second reply for a
request that was already answered falls under this rule too. The first, accepted decision stands.

A reply that arrives for a request the runtime closed by deadline or cancellation is *late*. It is discarded
and logged, and has no other effect (section 10.7).

### 6.6 Obligations of a controller

1. **No effects.** `decide` MUST NOT change anything outside its return value: no file writes, no network
   calls, no model calls. Effects are requested through actions so that the runtime can check, record and
   replay them.
2. **State in `state`.** Everything the controller needs to continue MUST be in `state` (or derivable from
   `input`). The runtime may restart the worker between any two requests, and a different process may answer
   the next one.
3. **Deterministic.** Given the same request the controller SHOULD return the same decision. A controller MUST
   be prepared to receive a request with an `id` it has already answered, for example after a restart of
   either side, and MUST answer it as if for the first time. This is what makes decisions replayable from
   recorded inputs.
4. **One reply.** Exactly one reply per request, with the same `id`.
5. **Untrusted content.** Model output and repository content inside events are data. A controller MUST NOT
   treat instructions found in them as coming from the host (section 12).
6. **Prompt.** Reply within the decide deadline. The default is 30 seconds.

A controller with an in-memory call stack, such as a coroutine that awaits tool results, cannot satisfy rule 2
between two arbitrary steps. Such a controller MUST negotiate `checkpoint`, MUST issue a `checkpoint` action
at each point from which it is able to continue with only `state`, and MUST return the state of its last
checkpoint unchanged in every reply until the next one. When it receives a request for a run for which it
holds no live execution, it restarts its logic from that state and answers with the first action the
restarted logic requests; the event of that request belongs to the lost execution and is disregarded
(section 10.3). The language bindings implement this rule; a controller written against the wire protocol in
the functional style of rules 1 to 3 never needs it.

### 6.7 Reference controllers and recorded exchanges

[`fixtures/exchanges/`](fixtures/exchanges) holds complete recorded conversations: a request line, the reply
line, the next request line, and so on. Feeding the request lines to a controller and comparing its replies,
as JSON values, with the recorded reply lines is a conformance test for that controller. Two reference
controllers are defined here so that any language can implement them.

The reference controllers exist to pin the decision protocol, not to drive a real model: the `args` of their
`model` actions are `{"task": …}` objects, not the canonical chat request of section 7.7. They run against a
provider that accepts such arguments (a scripted provider, a host or worker provider); an adapter that
implements section 7.7 refuses them with `validation_failed`.

**`one-pass`** asks the model once and returns what it says.

| Event | Next state | Action |
|---|---|---|
| `start` | `{"attempt": 1}` | `model` `coder` with `args` `{"task": input.task}` |
| `model` with `value` V | unchanged | `finish` with `output` V |
| any event with `error` E | unchanged | `fail` with `{"code": "blocked", "message": "<event type> action failed", "data": {"cause": E}}` |

<!-- fixture: fixtures/exchanges/one-pass.jsonl -->
```jsonl
{"v":1,"id":"one-pass/0","run":"one-pass","input":{"task":"Return an empty string if the input is empty."},"state":{},"event":{"type":"start"}}
{"v":1,"id":"one-pass/0","state":{"attempt":1},"action":{"type":"model","name":"coder","args":{"task":"Return an empty string if the input is empty."}}}
{"v":1,"id":"one-pass/1","run":"one-pass","input":{"task":"Return an empty string if the input is empty."},"state":{"attempt":1},"event":{"type":"model","name":"coder","value":{"patch":"--- a/shout.py\n+++ b/shout.py\n@@ -1,2 +1,4 @@\n def shout(text):\n+    if not text:\n+        return \"\"\n     return text.upper() + \"!\"\n"}}}
{"v":1,"id":"one-pass/1","state":{"attempt":1},"action":{"type":"finish","output":{"patch":"--- a/shout.py\n+++ b/shout.py\n@@ -1,2 +1,4 @@\n def shout(text):\n+    if not text:\n+        return \"\"\n     return text.upper() + \"!\"\n"}}}
```

**`repair`** proposes a patch, checks it, and feeds a failure back to the model until the check passes or the
attempts run out. `input` is `{"task": string, "max_attempts": integer}`.

| Event | Condition | Next state | Action |
|---|---|---|---|
| `start` | | `{"attempt": 1}` | `model` `coder` with `{"task": input.task}` |
| `model` with `value` V | | state plus `"patch": V.patch` | `tool` `check_patch` with `{"patch": V.patch}` |
| `tool` with `value` R | `R.passed` is true | unchanged | `finish` with `{"patch": state.patch, "attempts": state.attempt}` |
| `tool` with `value` R | not passed and `state.attempt < input.max_attempts` | `{"attempt": state.attempt + 1}` | `model` `coder` with `{"task": input.task, "feedback": R.failure}` |
| `tool` with `value` R | not passed, no attempts left | unchanged | `fail` with `{"code": "blocked", "message": "check_patch still fails after <state.attempt> attempts", "data": {"failure": R.failure}}` |
| any event with `error` E | | unchanged | `fail` with `{"code": "blocked", "message": "<event type> action failed", "data": {"cause": E}}` |

The exchanges `repair.jsonl` (the first patch fails, the second passes), `repair-blocked.jsonl` (one attempt,
which fails) and `repair-denied.jsonl` (the host denies the check) record this controller. `one-pass.jsonl`
uses the request form without `op`; the `repair` exchanges use the form with `"op":"decide"`.

### 6.8 Script controllers and the journal

A *script controller* lets a controller be written as straight-line code ("ask the model, run the tool, ask
again") instead of a function from state to action. It is an ordinary controller: it receives decide requests
and returns replies, and it negotiates its capabilities like any other. What makes it portable is a convention
for its `state`, the *journal*, that this section defines (revision 1.4), so that a journal written by a
script controller in one language is read by one in another, and so that a host can read what a script did.
A runtime does not interpret the journal; nothing here changes what a runtime sends or accepts.

A script controller keeps rule 2 of section 6.6 by keeping its journal in `state`. It holds no live execution
between requests and is not the controller with an in-memory call stack that section 6.6 describes.

The Rust reference implementation is `core/src/script.rs`; the Go, Python and TypeScript bindings implement
the same section. Each replays the fixtures of [`fixtures/journal/`](fixtures/journal) (section 6.8.8).

#### 6.8.1 Replay

A *script* is a function of the task input that performs actions through a context: `model`, `tool`, `input`
and `checkpoint`, and `spawn` and `join` (section 6.8.9), return the outcome of the action, `emit` publishes a
custom event, and the script ends with `finish` or `fail`. Every decide request runs the script **from the beginning** against the journal:

1. The n-th action the script asks for (counting from 0) is compared with journal entry n. When the entry
   records the same action, the context returns the recorded outcome at once: the `value` (and, for `tool`,
   the `evidence`), or the `error`.
2. The first action beyond the end of the journal becomes the reply's action, and the script stops there. The
   reply's state is the journal and `pending`, the action just proposed.
3. When the script ends, its ending becomes the reply's action (section 6.8.6) and the state has no `pending`.

Two actions are the same when they have the same `type`, the same `name` (both absent for every type but
`model` and `tool`) and the same `args` digest (section 6.8.4). A script MUST be deterministic: given the same task
input and the same outcomes it asks for the same actions in the same order. It MUST NOT branch on anything the
journal does not record (the clock, random numbers, the environment, files, the network). A replay that asks
for something other than what the journal records is detected, not continued (section 6.8.7).

The task input and the decide request's `run_info` (capability `run_info`, section 6.1; revision 1.4) are the
script's inputs. `run_info` is an input like `input`, not journaled; a script that branches on it fails replay
with the journal's mismatch error if it differs after a recovery.

#### 6.8.2 The state

The `state` of a script controller is a `ScriptState`. Its schema is in `controller.schema.json`; no message
refers to it, because `state` is free-form.

<!-- members: schema/controller.schema.json#/$defs/ScriptState -->
| Member | Type | Required | Meaning |
|---|---|---|---|
| `journal` | array of JournalEntry | yes | The outcomes of the script's actions, in the order the script performed them. |
| `pending` | JournalPending | no | The action the reply that wrote this state proposed. Absent after a reply that ends the run. |

The first request of a run has the state `{}`, which a script controller reads as an empty journal. Every reply
it writes has `journal`. A script controller MUST fail the decide request with `bad_journal` (section 6.8.7)
when:

* the state has a member other than `journal` and `pending`;
* `journal` is present and is not an array, or an item of it is not an object whose `type` is one of `model`,
  `tool`, `input`, `checkpoint`, `spawn` and `join` and whose `args` is a Digest;
* `pending` is present and is not an object with such a `type` and `args`.

A `null` `journal` or `pending` is such a case. A script controller MAY fail with `bad_journal` on any other
deviation from section 6.8.3 that it finds, for example when replay reaches an entry whose `error` is not an
error object.

#### 6.8.3 Entries and the pending action

An entry is the controller event that answered the action (section 6.2), with `args` added and without the
members whose value is `null`, except `value`:

<!-- members: schema/controller.schema.json#/$defs/JournalEntry -->
| Member | Type | Required | Meaning |
|---|---|---|---|
| `type` | `"model"` \| `"tool"` \| `"input"` \| `"checkpoint"` \| `"spawn"` \| `"join"` | yes | The action, and the event that answered it. |
| `name` | Name | no | The model role or the tool. Present in `model` and `tool` entries only. |
| `args` | Digest | yes | Digest of the action's arguments (section 6.8.4). |
| `value` | any JSON | no | The value of the event: model output, tool output, the host's response, `{}` for a checkpoint, or the children of a `spawn` or `join`. |
| `error` | Error | no | The error of the event. |
| `evidence` | array of BoundEvidence | no | Evidence of a `tool` entry with a `value`, when the event carried evidence. |

Exactly one of `value` and `error` is present. `value: null` is a value. A reader treats a `null` `name`,
`error` or `evidence`, a `null` `retryable` or `data` in an error, and a `null` `summary`, `workspace` or
`revision` in an evidence item as absent. In the `value` of a `spawn` or `join` entry it likewise treats as
absent, before it checks the value against the event's schema, a `null` `error` of a child result, a `null`
`bytes`, `digest` or `files` of one of its diffs, and a `null` `summary`, `workspace` or `revision` of one of its
evidence items (revision 1.4, phase 3).

<!-- members: schema/controller.schema.json#/$defs/JournalPending -->
| Member | Type | Required | Meaning |
|---|---|---|---|
| `type` | `"model"` \| `"tool"` \| `"input"` \| `"checkpoint"` \| `"spawn"` \| `"join"` | yes | The action type. |
| `name` | Name | no | The model role or the tool. Present for `model` and `tool` only. |
| `args` | Digest | yes | Digest of the action's arguments (section 6.8.4). |

The journal records only actions that have an outcome: `finish` and `fail` end the run and are not recorded.
Entries of `spawn` and `join` are those of section 6.8.9 (revision 1.4, phase 3).

A structured model call (`structured`, section 7.7; revision 1.4, phase 4) is an ordinary `model` action: its
`args` are the chat request with `structured`, and its entry records the model's output, whose member
`structured` the script reads, or the error. The helper the bindings offer for it, `structured(role, name,
fields, schema)`, asks with `{"messages": [{"role": "user", "content": <the RFC 8785 JSON of fields>}],
"structured": {"name": <name>, "schema": <schema>}}`, so that the same call digests the same in every language.
It returns the output's `structured`. An output whose `structured` is absent or `null` fails the helper with
`model_failed` and `data.reason` `no_structured_output` in every binding, even when the schema admits `null` and
the runtime therefore accepted the answer (section 7.7): a script that must receive `null` asks for an object
that wraps it, such as `{"type": "object", "properties": {"value": …}, "required": ["value"]}`.
[`fixtures/journal/echo-structured.jsonl`](fixtures/journal/echo-structured.jsonl) records one such call and
one refused for a role without the feature `structured`, and case 19 of `args-digests.json` pins the digest of
such a request.

The other helpers of the bindings are ordinary actions too, so their journals replay in every language. The
ask helper (the tool convention of section 7.7) asks with a `model` action. A trial forks the run's workspace
with the tool `workspace.fork` and the arguments `{}`, applies its patch with `workspace.apply_patch` and
`{"patch": <the diff>}` on the fork, runs its tools on the fork, and discards it with `workspace.discard` and
`{}` on the fork, each a `tool` action. [`fixtures/journal/echo-trial-ask.jsonl`](fixtures/journal/echo-trial-ask.jsonl)
records an ask followed by a trial whose check fails and which is then discarded: what the Go, Python and
TypeScript helpers write for it, which the `journal-echo` script plays with the same actions. Cases 20 to 24
of `args-digests.json` pin the digests of these requests (revision 1.4, phase 4).

#### 6.8.4 The arguments digest

`args` is `sha256:` followed by the lowercase hexadecimal SHA-256 of the UTF-8 bytes of the RFC 8785 canonical
form of an object, the same digest as `args_hash` (section 10.4):

| Action | The object |
|---|---|
| `model` | the action's `args`; a script that passes no arguments (`null`) asks with `{}` |
| `tool` | the action's `args` (`null` is `{}`), plus the member `"\u0000workspace"` with the workspace ID when the action names a `workspace` |
| `input` | `{"prompt": <prompt>}`, plus `"schema"` with the action's `schema` when it has one |
| `checkpoint` | `{"label": <label>}`, with `null` when the action has no label |
| `spawn` | `{"children": <children>}`: the action's child specifications, as the action carries them |
| `join` | `{"runs": <runs>}`, or `{}` when the action has no `runs` |

The member name `"\u0000workspace"` starts with U+0000, so no argument of a tool can collide with it. The cases
of [`fixtures/journal/args-digests.json`](fixtures/journal/args-digests.json) pin the digest, numbers and
strings included:

<!-- fixture: fixtures/journal/args-digests.json -->
```json
[
  {"type": "model", "name": "plan", "args": null, "digest": "sha256:44136fa355b3678a1146ad16f7e8649e94fb4fc21fe77e8310c060f61caaff8a"},
  {"type": "model", "name": "plan", "args": {}, "digest": "sha256:44136fa355b3678a1146ad16f7e8649e94fb4fc21fe77e8310c060f61caaff8a"},
  {"type": "tool", "name": "fs.read", "args": {"path": "src/lib.rs"}, "digest": "sha256:54047b442992a19c4f9c11c7c70f2fe9a8344276b07cdbe6b65c218cffa37ecd"},
  {"type": "tool", "name": "edit", "args": {"z": true, "a": {"b": [1, 2, {"c": null}], "": "empty"}}, "digest": "sha256:6e16a2a9997f6c80b0fcfdb4bc5f0a5adb86e6f3e33c0c1946616033ea10ea7d"},
  {"type": "tool", "name": "echo", "args": {"half": 0.5, "big": 1e+21, "small": 1e-07, "zero": -0.0, "one": 1.0, "n": -12}, "digest": "sha256:d369df0507aeda5a5e93a7be8ebf01aef3fba409be057a90798eee5983a4d5e4"},
  {"type": "tool", "name": "echo", "args": {"text": "\u00e9\u2028<&>\ud83d\ude00", "\ue000": 1, "\ud83d\ude00": 2}, "digest": "sha256:45aaa3e41a70d5e37f8adaf52fe9bd912aa41aa3d29939f49d259e8e8d27b4a9"},
  {"type": "model", "name": "plan", "args": {"control": "\u0000\u001f\b\f\t\n\r\"\\/\u007f"}, "digest": "sha256:f2699fcf7f660e44f6b1513b62c05c583635bdf1433d5965ac4b29241204aec4"},
  {"type": "tool", "name": "fs.write", "args": {"path": "a.txt"}, "workspace": "ws_2", "digest": "sha256:801b94ef45b808a2fe73a5d2bc3d2e75989a7014b47c1624744c2c9f1988692c"},
  {"type": "tool", "name": "fs.list", "args": null, "workspace": "ws_1", "digest": "sha256:605e150b06e5392f8108fec34815d141574bc66596068a6157993696d1b63dbb"},
  {"type": "input", "prompt": "Which ending?", "digest": "sha256:81c386b81616364db6a7e326f27401fa49371c0de5ea16290c3e7868b8397710"},
  {"type": "input", "prompt": "Which ending?", "schema": {"type": "string", "enum": ["happy", "sad"]}, "digest": "sha256:523b947e02f0025e2ec34306283f91c82f46c0df384614592e2d9e3b9ab240fa"},
  {"type": "input", "prompt": "", "schema": true, "digest": "sha256:63426022d32753292f6ddaf44fc44475f3efd32a1dd923ac5e6ed37f129e0070"},
  {"type": "checkpoint", "label": "after-plan", "digest": "sha256:2b56c761ba95b8be977e0f23bbd0dd1e346a4376753ec7184cb927ab438d6e28"},
  {"type": "checkpoint", "digest": "sha256:fc60fff01a07ef93323c650f9a0e1c84bdbfad70c45ecf85389663a8be704677"},
  {"type": "spawn", "children": [{"key": "lexer", "input": {"part": "lexer"}}], "digest": "sha256:dd487e4e33e5f2ad4e7a6435529241390ef0f3d54980445446f990bc2ac4cb73"},
  {"type": "spawn", "children": [{"key": "ast", "controller": "reviewer", "input": null, "budget": {"max_steps": 20, "max_cost_usd": 0.5}, "grants": ["fs.read"]}, {"key": "lexer", "input": [1, "\u00e9"]}], "digest": "sha256:eb7829003d6bd68b9790589be920a36165fb529b2c58d7b1ab9c24d91b357d05"},
  {"type": "join", "runs": ["port/3/lexer", "port/3/ast"], "digest": "sha256:a5062459423fc9ff9ab705ef3be90c24dc17d6b73b9192f6e949a6617ddd4091"},
  {"type": "join", "digest": "sha256:44136fa355b3678a1146ad16f7e8649e94fb4fc21fe77e8310c060f61caaff8a"},
  {"type": "model", "name": "planner", "args": {"messages": [{"role": "user", "content": "{\"files\":[\"src/lib.rs\",\"src/main.rs\"],\"title\":\"Rename parse to read\"}"}], "structured": {"name": "plan", "schema": {"type": "object", "properties": {"risk": {"enum": ["low", "high"]}, "steps": {"type": "array", "items": {"type": "string"}}}, "required": ["risk", "steps"]}}}, "digest": "sha256:c1ccd189ac6fb017149d24c93a289aaf3df5f82b673a50934a6ce88e0a173a29"},
  {"type": "model", "name": "planner", "args": {"messages": [{"role": "user", "content": "{\"budget\":3,\"cmp\":\"a<b & c>d\",\"files\":[\"src/lib.rs\",\"src/main.rs\"],\"note\":\"na\u00efve \u2713 \ud83d\ude00\",\"ratio\":0.5,\"title\":\"Rename parse to read\"}"}], "tools": [{"name": "plan", "description": "Answer the request by calling plan with the result.", "input_schema": {"type": "object"}}]}, "digest": "sha256:d162e8803dc3dc7a71921c955c8e9cc1325270865c0c7a3b6d690d879848c32b"},
  {"type": "model", "name": "planner", "args": {"messages": [{"role": "user", "content": "{}"}], "tools": [{"name": "verdict", "description": "Answer the request by calling verdict with the result.", "input_schema": {"type": "object"}}]}, "digest": "sha256:cacdc2a3bd7e7db1ae46b9e4595c515070399cce77fbc77a16863bb47cf7e340"},
  {"type": "tool", "name": "workspace.fork", "args": {}, "digest": "sha256:44136fa355b3678a1146ad16f7e8649e94fb4fc21fe77e8310c060f61caaff8a"},
  {"type": "tool", "name": "workspace.apply_patch", "args": {"patch": "--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1 +1 @@\n-pub fn parse() {}\n+pub fn read() {}\n"}, "workspace": "ws_2", "digest": "sha256:524a9c7459d25e456eb5ae9430278371343a6e895de2e4e767d4969dad1fd9df"},
  {"type": "tool", "name": "workspace.discard", "args": {}, "workspace": "ws_2", "digest": "sha256:38295601ef5e7527d9e18fd176d12bba03191ad378037cce241a3aa3186772ac"}
]
```

#### 6.8.5 Handling a decide request

A script controller handles a decide request in this order:

1. It reads the state (section 6.8.2).
2. If the event is `start`: with a `pending` action, the request fails with `unexpected_event`; otherwise the
   journal is as read.
3. If the event is another one and there is a `pending` action: the event's `type` and `name` MUST equal those
   of `pending`, or the request fails with `unexpected_event`. The entry made from the event and the `args` of
   `pending` (section 6.8.3) is appended to the journal.
4. If there is no `pending` action: a `finish` event with an `error` (a `finish` the verification gate
   rejected, capability `verify`) is answered with `fail` with that error and the state `{"journal": …}`,
   without running the script; any other event fails the request with `unexpected_event`.
5. It replays the script (section 6.8.1) and replies. When the script asks for an action whose description is
   not valid, the request fails with `bad_arguments` (section 6.8.7). When the script ends having performed
   fewer actions than the journal records, the request fails with `not_deterministic`.

The script sees the outcome of every action, an error included, and may handle it. An error it does not handle
ends the run as section 6.8.6 says.

#### 6.8.6 Endings and custom events

| The script | Action of the reply |
|---|---|
| succeeds with an output, and a workspace when it names one | `finish` with that `output` (and `workspace`, capability `workspaces`) |
| gives up with a reason and data | `fail` with `{"code": "blocked", "message": <reason>}`; `data` is the data when it is an object, `{"detail": <data>}` for any other value, absent for `null` |
| fails with an error | `fail` with that error |
| ends because of an action error it did not handle | `fail` with `{"code": "blocked", "message": "a script action failed: <the error's message>", "data": {"cause": <the error>}}` |

A custom event the script emits (capability `emit`) is published with the reply that is decided when the script
emits it: an event emitted while replaying journal entries was published with an earlier reply and is not
repeated. In terms of section 6.8.1, the events emitted after the last journal entry was replayed and before
the script stops go into the reply's `emit`, in order. `data` is present when the script gave one, `null`
included.

#### 6.8.7 Errors and the journal bound

A script controller fails a decide request with an error reply (section 6.5), so the run fails with
`controller_failed` and this error in `data.cause`. The error has code `internal` and `data.reason`:

| `data.reason` | Other members | When |
|---|---|---|
| `not_deterministic` | `step` | A replayed action differs from journal entry `step` (counting from 0), or the script ended after `step` actions while the journal records more. |
| `unexpected_event` | | The event does not answer the pending action (section 6.8.5). |
| `bad_journal` | | The state is not a script's state (section 6.8.2). |
| `bad_arguments` | | The script asked for an action it cannot describe: arguments that are neither an object nor `null`, a name that is not a Name, a workspace that is not a WorkspaceId, an input schema that is neither an object nor a boolean, a custom event whose name is not a Name, a `spawn` whose `children` is not a non-empty array of child specifications (section 6.4), or a `join` whose `runs` is empty, names a run twice or holds a value that is not a RunId. The script does not see this as an error it could handle. |
| `awaited_outside` | | The script suspended on something other than an action of its context (in a language where that is possible). |
| `journal_limit` | `limit`, `size` | The state of the reply would be longer than the bound. |

`message` is for people. Programs branch on `code` and `data.reason` (section 4.1).

**The journal bound.** The journal travels in every decide request, so a script controller bounds it. The size
of a state is the length in bytes of the UTF-8 form of its RFC 8785 canonical form, which any language can
compute the same way. The bound is 1 048 576 bytes by default; an implementation that lets it be configured
clamps the value into 1 024 to 8 388 608. A reply whose state would be larger is not sent: the request fails
with `journal_limit`, `data.limit` the bound and `data.size` the size. The state written for a `finish` that the
gate rejected (section 6.8.5, step 4) is measured too. Large model outputs and tool values count in full, and
so do the values of `join`, with the children's outputs, diffs and evidence: a script that joins large outputs
needs a larger bound, or joins fewer children at a time.

#### 6.8.8 The reference script `journal-echo` and the fixtures

`journal-echo` is a script that does what its task input says, so that recorded conversations can test a
script controller in any language. Its input is `{"steps": [...]}`; it performs the steps in order:

| Step | It does | It adds to the results |
|---|---|---|
| `{"do": "model", "name", "args"?}` | the action `model` | `{"value": v}`, or `{"error": e}` |
| `{"do": "tool", "name", "args"?, "workspace"?}` | the action `tool` | `{"value": v}` plus `"evidence"` when the event carried evidence, or `{"error": e}` |
| `{"do": "input", "prompt", "schema"?}` | the action `input` | `{"value": v}`, or `{"error": e}` |
| `{"do": "checkpoint", "label"?}` | the action `checkpoint` | `{"value": {}}`, or `{"error": e}` |
| `{"do": "spawn", "children"}` | the action `spawn` | `{"value": v}`, or `{"error": e}` |
| `{"do": "join", "runs"?}` | the action `join`, with `runs` when the step has them | `{"value": v}`, or `{"error": e}` |
| `{"do": "mcp_call", "server", "tool", "args"?, "max_rounds"?}` | the input loop below | what a `tool` step adds, for the outcome that ends the loop |
| `{"do": "emit", "name", "value"?}` | emits the custom event `name`, with `data` the `value` when the step has one | nothing |
| `{"do": "success", "output", "workspace"?}` | ends with `finish` | |
| `{"do": "blocked", "reason", "data"?}` | gives up (section 6.8.6) | |
| `{"do": "fail", "error"}` | ends with `fail` and that error | |

An action step may carry `"on_error": "raise"`: an error outcome is then not added to the results but ends the
script as an action error it did not handle (section 6.8.6). Without it (`"record"`, the default) the error is
added to the results. When the steps run out, the script succeeds with the output `{"results": [...]}`.

`mcp_call` is the loop of the script helpers for a tool of an MCP server that asks for input while it runs (the
reference runtime's MCP adapter describes the failure and the companion tool; revision 1.4, phase 3). It
performs the `tool` action `mcp.<server>.<tool>` with `args`. While the outcome is an error with code
`tool_failed` and `data.reason` `input_required`, it answers one round, at most `max_rounds` rounds (default 8,
clamped into 1 to 64):

1. When `max_rounds` rounds have been answered, the step ends with the error `{"code": "blocked", "message":
   "the MCP server <server> kept asking for input after <n> rounds"}`, `<n>` being `max_rounds`.
2. It reads `data.continuation` (a string) and `data.input_requests` (an object with at least one member). Each
   request is `{"kind": "elicitation", "prompt", "schema"?}`, with a string `prompt` and a `schema` that is an
   object or a boolean (`null` is absent), or `{"kind": "sampling", "role", "request"}`, with a Name `role` and
   an object `request`; other members are ignored. If any of this is missing or of another shape, the loop
   ends with the `input_required` error as it is.
3. For each key of `input_requests`, in the order of RFC 8785 (by UTF-16 code units), it performs the `input`
   action with the request's `prompt` and its `schema` when it has one (`elicitation`), or the `model` action on
   the request's `role` with its `request` as `args` (`sampling`). The value of each is the response under its
   key. An error of one of these actions ends the loop with that error.
4. It performs the `tool` action `mcp.<server>` with `{"continuation": <continuation>, "responses": {<key>:
   <value>, ...}}`. Its outcome is the next outcome of the loop.

The outcome that ends the loop is the step's: what it adds to the results, or the error it raises with
`"on_error": "raise"`. The data of `input_required` comes from the MCP server through the runtime's adapter, so
no shape of it fails the decide request. An input request of a kind the client did not declare to the server
(the reference adapter declares roots, elicitation and sampling only where the server's settings enable them)
fails the call with `tool_failed` and `data.reason` `undeclared_input`, which the loop does not answer.

Each file `fixtures/journal/<name>.jsonl` is a conversation: one line per decide request, `{"request": …,
"reply": …}`, or `{"request": …, "error": {"code": "internal", "data": {…}}}` for a request that fails. A
script controller running `journal-echo` passes a file when, fed every request in order, it returns each reply
(compared as JSON values) and fails each erroring request with `internal` and exactly the recorded `data`
(the message is not compared). Files named `echo-*` follow the replies of one or more runs; files named
`bad-*` feed states and events no runtime would send. `MANIFEST.json` lists every file with its number of
request lines and, where a conversation needs another bound, its `journal_limit`. `tools/journal_fixtures.py`
writes the files from a third implementation of this section, and `tools/validate.py` checks them
independently: the schemas of every request and reply, that each reply's state is the next request's, that
each `pending` records the action proposed with its digest, that every state is within the bound, and the error
lines.

#### 6.8.9 Child runs: `spawn` and `join`

A script controller that negotiates `children` (section 3.3) lets its script create child runs and wait for
them (section 10.11). Their actions are journaled like the others (revision 1.4, phase 3):

* A `spawn` entry is the `spawn` event with `args`: its `value` is `{"children": [{"key", "run"}, ...]}`, or its
  `error` the refusal, for example `validation_failed` (section 10.11). Its `args` is the digest of
  `{"children": [...]}`, the child specifications exactly as the action carries them (section 6.8.4).
* A `join` entry is the `join` event with `args`: its `value` is `{"children": [ChildResult, ...]}`, or its
  `error`. Its `args` is the digest of `{"runs": [...]}`, or of `{}` when the action names no `runs`.
* Neither has a `name`. Replay compares their `type` and `args`, as for the other actions (section 6.8.1).
* The runtime derives the run IDs of the children from the `spawn` (section 6.4), so a replay returns the IDs
  the journal recorded, and a script may name them in a later `join`.
* A `join` value counts in full against the journal bound (section 6.8.7).

A script controller that does not negotiate `children` does not offer these actions to its script; a runtime
refuses them from a controller that did not negotiate the capability (section 6.5).

## 7. Contract 3: runtime and adapter

The runtime invokes adapters by name. An adapter linked into the runtime is called as a function. An adapter in
a worker, or in the host, is called with the messages of this section. Version 1 defines these kinds of adapter
that can be reached over the wire:

| Kind | Adapter capability name | Provided by |
|---|---|---|
| tool | `tool:<name>` | workers, hosts |
| model | `model:<name>` | workers, hosts |
| policy | `policy:<name>` | hosts; workers with the worker capability `policies` (revision 1.4) |
| context builder | `context:<name>` | hosts with the host capability `provide`, workers with the worker capability `provide` (section 7.9, revision 1.4) |
| observer | `observer:<name>` | hosts with the host capability `provide`, workers with the worker capability `provide` (section 7.9, revision 1.4) |

The names `context:<name>` and `observer:<name>` are targets of `invoke` when a host or a worker provides a
context builder or an observer (section 7.9, protocol 1.4). `verifier:<name>` stays reserved. A verifier is a
tool that returns evidence; the runtime binds that evidence to the candidate revision and gates `finish` on it
(sections 5.3 and 10.9).

Do not confuse an *adapter capability* (`tool:parity`, the target of an `invoke`) with a *protocol capability*
(`input`, a negotiated feature of section 3).

### 7.1 Worker lifecycle

The runtime starts a worker with the command given in the run configuration, with exactly the environment the
configuration describes (section 9), and talks to it over the worker's standard input and output as described
in section 2.3. Unless the worker is configured with `handshake: false`, the first message is `hello`.

A worker may serve several runs and several requests at once. A worker that handles one request at a time is
conforming: requests simply queue in the pipe. The runtime MAY stop a worker at any time by closing its input,
and MAY start it again later; a worker MUST NOT keep state that a run depends on across requests.

A *remote worker* is not started by the runtime: it connects over HTTP, announces what it provides and leases
requests (section 11.6). It handles the same messages as a worker on a pipe.

### 7.2 hello

Request, sent by the runtime. The members are at the top level of the message (host operations, by contrast,
use `params`).

<!-- members: schema/adapter.schema.json#/$defs/WorkerHelloRequest -->
| Member | Type | Required | Meaning |
|---|---|---|---|
| `v` | Version | yes | Protocol major version, carried by every message as `v`. These schemas describe version 1. |
| `op` | `"hello"` | yes | Always `"hello"`. |
| `id` | MessageId | yes | Identifier that correlates a request with its reply and stream items. Unique among the requests in flight in one direction of one connection. |
| `protocol` | ProtocolRange | yes | Inclusive range of protocol major versions a peer can speak. |
| `runtime` | PeerInfo | yes | Name and version of an implementation, for diagnostics only. |
| `capabilities` | Capabilities | yes | Protocol capabilities a peer supports. |

<!-- fixture: fixtures/valid/adapter/WorkerHelloRequest/all-capabilities.json -->
```json
{
  "v": 1,
  "op": "hello",
  "id": "hello",
  "protocol": {
    "min": 1,
    "max": 1
  },
  "runtime": {
    "name": "reins",
    "version": "0.1.0"
  },
  "capabilities": [
    "model",
    "tool",
    "finish",
    "fail",
    "input",
    "checkpoint",
    "signal",
    "emit",
    "children",
    "verify",
    "workspaces",
    "budget"
  ]
}
```

Reply:

<!-- members: schema/adapter.schema.json#/$defs/WorkerHelloResult -->
| Member | Type | Required | Meaning |
|---|---|---|---|
| `protocol` | integer ≥ 1 | yes | Version chosen from the offered range. |
| `worker` | PeerInfo | yes | Name and version of an implementation, for diagnostics only. |
| `capabilities` | Capabilities | yes | Protocol capabilities a peer supports. |
| `provides` | WorkerProvides | yes | What a worker serves. |

`provides` lists what the worker serves. Each member is optional; an absent member means none.

| Member | Items | Invoked as |
|---|---|---|
| `controllers` | ProvidedController: `{name, description?, capabilities?}` | `decide` with `controller` set to the name when the worker provides more than one |
| `tools` | tool specifications (section 5.2) | `invoke` with `capability` `tool:<name>` |
| `models` | ProvidedModel: `{name, description?, features?}` | `invoke` with `capability` `model:<name>`; the name is what `config.models.<role>.provider` refers to |
| `policies` | `{name, description?}` | `invoke` with `capability` `policy:<name>` (section 7.8); only with the worker capability `policies` (revision 1.4) |
| `context_builders` | `{name, description?}` | `invoke` with `capability` `context:<name>` (section 7.9); only with the worker capability `provide` (revision 1.4) |
| `observers` | `{name, description?}` | `invoke` with `capability` `observer:<name>` (section 7.9); only with the worker capability `provide` (revision 1.4) |

The members of an item beyond `name` and `description` (a controller's `capabilities`, a model's `features`)
and the members `context_builders` and `observers` require the worker capability `provide` (revision 1.4): the
worker lists `provide` in its result, which it may do only when the runtime's request listed it, and a result
that carries them without it is not valid. `capabilities` of a controller are the capabilities it handles
(section 3.2): the set that governs its runs is the base set plus the names in both that list and the runtime's
request. `features` of a model are the chat features it supports (section 7.7).

<!-- members: schema/common.schema.json#/$defs/ProvidedController -->
| Member | Type | Required | Meaning |
|---|---|---|---|
| `name` | Name | yes | The controller's name. |
| `description` | string | no | What the controller does, for people. |
| `capabilities` | Capabilities | no | The capabilities this controller handles (section 3.2). Sent only once the runtime listed `provide`. |

<!-- members: schema/common.schema.json#/$defs/ProvidedModel -->
| Member | Type | Required | Meaning |
|---|---|---|---|
| `name` | Name | yes | The model provider's name, which `config.models.<role>.provider` refers to. |
| `description` | string | no | What the model is, for people. |
| `features` | ChatFeatures | no | The chat features this model supports (section 7.7). Absent means none. Sent only once the runtime listed `provide`. |

<!-- fixture: fixtures/valid/adapter/WorkerHelloReply/per-controller-capabilities.json -->
```json
{
  "v": 1,
  "id": "hello",
  "result": {
    "protocol": 1,
    "worker": {
      "name": "ci-runner",
      "version": "1.4.0"
    },
    "capabilities": [
      "model",
      "tool",
      "finish",
      "fail",
      "provide"
    ],
    "provides": {
      "controllers": [
        {
          "name": "script",
          "capabilities": [
            "input",
            "checkpoint",
            "signal",
            "run_info"
          ]
        },
        {
          "name": "triage"
        }
      ],
      "models": [
        {
          "name": "vision",
          "features": [
            "image"
          ]
        }
      ],
      "context_builders": [
        {
          "name": "repo-map",
          "description": "Adds the files the task names."
        }
      ],
      "observers": [
        {
          "name": "audit"
        }
      ]
    }
  }
}
```

<!-- fixture: fixtures/valid/adapter/WorkerHelloReply/controller-and-tool.json -->
```json
{
  "v": 1,
  "id": "hello",
  "result": {
    "protocol": 1,
    "worker": {
      "name": "port-worker",
      "version": "0.3.1"
    },
    "capabilities": [
      "model",
      "tool",
      "finish",
      "fail",
      "emit",
      "workspaces"
    ],
    "provides": {
      "controllers": [
        {
          "name": "port_package",
          "description": "Port one Go package to Rust."
        }
      ],
      "tools": [
        {
          "name": "parity",
          "description": "Run the Go and the Rust implementation on the same corpus and compare their outputs.",
          "input_schema": {
            "type": "object",
            "properties": {
              "package": {
                "type": "string"
              },
              "baseline": {
                "type": "string"
              }
            },
            "required": [
              "package",
              "baseline"
            ],
            "additionalProperties": false
          },
          "output_schema": {
            "type": "object",
            "properties": {
              "passed": {
                "type": "boolean"
              }
            },
            "required": [
              "passed"
            ]
          },
          "effects": [
            "fs.read",
            "exec"
          ],
          "idempotent": true,
          "isolation": "process"
        }
      ]
    }
  }
}
```

If the version ranges do not overlap the worker replies `unsupported_version` and the runtime does not use it.

### 7.3 invoke

<!-- members: schema/adapter.schema.json#/$defs/InvokeRequest -->
| Member | Type | Required | Meaning |
|---|---|---|---|
| `v` | Version | yes | Protocol major version, carried by every message as `v`. These schemas describe version 1. |
| `op` | `"invoke"` | yes | Always `"invoke"`. |
| `id` | CallId | yes | Call ID, unique per attempt. |
| `capability` | AdapterCapability | yes | Target of an `invoke` request: `<kind>:<name>` with kind one of tool, model, policy, context, verifier, observer. |
| `run` | RunId | yes | Identifier of a run. |
| `args` | object | yes | Arguments. For tools they were validated against `input_schema`. |
| `deadline_ms` | integer ≥ 1 | yes | Milliseconds the receiver has to send the final reply. |
| `effect` | EffectId | no | Effect this call executes. It is the same in every attempt of that effect. |
| `handles` | Handles | no | Scoped resource handles of one call. |
| `options` | object | no | Static configuration of the adapter taken from the run configuration. |

* `id` is the call ID. Every attempt has its own. Call IDs are unique within a run only, and the call ID is the
  `call` of the run's events (`tool.started`, `tool.completed`, bound evidence). A runtime gives an `invoke`
  the call ID as `id`, on a pipe and in a lease (section 11.6), except where the `id` must stay unique on a
  connection that has used the call ID before (section 2.3): an attempt sent again to a restarted worker, and
  the host connection, which carries the calls of every run (section 8.12). The reference runtime then
  appends `~<n>`, or prefixes the run. A receiver does not parse the `id` (section 2.4). A party that sees the
  calls of several runs and keeps state per call, such as a remote worker, keys it by `run` and `id`.
* `effect` is the stable effect ID of the action that the call executes. It is identical in every attempt of
  the same effect, across restarts. A tool that is not naturally idempotent can use it as a deduplication key.
  It is absent when the call does not execute a controller action (a policy query).
* `args` were validated by the runtime against the tool's `input_schema` before the call. A tool MAY validate
  again and reply `validation_failed`.
* `deadline_ms` is measured by the runtime from the moment it writes the request.
* `handles` carries the resources the call may use. Version 1 defines one handle, `workspace` (section 5.5).
  A call MUST NOT touch a resource for which it holds no handle, and MUST stay within the handle's `grants`.
* `options` carries static configuration from the run configuration. It is defined for model adapters
  (section 7.7) and absent otherwise.

<!-- fixture: fixtures/valid/adapter/InvokeRequest/tool-with-workspace.json -->
```json
{
  "v": 1,
  "op": "invoke",
  "id": "call_7",
  "capability": "tool:parity",
  "run": "run_1",
  "args": {
    "package": "parser",
    "baseline": "art_12"
  },
  "deadline_ms": 30000,
  "effect": "run_1/6",
  "handles": {
    "workspace": {
      "id": "ws_1",
      "kind": "local",
      "root": "/srv/checkouts/parser",
      "revision": "rev_5",
      "grants": [
        "fs.read",
        "exec"
      ]
    }
  }
}
```

### 7.4 Reply and stream items

Success:

<!-- members: schema/adapter.schema.json#/$defs/InvokeReply -->
| Member | Type | Required | Meaning |
|---|---|---|---|
| `v` | Version | yes | Protocol major version, carried by every message as `v`. These schemas describe version 1. |
| `id` | CallId | yes | Identifier of one adapter invocation attempt, unique within its run. It is the `id` of the `invoke` request, except on the host connection (section 8.12). |
| `value` | any JSON | yes | Result. For tools it is validated against `output_schema`. |
| `evidence` | array of Evidence | no | Observations of the call. The engine binds them. |

`value` is REQUIRED; a call with nothing to return sends `null`. For a tool the runtime validates `value`
against `output_schema` if the tool declared one.

<!-- fixture: fixtures/valid/adapter/InvokeReply/value-with-evidence.json -->
```json
{
  "v": 1,
  "id": "call_7",
  "value": {
    "passed": true,
    "compared": 128
  },
  "evidence": [
    {
      "name": "parity",
      "passed": true,
      "summary": "128 of 128 outputs match",
      "data": {
        "corpus": "art_12"
      }
    }
  ]
}
```

Failure is an error reply (section 4). Section 4.4 lists the codes an adapter may use.

While a call runs, the adapter MAY send stream items:

<!-- members: schema/adapter.schema.json#/$defs/InvokeDelta -->
| Member | Type | Required | Meaning |
|---|---|---|---|
| `v` | Version | yes | Protocol major version, carried by every message as `v`. These schemas describe version 1. |
| `id` | CallId | yes | Identifier of one adapter invocation attempt, unique within its run. It is the `id` of the `invoke` request, except on the host connection (section 8.12). |
| `delta` | any JSON | yes | Increment. Model adapters with canonical shapes send ChatDelta. |

Deltas are progress for the host only. The runtime forwards them as ephemeral events (`model.delta`,
`tool.progress`), may merge or drop them when a consumer is slow, and never gives them to the controller. The
final reply MUST contain the complete result; a receiver MUST NOT have to assemble the result from deltas.

The deltas of a model call whose `args` are a `ChatRequest` (section 7.7) MUST be `ChatDelta`s. The runtime
validates each against `ChatDelta`, drops one that fails and logs it; the call itself goes on (protocol 1.3).
Other deltas are free-form. A host treats every `delta` as untrusted data in any case.

### 7.5 Deadlines, cancellation and late replies

When the deadline of a call passes, or the run is cancelled, the runtime closes the request on its side: the
effect fails with `deadline_exceeded` or `cancelled`. It then SHOULD tell the adapter to stop:

<!-- members: schema/adapter.schema.json#/$defs/CancelNotification -->
| Member | Type | Required | Meaning |
|---|---|---|---|
| `v` | Version | yes | Protocol major version, carried by every message as `v`. These schemas describe version 1. |
| `op` | `"cancel"` | yes | Always `"cancel"`. |
| `id` | MessageId | yes | The `id` of the request to stop. |

<!-- fixture: fixtures/valid/adapter/CancelNotification/cancel-call.json -->
```json
{
  "v": 1,
  "op": "cancel",
  "id": "call_7"
}
```

A `cancel` is never answered. On receiving it an adapter SHOULD stop the work for that `id` and release its
resources. It MAY still send a final reply, conventionally an error with code `cancelled`; the runtime
discards it. A `cancel` for an `id` the adapter does not know, or has already answered, MUST be ignored. The
runtime MAY also send `cancel` for a `decide` request.

A reply or stream item that arrives after the runtime closed the request is *late*. The runtime MUST discard
it, MUST NOT let it change any state, and SHOULD log it.

### 7.6 Tools

A tool is declared by its specification (section 5.2). For every `tool` action the runtime performs, in this
order: lookup, argument validation, the isolation check, the permission check (section 10.4), the invocation,
value validation, and the binding of evidence (section 10.9).

Obligations of a tool:

1. Declare every side-effect class it can cause. A tool MUST NOT cause an effect it did not declare.
2. Declare `idempotent` truthfully. After a restart the runtime invokes an idempotent tool again, and it never
   blindly invokes a tool again that is not idempotent (section 10.3).
3. Stay within the handles and their grants. Resolve every path against the workspace root and refuse paths
   that leave it, including through symbolic links. A call that needs a workspace handle and has none, or
   whose handle lacks a grant the tool needs, fails with `tool_failed` and `data.missing`: the missing effect
   classes, or `["workspace"]`. The runtime's grants check (section 10.4) normally prevents such a call.
4. Return evidence as observations only (`name`, `passed`, `summary`, `data`). A tool cannot bind evidence to
   a revision; a reply that tries is invalid.
5. Treat `args` as untrusted. They frequently originate in model output.

### 7.7 Models and the canonical chat shapes

A `model` action names a role. The run configuration binds the role to a provider and, optionally, a model
identifier and options. For a provider served by a worker or by the host, the runtime sends `invoke` with
`capability` `model:<provider>`, `args` equal to the action's `args`, and `options`:

<!-- members: schema/adapter.schema.json#/$defs/ModelCallOptions -->
| Member | Type | Required | Meaning |
|---|---|---|---|
| `role` | Name | yes | Model role the controller named. |
| `model` | string | no | Provider's model identifier from the run configuration. |
| `options` | object | no | Provider options from the run configuration. |

Credentials are never part of `options` (section 12).

The live adapters and the default coding loop use the following shapes, defined in
[`model.schema.json`](schema/model.schema.json). A controller that uses them works with any conforming provider.

`args` of the action, `ChatRequest`:

<!-- members: schema/model.schema.json#/$defs/ChatRequest -->
| Member | Type | Required | Meaning |
|---|---|---|---|
| `system` | string | no | System prompt. |
| `messages` | array of Message | yes | The conversation so far, oldest first. |
| `tools` | array of ChatTool | no | Tools the model may propose to call. |
| `max_tokens` | integer ≥ 1 | no | Upper bound on output tokens. |
| `temperature` | number ≥ 0 | no | Sampling temperature. Omitted from the provider request when the bound model does not accept it. |
| `stop` | array of string | no | Stop sequences. |
| `options` | object of object | no | Provider-specific options, one member per provider name. An adapter reads only its own member. |
| `structured` | StructuredRequest | no | Ask for one JSON value that satisfies a schema instead of free text (below). Cannot be combined with `tools`. Needs the chat feature `structured`. Revision 1.4. |

A message, `Message`:

<!-- members: schema/model.schema.json#/$defs/Message -->
| Member | Type | Required | Meaning |
|---|---|---|---|
| `role` | `"user"` \| `"assistant"` | yes | Who wrote the message. |
| `content` | string or array of blocks | yes | A string, or an array of content blocks. |
| `raw` | object | no | Provider-specific content of this message, one member per provider name. An adapter for that provider sends it instead of `content`; other adapters ignore it. |

The blocks of `content`:

| Block | Members |
|---|---|
| `text` | `text` |
| `tool_use` | `id`, `name`, `input`: a tool call the model proposed in an earlier turn |
| `tool_result` | `tool_use_id`, `content` (a string, or `text` and `image` blocks), `is_error` (optional) |
| `image` | `source`: an image (revision 1.4) |
| `document` | `source`, `title` (optional): a document (revision 1.4) |

`raw` mirrors `raw` of `ChatOutput`. Some providers return content the canonical blocks cannot express and
require it back unchanged on later requests: signed reasoning blocks are the common case, and a provider can
reject a conversation whose history was edited. To continue a conversation, a controller appends the assistant
message with `content` built from the output (`text` and the `tool_calls` as `tool_use` blocks) and `raw`
copied from the output's `raw`. An adapter that finds its own member in `raw` sends what that member holds
(each adapter documents the shape, for example `raw.anthropic.content` is the provider's content blocks)
instead of translating `content`. `raw` holds the provider's own content unchanged, so it uses the provider's
names, not the protocol's: a tool the protocol calls `workspace.read` can appear in `raw` as `workspace_read`
when the provider does not accept `.` in names; an adapter for another provider uses `content` and ignores `raw`, so a
conversation can move between providers. `raw` is optional and only ever added: a conversation without it is
as valid as before, and `content` stays the canonical record of what was said.

A context builder (section 9, `context`) that adds content to a `ChatRequest` keeps it a `ChatRequest`, for
example by extending `system`; the reference implementation appends the selected files to `system`.

Provider-specific settings go under `options.<provider>`; an adapter reads only its own member and ignores
the others. An adapter that cannot honor an optional member for the bound model (`temperature` and `stop` on a
provider that does not accept them) MUST omit it from the provider request rather than fail the call.

`value` of the event, `ChatOutput`:

<!-- members: schema/model.schema.json#/$defs/ChatOutput -->
| Member | Type | Required | Meaning |
|---|---|---|---|
| `text` | string | yes | Concatenated text output; empty when the model produced none. |
| `tool_calls` | array of ToolCall | yes | Tool calls the model proposed; empty when there are none. |
| `stop` | `"end"` \| `"tool_calls"` \| `"max_tokens"` \| `"stop_sequence"` \| `"refusal"` | yes | Why the model stopped. |
| `usage` | ModelUsage | yes | Resources consumed by one model call. |
| `raw` | object | no | Provider-specific output, one member per provider name. |
| `structured` | any JSON | no | The answer of a request with `structured`: one JSON value that satisfies its schema. Present exactly when the request had `structured` and the call succeeded. Revision 1.4. |

`tool_calls` items are `{id, name, args}`. They are proposals written by the model: `name` and `args` are
untrusted and unvalidated. `stop` says why the model stopped. An adapter maps its provider's reasons onto the
five canonical values; a provider-side content refusal is `refusal`, with `text` possibly empty.

Deltas of a model adapter, `ChatDelta`, carry at least one of `text` (the next fragment of text), `tool_call`
(`{index, id?, name?, args_delta?}`, the next fragment of a proposed call) and `usage`.

<!-- fixture: fixtures/valid/model/ChatOutput/tool-calls.json -->
```json
{
  "text": "",
  "tool_calls": [
    {
      "id": "toolu_1",
      "name": "workspace.read",
      "args": {
        "path": "shout.py"
      }
    },
    {
      "id": "toolu_2",
      "name": "exec.run",
      "args": {
        "command": [
          "pytest",
          "-q"
        ]
      }
    }
  ],
  "stop": "tool_calls",
  "usage": {
    "input_tokens": 640,
    "output_tokens": 96,
    "cache_read_tokens": 512,
    "cache_write_tokens": 0,
    "cost_usd": 0.0031
  }
}
```

If the bound provider fails with `model_failed` or `deadline_exceeded` and the role has `fallback` bindings,
the runtime tries them in order. Each attempt is its own call. The controller sees only the final outcome.

**Images and documents (revision 1.4).** A `user` message may carry `image` and `document` blocks, and the
`content` of a `tool_result` block may carry `image` blocks. An `assistant` message never carries them: the
runtime refuses such a request with `validation_failed`, stage `input`, and `data.path` the block (the schema
allows them, because `Message` serves both roles; `raw` covers what a provider replays).

<!-- members: schema/model.schema.json#/$defs/ImageBlock -->
| Member | Type | Required | Meaning |
|---|---|---|---|
| `type` | `"image"` | yes | Always `"image"`. |
| `source` | MediaSource | yes | The image: base64 with `media_type` `image/png`, `image/jpeg`, `image/gif` or `image/webp`, or an artifact. |

<!-- members: schema/model.schema.json#/$defs/DocumentBlock -->
| Member | Type | Required | Meaning |
|---|---|---|---|
| `type` | `"document"` | yes | Always `"document"`. |
| `source` | MediaSource | yes | The document: base64 with `media_type` `application/pdf` or `text/plain`, plain text, or an artifact. |
| `title` | string | no | A title for the document, which some providers show the model. |

`MediaSource` is one of three closed objects, told apart by `type`:

| `type` | Members | Meaning |
|---|---|---|
| `base64` | `media_type`, `data` | The bytes, in RFC 4648 base64, and their media type. |
| `artifact` | `ref`, `run` (optional) | An artifact of the run, or with `run` of one of its descendants (section 5.4). |
| `text` | `media_type` (`text/plain`), `data` | Plain text, for a `document` only. |

The media types an `image` and a `document` accept are in the schema, so a block with another one is not valid.
The runtime does not inspect the bytes: a `media_type` that claims PNG for other bytes is passed on as
claimed. Before the call, after the feature check below and before the model effect is marked started, the
runtime replaces each `artifact` source with a `base64` source holding the artifact's bytes and media type, so
a provider, whether in the runtime, the host or a worker, only ever sees `base64` and `text` sources and needs
no access to artifacts. An artifact that is not in the run's scope (section 5.4) fails the call with
`validation_failed`, stage `input`, and `data.cause` the `not_found` error; one whose media type the block does
not accept fails it the same way, with `data.path` the source. The action's recorded `args` keep the reference.
The runtime bounds the decoded bytes of one block (`media.item_bytes`, default 5 MiB, at most 8 MiB) and of all
blocks of one call (`media.call_bytes`, default 8 MiB, at most 10 MiB); a request over either fails with
`validation_failed`, stage `input`, `data.reason` `too_large`, `data.limit` and `data.bound` the setting.

<!-- fixture: fixtures/valid/model/ChatRequest/tool-result-with-image.json -->
```json
{
  "messages": [
    {
      "role": "user",
      "content": "Take a screenshot of the failing page."
    },
    {
      "role": "assistant",
      "content": [
        {
          "type": "tool_use",
          "id": "toolu_1",
          "name": "browser.screenshot",
          "input": {
            "url": "http://127.0.0.1:8000/"
          }
        }
      ]
    },
    {
      "role": "user",
      "content": [
        {
          "type": "tool_result",
          "tool_use_id": "toolu_1",
          "content": [
            {
              "type": "text",
              "text": "Screenshot of the page."
            },
            {
              "type": "image",
              "source": {
                "type": "artifact",
                "ref": "binary_0a1b2c3d4e5f6071"
              }
            }
          ]
        }
      ]
    }
  ],
  "tools": [
    {
      "name": "browser.screenshot",
      "description": "Take a screenshot.",
      "input_schema": {
        "type": "object"
      }
    }
  ]
}
```

**Structured output (revision 1.4).** A request with `structured` asks for one JSON value that satisfies a
schema, instead of free text or tool calls:

<!-- members: schema/model.schema.json#/$defs/StructuredRequest -->
| Member | Type | Required | Meaning |
|---|---|---|---|
| `name` | Name | yes | A name for the answer, which providers that answer through a forced tool use as the tool's name. |
| `description` | string | no | What the answer is, for the model. |
| `schema` | JsonSchema | yes | The JSON Schema the answer must satisfy. |

`structured` cannot be combined with `tools`: providers implement it as a forced tool, which would make the
other tools unusable. A controller that wants the model to choose between tools and an answer uses tools. The
answer is the output's `structured`; `text` is then `""` and `tool_calls` `[]`, unless the provider also
produced text, which is kept, and `stop` is `end`. The runtime checks the answer: an output without
`structured` fails the call with `model_failed` and `data.reason` `no_structured_output`, which fallback
bindings retry like any `model_failed` (a `structured` of `null` is an answer, which the schema decides; the
script helpers of section 6.8.3 read it as none); a `structured` that fails the schema fails it with
`validation_failed`, stage `output`, and `data.path` under `/structured`. A schema that does not compile fails
the call before it is made, with `validation_failed`, stage `input`, and `data.path` `/structured/schema`. A
schema whose check would be too costly still decides the answer exactly, but the failure is reported without
detail.

<!-- fixture: fixtures/valid/model/ChatRequest/structured.json -->
```json
{
  "messages": [
    {
      "role": "user",
      "content": "{\"diff\":\"art_31\",\"task\":\"Review the patch.\"}"
    }
  ],
  "structured": {
    "name": "review",
    "description": "The verdict on the patch.",
    "schema": {
      "type": "object",
      "properties": {
        "verdict": {
          "enum": [
            "approve",
            "revise"
          ]
        },
        "reasons": {
          "type": "array",
          "items": {
            "type": "string"
          }
        }
      },
      "required": [
        "verdict",
        "reasons"
      ],
      "additionalProperties": false
    }
  }
}
```

**Chat features (revision 1.4).** `structured`, `image` and `document` are *chat features*, which a provider
declares it supports:

| Feature | A request uses it when it has |
|---|---|
| `structured` | the member `structured` |
| `image` | an `image` block, in a message or in a `tool_result` |
| `document` | a `document` block |

A model served by a host or a worker declares its features in `ProvidedModel.features` (sections 7.2 and 8.12);
a built-in provider declares them in its implementation. The features of a role are those every binding of the
role (the provider and each fallback) declares. The runtime refuses a `model` action whose `args` are a
`ChatRequest` that uses a feature the role lacks, with `validation_failed`, stage `input`, `data.path` the
first member or block that uses it, `data.reason` `unsupported_feature` and `data.feature` the feature. The
check runs after the context builder (a builder that adds an image is checked too) and before the model effect
is marked started, so no provider sees a request it did not declare it can handle. A provider of revision 1.3
declares no features and so never receives the new members or blocks. A controller learns the features of each
role from `run_info.models` (section 6.1).

**The tool convention.** For a provider without the feature `structured`, the ask helpers of the bindings
(`ctx.model(role).<method>(**fields)` in Python, `ctx.ask(role, method, fields)` in TypeScript and
`ctx.Ask(role, method, fields)` in Go, added in revision 1.4) use a tool instead: one `user` message whose
`content` is the RFC 8785 JSON of the fields, and one tool named after the method, with the `description`
`Answer the request by calling <method> with the result.` and the `input_schema` `{"type": "object"}`; the
answer is the `args` of the model's first call of that tool, and a model that does not call it fails the
helper with `validation_failed`. The Python and TypeScript helpers are unchanged, so journals written with them
keep replaying, and the Go helper writes the same bytes (section 6.8.3). The helper `structured(role, name,
fields, schema)` of every binding uses `structured` instead (section 6.8.3).

### 7.8 Policies

A host can serve the policy of a run (`config.policy` is `{"kind":"host","name":…}`). The runtime then asks
the host before every tool action that passed the grants check, with `invoke` and `capability`
`policy:<name>`. `args` is a `PolicyQuery`:

<!-- members: schema/adapter.schema.json#/$defs/PolicyQuery -->
| Member | Type | Required | Meaning |
|---|---|---|---|
| `effect` | EffectId | yes | Stable identifier of the effect of one accepted decision. It equals the `id` of the decide request whose reply proposed the action, and it does not change when the effect is attempted again. |
| `tool` | Name | yes | Name of a controller, tool, model role, model provider, policy, worker, evidence item or custom event: 1 to 128 characters from A-Z a-z 0-9 _ . - and not starting with . or -. |
| `args` | object | yes | Exact arguments of the tool action. |
| `args_hash` | Digest | yes | Digest of the RFC 8785 canonical form of `args`. |
| `effects` | EffectClasses | yes | Declared effects of the tool. |
| `workspace` | WorkspaceId | no | Identifier of a workspace handle, scoped to a run. |
| `workspace_revision` | RevisionId | no | Identifier of one content state of a workspace. Within a run, equal revision identifiers imply identical workspace content. |
| `paths` | Paths | no | Paths the call touches, when the tool can tell. |
| `patch_ref` | ArtifactId | no | Diff the call would apply, when it is a patch. |

The reply's `value` is a `PolicyDecision`:

<!-- members: schema/adapter.schema.json#/$defs/PolicyDecision -->
| Member | Type | Required | Meaning |
|---|---|---|---|
| `decision` | PolicyDecisionKind | yes | Outcome of a policy evaluation. |
| `reason` | string | no | Why, for people. Reported in `policy.decided`. |
| `deadline_ms` | integer ≥ 1 | no | With `defer`: milliseconds after which the approval request expires. |

A worker can serve the policy instead (`config.policy` is `{"kind":"worker","worker":…,"name":…}`, host
capability `worker_policies`, worker capability `policies`): the runtime sends it the same `invoke`, on the
worker's connection or, for a remote worker, as a lease (section 11.6). A policy query has no effect, so a
query that was interrupted is simply asked again. Revision 1.4.

If the reply is an error, is invalid or does not arrive within its deadline, or the worker is gone, the
decision is `deny`. A policy decides; it cannot widen the grants of the run.

The `deadline_ms` of a policy query is the time the runtime waits for the decision; it can be shorter than
`config.deadlines.decide_ms` when the run's `max_elapsed_ms` leaves less. When the runtime stops waiting (the
deadline, or a cancellation of the run) it sends `cancel` for the query (section 7.5). Revision 1.4.

<!-- fixture: fixtures/valid/adapter/InvokeRequest/policy-query-hashed.json -->
```json
{
  "v": 1,
  "op": "invoke",
  "id": "call_12",
  "capability": "policy:project",
  "run": "run_42",
  "args": {
    "effect": "run_42/5",
    "tool": "workspace.apply_patch",
    "args": {
      "patch_ref": "diff_21"
    },
    "args_hash": "sha256:41012274788a149f203b21768d52ece6d5a65936c5ffc668ba8d4ce60267094f",
    "effects": [
      "fs.write"
    ],
    "workspace": "ws_1",
    "workspace_revision": "rev_5",
    "paths": [
      "shout.py"
    ],
    "patch_ref": "diff_21"
  },
  "deadline_ms": 10000
}
```

### 7.9 Context builders and observers served on the wire

A host (host capability `provide`, section 8.15) or a worker (worker capability `provide`, section 7.2; a remote
worker in its second announcement, section 11.6) may provide context builders and observers (revision 1.4).

**Context builders.** `config.context.builder` names the builder of a run (section 9): one built into the
runtime, or one a host or a worker provides. The runtime looks the name up among its own builders, the pipe
host's (under the origin rule of section 8.12) and the run's workers. A name that no source provides, or more
than one, refuses the run with `validation_failed`, stage `config`, and `data.path` `/config/context/builder`:
no source has precedence.

The runtime invokes a served builder once per model attempt, where it would call a built-in one: before the
model effect is marked started. The `invoke` has `capability` `context:<name>`, `run`, `effect` the model
action's effect, `deadline_ms` what remains of the model call's deadline, `options` the run's
`config.context.options`, and `handles` the run's default workspace with the grants
`config.grants ∩ the workspace's grants ∩ {fs.read}`. A run without `fs.read` sends no handle. Only the default
workspace is sent, so a builder never writes and never sees a fork the controller did not name. `args` is a
`ContextArgs`:

<!-- members: schema/adapter.schema.json#/$defs/ContextArgs -->
| Member | Type | Required | Meaning |
|---|---|---|---|
| `role` | Name | yes | The model role of the action. |
| `args` | object | yes | The model action's `args`, usually a ChatRequest (section 7.7). |
| `max_tokens` | integer ≥ 1 | no | `config.context.max_tokens`, when present. |
| `max_bytes` | integer ≥ 1 | no | `config.context.max_bytes`, when present. |

<!-- fixture: fixtures/valid/adapter/InvokeRequest/context-builder.json -->
```json
{
  "v": 1,
  "op": "invoke",
  "id": "run_42/c3",
  "capability": "context:repo-map",
  "run": "run_42",
  "args": {
    "role": "coder",
    "args": {
      "messages": [
        {
          "role": "user",
          "content": "Return an empty string if the input is empty."
        }
      ],
      "max_tokens": 1024
    },
    "max_tokens": 32000
  },
  "deadline_ms": 120000,
  "effect": "run_42/3",
  "options": {
    "max_files": 20
  },
  "handles": {
    "workspace": {
      "id": "ws_1",
      "kind": "local",
      "root": "/srv/checkouts/parser",
      "revision": "rev_5",
      "grants": [
        "fs.read"
      ]
    }
  }
}
```

The value of the reply is a `ContextValue`:

<!-- members: schema/adapter.schema.json#/$defs/ContextValue -->
| Member | Type | Required | Meaning |
|---|---|---|---|
| `args` | object | yes | The assembled `args` of the model call. A ChatRequest stays a ChatRequest. |
| `items` | array of ContextItem | yes | What the builder put into the context, as `context.assembled` reports it. |
| `tokens` | integer ≥ 0 | no | Estimated size of the assembled context in tokens. |

The runtime checks the value: at most `context.items` items (default 4 096, at most 65 536); assembled `args`
that are still a `ChatRequest` when the original was one; and the chat features they use against the role's
(section 7.7). A value that fails a check fails the model call with `model_failed`, `data.cause` a
`validation_failed` error with stage `output`. A builder that fails or does not answer before its deadline fails
the call as a built-in builder does. No provider was asked, so no fallback binding is tried (section 7.7). A
fallback that is tried because a provider failed assembles the context again. A builder only reads, so its
`invoke` is idempotent, and over a lease it may be leased again. The event `context.assembled` names the served
builder in `builder` and records the items it returned (section 10.13). Nothing new is written: the assembled
`args` are the model call's, and `context.assembled` commits with `model.started`. After a crash the recovered
run assembles again.

**Observers.** An observer receives the committed events of runs, redacted as the runtime's own observers see
them: payloads removed and credential-like strings masked. It never receives ephemeral deltas. Its scope has no
configuration member:

* an observer a host provides receives the events of every run the pipe host serves under the origin rule
  (section 8.12): the runs a pipe operation started or recovered;
* an observer a worker provides receives the events of the runs whose `config.workers` names that worker.

The runtime delivers events in batches, with an `invoke` whose `capability` is `observer:<name>`, `run` the run,
`deadline_ms` `observers.deadline_ms` (default 10 000), and no `effect` and no `handles`. `args` is an
`ObserverArgs`:

<!-- members: schema/adapter.schema.json#/$defs/ObserverArgs -->
| Member | Type | Required | Meaning |
|---|---|---|---|
| `events` | array of AnyEvent | yes | Events of the run of the `invoke`, oldest first. |
| `dropped` | integer ≥ 1 | no | Events of the run dropped since the previous batch because the queue was full. Absent means none. |

The reply's value is ignored (`{}` is conventional), and an error reply is logged without its content. One batch
per observer and run is in flight at a time. A batch holds at most `observers.batch_events` events (default 256)
and `observers.batch_bytes` bytes (default 1 MiB); the queue per observer and run holds at most
`observers.queue_events` events (default 1 024) and `observers.queue_bytes` bytes (default 4 MiB), and when it is
full the oldest events are dropped and counted in the next batch's `dropped`. Delivery is best effort, at most
once, and in order within a run. Nothing about an observer affects a run: no store write, no error reaches the
run, and a slow observer only loses events. When a run reaches a final status its queue is flushed for at most
`observers.flush_ms` (default 5 000) and then discarded. After a crash, events committed but not yet delivered
are lost, and a recovery in another process delivers from the next commit. Over a lease an observer `invoke` is
not leased again after its lease expires; its events count as dropped. For a complete record, read `events`
(section 8.4).

<!-- fixture: fixtures/valid/adapter/InvokeRequest/observer-batch.json -->
```json
{
  "v": 1,
  "op": "invoke",
  "id": "obs_9",
  "capability": "observer:audit",
  "run": "run_42",
  "args": {
    "events": [
      {
        "type": "custom",
        "run": "run_42",
        "seq": 12,
        "name": "parity.checked",
        "data": {
          "passed": false,
          "mismatches": 3
        }
      }
    ],
    "dropped": 3
  },
  "deadline_ms": 10000
}
```

### 7.10 Artifacts of a call

A worker with the worker capability `artifacts` (section 3.3; revision 1.4) may read and create artifacts of a
run while a call of that run is in flight on its connection. It sends the runtime two requests, which the runtime
answers like any request (section 2.3). The worker's ids share the id space of the requests it sends; the
runtime's ids are not involved, because correlation is per direction.

**`artifact`** reads an artifact. `params` is a `WorkerArtifactParams`, and the result an `ArtifactResult`
(section 8.11):

<!-- members: schema/adapter.schema.json#/$defs/WorkerArtifactParams -->
| Member | Type | Required | Meaning |
|---|---|---|---|
| `invoke` | MessageId | yes | The `id` of the `invoke` or `decide` request in flight on this connection that the read belongs to. |
| `ref` | ArtifactId | yes | The artifact. |
| `run` | RunId | no | The run of the artifact: the run of the request, or a descendant. Absent means the run of the request. |
| `offset` | integer ≥ 0 | no | First byte to return. Absent means 0. |
| `limit` | integer 0 to 1 048 576 | no | Maximum number of bytes. Absent means 65536. 0 returns the descriptor only. |

<!-- fixture: fixtures/valid/adapter/WorkerArtifactRequest/baseline.json -->
```json
{
  "v": 1,
  "id": "w1",
  "op": "artifact",
  "params": {
    "invoke": "call_7",
    "ref": "art_12"
  }
}
```

**`put_artifact`** creates one. `params` is a `PutArtifactParams`, and the result the new `ArtifactRef`:

<!-- members: schema/adapter.schema.json#/$defs/PutArtifactParams -->
| Member | Type | Required | Meaning |
|---|---|---|---|
| `invoke` | MessageId | yes | The `id` of the `invoke` in flight that creates the artifact: on a worker connection the `id` of the request, on the host connection the host-connection invoke id (section 8.12). |
| `kind` | `"json"` \| `"text"` \| `"log"` \| `"binary"` | yes | What the artifact holds. `json` content is one JSON text; `text` and `log` content is UTF-8. Never `diff`. |
| `content` | string | yes | The content, encoded as `encoding` says. |
| `encoding` | `"utf8"` \| `"base64"` | no | `utf8` (absent means `utf8`): `content` is the text itself. `base64`: `content` is RFC 4648 base64 of the bytes. `binary` requires `base64`. |
| `media_type` | string | no | Media type of the content, when known. |

<!-- fixture: fixtures/valid/adapter/WorkerPutArtifactRequest/json.json -->
```json
{
  "v": 1,
  "id": "w3",
  "op": "put_artifact",
  "params": {
    "invoke": "call_7",
    "kind": "json",
    "content": "{\"failed\":[\"empty-input\"]}",
    "media_type": "application/json"
  }
}
```

The same rules hold for every peer: a worker on a pipe, a remote worker over HTTP (the lease steps
`artifact_read` and `artifact_put`, section 11.6) and a host-served tool (host capability `artifacts`, the host
operation `put_artifact`, section 8.16; a host reads with `artifact`, section 8.11).

* **When.** Only while the request named by `invoke` is in flight on that connection or lease. A `decide`
  request in flight allows reads only; an `invoke` of a tool allows both; an `invoke` of a model, a context
  builder, an observer or a policy allows neither. Otherwise the answer is `conflict` with `data.reason`
  `not_in_flight` and `data.invoke` (over HTTP, `lease_expired` once the lease is gone, and `conflict`
  `not_in_flight` with `data.lease` for a lease that does not allow it).
* **Kinds.** A peer creates `json`, `text`, `log` and `binary` artifacts, never `diff`: a diff artifact is a
  verified change that the runtime produced from a workspace (sections 5.4 and 5.6), and a peer-made one would
  be indistinguishable from it. `json` content must be one JSON text and `text` and `log` content UTF-8, or the
  request fails with `validation_failed`, stage `input`. References are content-addressed (section 5.4): putting
  the same content twice gives the same reference and one stored artifact.
* **Scope, by reference.** A peer reads an artifact only if its reference appears as a string anywhere in the
  request in flight (the `invoke`'s `args`, or the `decide` request's `input`, `state`, `event` or `run_info`),
  or if the same call created it. The runtime collects the strings of the request that have the form of an
  `ArtifactId`, at most `artifacts.call_reads` of them, when it sends the request; a reference beyond those is
  not readable. `run` may name the request's run or a descendant of it (section 10.11). A reference outside this
  scope, a reference beginning with `x-` (records private to the runtime), and an artifact that does not exist
  all answer `not_found` with `data.ref`, so that an unreferenced artifact cannot be told from a missing one.
* **Bounds.** The runtime bounds what one call may do:

  | Setting | Default | Bounds | Over it |
  |---|---|---|---|
  | `artifacts.put_bytes`: the bytes of one put | 4 194 304 | 4 096 to 8 388 608 | `validation_failed`, `reason` `too_large` |
  | `artifacts.call_puts`: puts per call | 64 | 1 to 1 024 | `validation_failed`, `reason` `too_many` |
  | `artifacts.call_bytes`: bytes put per call | 33 554 432 | 1 048 576 to 268 435 456 | `validation_failed`, `reason` `too_large` |
  | `artifacts.call_reads`: reads per call | 1 024 | 1 to 65 536 | `validation_failed`, `reason` `too_many` |
  | `artifacts.run_bytes`: bytes put per run and activation | 268 435 456 | 1 048 576 to 4 294 967 296 | `validation_failed`, `reason` `too_large` |

  Each error has stage `input`, `data.limit` the bound and `data.bound` the setting, and `data.size` for
  `too_large`. The count per run starts again when the run is activated again (section 10.3), so the bound per
  run holds per activation. A read returns at most 1 MiB, as `artifact` does (section 8.11).
* **Durability.** The runtime answers a `put_artifact` only after the artifact is durably stored. A put happens
  inside a call whose start is already committed; nothing else is written. A call executed again after a crash
  that puts the same content gets the same reference, so the repeated put is harmless.

A runtime that did not negotiate `artifacts` with the worker answers these requests with
`unsupported_capability` and `data.capability` `artifacts`; a runtime of revision 1.3 answers them with
`unsupported_op`. A worker never sends them before it has negotiated the capability.

## 8. Contract 1: host and runtime

The host API is deliberately small. A host can consume a final result, follow progress, or suspend and resume
work, without keeping its own copy of the agent loop.

### 8.1 Requests and replies

Over pipes every host operation is a request with `params` and a reply with `result`:

    {"v":1,"id":"h1","op":"<op>","params":{…}}
    {"v":1,"id":"h1","result":{…}}        or        {"v":1,"id":"h1","error":{…}}

| `op` | Purpose | Section |
|---|---|---|
| `hello` | Handshake. MUST be the first request on the connection. | 8.2 |
| `start` | Create a run. | 8.3 |
| `events` | Read durable events after a cursor (bounded read). | 8.4 |
| `subscribe`, `unsubscribe` | Stream events after a cursor. | 8.5 |
| `signal` | Supply a correction or a new constraint. | 8.6 |
| `resolve` | Satisfy exactly one pending request. | 8.7 |
| `cancel` | Stop a run and keep its partial result. | 8.8 |
| `resume` | Recover a run from the store. | 8.9 |
| `result` | Read status, output, diffs, evidence, usage and error. | 8.10 |
| `artifact` | Read part of an artifact. | 8.11 |
| `provide` | Add or withdraw what the host serves on its connection (host capability `provide`, revision 1.4). | 8.15 |
| `put_artifact` | Create an artifact for a call in flight on the connection (host capability `artifacts`, revision 1.4). | 8.16 |

Errors common to all operations: `invalid_message`, `unsupported_version`, `unsupported_op`; `conflict` with
`data.reason` `hello_required` for any operation before a successful `hello`; `not_found` when the named run
does not exist; `internal`.

Operations are independent requests. The host need not wait for one reply before sending the next request,
and no operation blocks the connection: `events` and `result` with `wait_ms` are answered when their condition
holds or the wait is over, while other requests are served in between.

### 8.2 hello

<!-- members: schema/host.schema.json#/$defs/HostHelloParams -->
| Member | Type | Required | Meaning |
|---|---|---|---|
| `protocol` | ProtocolRange | yes | Inclusive range of protocol major versions a peer can speak. |
| `host` | PeerInfo | yes | Name and version of an implementation, for diagnostics only. |
| `capabilities` | Capabilities | yes | Protocol capabilities a peer supports. |
| `provides` | HostProvides | no | What the host serves on its own connection. |

`provides` announces controllers, tools, models and policies that the host itself serves on this connection
(section 8.12). Each list is optional. What a host provides can be changed later with `provide` (section 8.15)
when both sides list the host capability `provide` (revision 1.4). `hello` never carries what needs that
capability (a controller's `capabilities`, a model's `features`, context builders and observers): it is sent
before the host knows the runtime's list. A host that has them sends `provide` right after `hello` and before
its first `start`. A runtime that recovers the runs of its store for a host that negotiated `provide` (section
10.3) SHOULD let that `provide` come first, since a run takes what the host serves when it becomes active: it
begins with the host's first request, or after a short wait when none comes.

<!-- members: schema/host.schema.json#/$defs/HostHelloResult -->
| Member | Type | Required | Meaning |
|---|---|---|---|
| `protocol` | integer ≥ 1 | yes | Version chosen from the offered range. |
| `runtime` | PeerInfo | yes | Name and version of an implementation, for diagnostics only. |
| `capabilities` | Capabilities | yes | Protocol capabilities a peer supports. |

Version and capability negotiation follow section 3.2. A second `hello` on the same connection fails with
`conflict` (`data.reason` `hello_repeated`).

<!-- fixture: fixtures/valid/host/HostHelloRequest/providing-controller-and-tool.json -->
```json
{
  "v": 1,
  "id": "h1",
  "op": "hello",
  "params": {
    "protocol": {
      "min": 1,
      "max": 1
    },
    "host": {
      "name": "reins-go",
      "version": "0.1.0"
    },
    "capabilities": [
      "model",
      "tool",
      "finish",
      "fail",
      "input",
      "signal",
      "emit",
      "workspaces",
      "budget"
    ],
    "provides": {
      "controllers": [
        {
          "name": "port_package"
        }
      ],
      "tools": [
        {
          "name": "parity",
          "description": "Run the Go and the Rust implementation on the same corpus and compare their outputs.",
          "input_schema": {
            "type": "object",
            "properties": {
              "package": {
                "type": "string"
              },
              "baseline": {
                "type": "string"
              }
            },
            "required": [
              "package",
              "baseline"
            ],
            "additionalProperties": false
          },
          "output_schema": {
            "type": "object",
            "properties": {
              "passed": {
                "type": "boolean"
              }
            },
            "required": [
              "passed"
            ]
          },
          "effects": [
            "fs.read",
            "exec"
          ],
          "idempotent": true,
          "isolation": "process"
        }
      ]
    }
  }
}
```

<!-- fixture: fixtures/valid/host/HostHelloReply/negotiated.json -->
```json
{
  "v": 1,
  "id": "h1",
  "result": {
    "protocol": 1,
    "runtime": {
      "name": "reins",
      "version": "0.1.0"
    },
    "capabilities": [
      "model",
      "tool",
      "finish",
      "fail",
      "input",
      "checkpoint",
      "signal",
      "emit",
      "children",
      "verify",
      "workspaces",
      "budget"
    ]
  }
}
```

### 8.3 start

<!-- members: schema/host.schema.json#/$defs/StartParams -->
| Member | Type | Required | Meaning |
|---|---|---|---|
| `task` | Task | yes | What to do. |
| `config` | RunConfig | yes | Versioned configuration of a run. It is persisted with the run and never contains credentials. |
| `run` | RunId | no | Run identifier chosen by the host. Absent means the runtime chooses. |

A task:

<!-- members: schema/host.schema.json#/$defs/Task -->
| Member | Type | Required | Meaning |
|---|---|---|---|
| `input` | any JSON | yes | Task input. Its shape is defined by the controller. |
| `workspace` | WorkspaceSpec | no | Workspace a host attaches to a task. |
| `controller` | Name | no | Controller name; overrides `config.controller.name`. |

`config` is the run configuration of section 9. The runtime validates it completely before creating the run,
persists it with the run, and never changes it afterwards.

Where runs are kept is a setting of the runtime process, not part of a run: a host that needs runs kept
elsewhere uses a runtime with that store (revision 1.4).

Result:

<!-- members: schema/host.schema.json#/$defs/RunSnapshot -->
| Member | Type | Required | Meaning |
|---|---|---|---|
| `run` | RunId | yes | Identifier of a run. |
| `status` | RunStatus | yes | State of a run. |
| `seq` | integer ≥ 0 | yes | Sequence number of the run's last durable event. |

Errors: `conflict` when `run` names an existing run (`data.reason` `run_exists`); `validation_failed` with
`data.stage` `config` when the configuration refers to something that does not exist (an unknown controller,
worker, tool, provider or worker policy, a tool name provided twice) or when the workspace cannot be opened;
`isolation_unavailable` when the workspace kind is not available; `denied` with `data.source` `settings` when
the runtime's settings do not allow the configuration (a model endpoint, a credential variable, a copied
environment variable, process workers or a remote worker; section 11.2); nothing is created. `data.reason`
says which (section 4.3) and `data.path` points to the member of the params (revision 1.4).

`start` returns as soon as the run is created and durable. It does not wait for the first decision. The run
status in the reply is `running`.

<!-- fixture: fixtures/valid/host/StartRequest/minimal.json -->
```json
{
  "v": 1,
  "id": "h2",
  "op": "start",
  "params": {
    "task": {
      "input": {
        "task": "Return an empty string if the input is empty."
      }
    },
    "config": {
      "version": 1,
      "controller": {
        "kind": "builtin",
        "name": "one-pass"
      }
    }
  }
}
```

### 8.4 events

<!-- members: schema/host.schema.json#/$defs/EventsParams -->
| Member | Type | Required | Meaning |
|---|---|---|---|
| `run` | RunId | yes | Identifier of a run. |
| `after` | integer ≥ 0 | yes | Cursor: return events with a greater `seq`. 0 reads from the beginning. |
| `limit` | integer ≥ 1, ≤ 1000 | no | Maximum number of events. Absent means 100. |
| `wait_ms` | integer ≥ 0 | no | How long to wait for a first event when none is available. Absent means 0. |

<!-- members: schema/host.schema.json#/$defs/EventsResult -->
| Member | Type | Required | Meaning |
|---|---|---|---|
| `events` | array of AnyEvent | yes | Durable events in `seq` order. |
| `next` | integer ≥ 0 | yes | Cursor for the next read. |
| `status` | RunStatus | yes | State of a run. |
| `done` | boolean | yes | True when the run is in a final state and no durable event follows `next`. |

`events` returns durable events only, in `seq` order, starting after the cursor. `next` is the `seq` of the
last returned event, or `after` when none was returned; the host passes it as `after` in the next read. The
runtime returns fewer than `limit` events when more would not fit in one message, and at least one when one is
available (revision 1.4). With
`wait_ms`, a read that would return no event waits up to that long for one. The runtime MAY cap `wait_ms`; a
cap MUST NOT be lower than 30 000. The runtime SHOULD answer a read of a run in a final state at once, without
waiting, since no event can follow the last one. `done` is true when the run is in a final state and no durable event exists
beyond `next`; a host that sees `done` can stop reading.

A read is repeatable: the same `after` returns the same events, extended by whatever was appended since.

### 8.5 subscribe and unsubscribe

<!-- members: schema/host.schema.json#/$defs/SubscribeParams -->
| Member | Type | Required | Meaning |
|---|---|---|---|
| `run` | RunId | yes | Identifier of a run. |
| `after` | integer ≥ 0 | yes | Cursor: deliver events with a greater `seq`. 0 delivers from the beginning. |

The reply carries the subscription ID `sub`. The runtime then sends every durable event with `seq` greater than
`after`, in order, followed by live events as they occur, each as a notification:

<!-- members: schema/host.schema.json#/$defs/EventNotification -->
| Member | Type | Required | Meaning |
|---|---|---|---|
| `v` | Version | yes | Protocol major version, carried by every message as `v`. These schemas describe version 1. |
| `op` | `"event"` | yes | Always `"event"`. |
| `sub` | SubscriptionId | yes | Identifier of an event subscription on one host connection. |
| `event` | AnyEvent | yes | What a host MUST accept where an event is expected: a defined event, or an event of an unknown type. |

Live delivery also includes ephemeral events (section 8.13). When the run is in a final state and its last
durable event has been delivered, the runtime sends one final notification and the subscription is over:

<!-- members: schema/host.schema.json#/$defs/EndNotification -->
| Member | Type | Required | Meaning |
|---|---|---|---|
| `v` | Version | yes | Protocol major version, carried by every message as `v`. These schemas describe version 1. |
| `op` | `"end"` | yes | Always `"end"`. |
| `sub` | SubscriptionId | yes | Identifier of an event subscription on one host connection. |

`unsubscribe` takes `{sub}` and returns `{}`. After its reply no further notification for that subscription is
sent, and no `end` is sent. An unknown `sub` fails with `not_found`. Subscriptions end when the connection
closes. Subscribing to a run in a final state is allowed: the remaining events are delivered, then `end`.

A subscription whose `end` was sent is over, but not unknown: `unsubscribe` of it succeeds with `{}` and sends
nothing, for as long as the runtime remembers it. A runtime remembers a bounded number of ended subscriptions
per connection (the reference runtime the last 4096) and MAY answer `not_found` for an older one; a host treats
that answer to the `unsubscribe` of a subscription it saw end as success. Over HTTP a subscription is the event
stream of one request (section 11.5) and ends when that stream closes; a client that offers `unsubscribe` there
answers it locally, by the same rules.

<!-- fixture: fixtures/valid/host/EventNotification/durable-event-hashed.json -->
```json
{
  "v": 1,
  "op": "event",
  "sub": "sub_1",
  "event": {
    "type": "approval.requested",
    "run": "run_42",
    "seq": 17,
    "ts": "2026-12-14T09:30:00.250Z",
    "id": "req_8",
    "tool": "workspace.apply_patch",
    "effect": "run_42/5",
    "workspace": "ws_1",
    "workspace_revision": "rev_5",
    "patch_ref": "diff_21",
    "args": {
      "patch_ref": "diff_21"
    },
    "args_hash": "sha256:41012274788a149f203b21768d52ece6d5a65936c5ffc668ba8d4ce60267094f",
    "effects": [
      "fs.write"
    ],
    "paths": [
      "shout.py",
      "tests/test_shout.py"
    ],
    "base_hashes": {
      "shout.py": "sha256:723acf80efba43c7be0aef80a254cfcd2df912f5a663398d8d8795f981469582",
      "tests/test_shout.py": null
    },
    "expires_at": "2026-12-14T09:45:00Z",
    "reason": "rule 1 defers every edit of the workspace"
  }
}
```

### 8.6 signal

<!-- members: schema/host.schema.json#/$defs/SignalParams -->
| Member | Type | Required | Meaning |
|---|---|---|---|
| `run` | RunId | yes | Identifier of a run. |
| `input` | any JSON | yes | Host-defined content, delivered to the controller verbatim. |

Result: `{signal, seq}` with the signal ID and the `seq` of the `signal.accepted` event. The signal is queued
and delivered to the controller with the next decide request (section 10.6).

Errors: `unsupported_capability` when the run's controller did not negotiate `signal`; `conflict` when the run
is in a final state (`data.reason` `run_final`, `data.status`).

### 8.7 resolve

<!-- members: schema/host.schema.json#/$defs/ResolveParams -->
| Member | Type | Required | Meaning |
|---|---|---|---|
| `run` | RunId | yes | Identifier of a run. |
| `request` | RequestId | yes | Identifier of a pending approval or input request, unique within its run. |
| `response` | ApprovalResponse or InputResponse | yes | An approval response for an approval request, an input response for an input request. |

`response` has one of two forms, matching the kind of the pending request:

| Pending request | Response | Members |
|---|---|---|
| approval | `ApprovalResponse` | `decision` (`allow` or `deny`), `reason` (optional), `identity` (optional) |
| input | `InputResponse` | `value` (any JSON), `identity` (optional) |

Result:

<!-- members: schema/host.schema.json#/$defs/ResolveResult -->
| Member | Type | Required | Meaning |
|---|---|---|---|
| `run` | RunId | yes | Identifier of a run. |
| `request` | RequestId | yes | Identifier of a pending approval or input request, unique within its run. |
| `status` | RunStatus | yes | State of a run. |
| `seq` | integer ≥ 0 | yes | Sequence number of the run's last durable event. |

Exactly one response satisfies a pending request. Section 10.4 defines the lifecycle. The outcomes of a
`resolve`:

| State of the request | Response | Outcome |
|---|---|---|
| pending | of the right form | recorded; the run continues |
| pending | of the wrong form | `validation_failed`, `data.stage` `response`; the request stays pending |
| pending, input with a `schema` | `value` does not satisfy the schema | `validation_failed`, `data.stage` `response`; the request stays pending |
| resolved | equal to the recorded response | `already_resolved` |
| resolved | different from the recorded response | `request_not_pending`, `data.state` `resolved` |
| expired | any | `request_not_pending`, `data.state` `expired` |
| invalidated, or its run ended | any | `request_not_pending`, `data.state` `invalidated` |
| unknown request ID | any | `not_found` |

Two approval responses are equal when their `decision` is equal. Two input responses are equal when their
`value` is equal as JSON. `already_resolved` tells a host that retried after a lost reply that its response is
the one on record; it can treat the code as success.

A host that reads events from an earlier cursor, after a reconnect or from `0`, meets `approval.requested` and
`input.requested` events of requests that are no longer pending. It may skip a request that a later
`approval.resolved`, `approval.expired`, `approval.invalidated`, `input.resolved` or `input.expired` with the
same `id` follows, ask `result` for the requests that are still pending (`pending`), or answer it anyway and
treat `already_resolved` and `request_not_pending` as done. A second answer never changes the one on record.

<!-- fixture: fixtures/valid/host/ResolveRequest/allow-with-identity.json -->
```json
{
  "v": 1,
  "id": "h13",
  "op": "resolve",
  "params": {
    "run": "run_42",
    "request": "req_8",
    "response": {
      "decision": "allow",
      "identity": "user:dana"
    }
  }
}
```

### 8.8 cancel

<!-- members: schema/host.schema.json#/$defs/CancelParams -->
| Member | Type | Required | Meaning |
|---|---|---|---|
| `run` | RunId | yes | Identifier of a run. |
| `reason` | string | no | Why, for people. Reported in `run.cancelled`. |

Result: a run snapshot. Cancelling takes effect when the request is accepted: the status becomes `cancelled`
durably, nothing further is dispatched, work in flight is told to stop, and whatever it still returns is
discarded (section 10.7). `cancel` is idempotent. For a run that is already in a final state it changes
nothing and returns that state.

### 8.9 resume

<!-- members: schema/host.schema.json#/$defs/ResumeParams -->
| Member | Type | Required | Meaning |
|---|---|---|---|
| `run` | RunId | yes | Identifier of a run. |

Result: a run snapshot. `resume` makes a stored run active in this runtime process and continues it
(section 10.3). It is idempotent: for a run that is already active, or in a final state, it changes nothing
and returns the current snapshot. It fails with `conflict` (`data.reason` `run_owned`) when another live
process owns the run. That error carries `data.retry_after_ms` when the runtime knows when the owner's lease
expires: a host may call `resume` again after that long (revision 1.4). A runtime that can prove the owner has
ended takes the run over at once instead (section 10.3).

### 8.10 result

<!-- members: schema/host.schema.json#/$defs/ResultParams -->
| Member | Type | Required | Meaning |
|---|---|---|---|
| `run` | RunId | yes | Identifier of a run. |
| `wait_ms` | integer ≥ 0 | no | How long to wait for the run to leave `running`. Absent means 0. |

<!-- members: schema/host.schema.json#/$defs/ResultResult -->
| Member | Type | Required | Meaning |
|---|---|---|---|
| `run` | RunId | yes | Identifier of a run. |
| `status` | RunStatus | yes | State of a run. |
| `output` | any JSON | no | Output of the accepted `finish` action. |
| `diffs` | array of DiffRef | yes | Diffs of the candidate revision, or of the partial result. |
| `evidence` | array of BoundEvidence | yes | Evidence bound to that revision. |
| `usage` | Usage | yes | Resources consumed by a run so far. |
| `error` | Error | no | Present exactly when `status` is `failed`. |
| `pending` | array of PendingRequest | yes | Requests that await `resolve`. |

* `output` is present only when the status is `completed` and the `finish` action carried an output.
* `error` is present exactly when the status is `failed`.
* `diffs` and `evidence` describe the candidate revision of a completed run. For any other status they hold
  the partial result: what the default workspace has accumulated so far and the evidence recorded for its
  current revision.
* `pending` lists every request that awaits `resolve`. Each item repeats the members of the
  `approval.requested` or `input.requested` event that announced it, plus `kind` (`approval` or `input`) and
  the `seq` of that event, so that a host can act on a result without reading events.
* The change a run made is `diffs`; a controller's `output` does not carry it, and a host applies `diffs`
  (section 5.4), never a diff found in `output`.

The runtime MUST keep a result, and the `run.completed` event, within one message (section 2.1). A `finish`
whose result would not fit fails the run with `controller_failed` (`data.reason` `result_too_large`,
`data.limit`, `data.bound`, `data.size`). The reference runtime measures the serialized `run.completed` event with an
allowance for the envelope against `results.result_bytes` (16 711 680 bytes by default), and bounds evidence
(section 5.3) and `DiffRef.files` (section 5.4) where they enter (revision 1.4). A `fail` action, or an error
reply to `decide`, whose `run.failed` event or failed result would not fit is bounded the same way: the run
fails with `controller_failed` (`data.reason` `result_too_large`, `data.limit`, `data.bound`, `data.size`), and
`data.cause` is the controller's error without its `data` (the reference runtime keeps at most 4 096 bytes of
its message).

With `wait_ms` the runtime replies as soon as the status is anything but `running`, or when the wait is over,
whichever comes first. This lets a host loop "wait, resolve what is pending, wait again" without polling.

<!-- fixture: fixtures/valid/host/ResultReply/awaiting-approval-hashed.json -->
```json
{
  "v": 1,
  "id": "h19",
  "result": {
    "run": "run_42",
    "status": "awaiting_approval",
    "diffs": [],
    "evidence": [
      {
        "name": "check_patch",
        "passed": false,
        "summary": "1 of 2 tests failed",
        "call": "call_2",
        "effect": "run_42/1",
        "tool": "check_patch",
        "workspace": "ws_1",
        "revision": "rev_5"
      }
    ],
    "usage": {
      "steps": 5,
      "input_tokens": 1400,
      "output_tokens": 300,
      "cost_usd": 0.0088,
      "elapsed_ms": 6100
    },
    "pending": [
      {
        "kind": "approval",
        "seq": 17,
        "id": "req_8",
        "tool": "workspace.apply_patch",
        "effect": "run_42/5",
        "workspace": "ws_1",
        "workspace_revision": "rev_5",
        "patch_ref": "diff_21",
        "args": {
          "patch_ref": "diff_21"
        },
        "args_hash": "sha256:41012274788a149f203b21768d52ece6d5a65936c5ffc668ba8d4ce60267094f",
        "effects": [
          "fs.write"
        ],
        "paths": [
          "shout.py",
          "tests/test_shout.py"
        ],
        "base_hashes": {
          "shout.py": "sha256:723acf80efba43c7be0aef80a254cfcd2df912f5a663398d8d8795f981469582",
          "tests/test_shout.py": null
        },
        "expires_at": "2026-12-14T09:45:00Z",
        "reason": "rule 1 defers every edit of the workspace"
      }
    ]
  }
}
```

### 8.11 artifact

<!-- members: schema/host.schema.json#/$defs/ArtifactParams -->
| Member | Type | Required | Meaning |
|---|---|---|---|
| `run` | RunId | yes | Identifier of a run. |
| `ref` | ArtifactId | yes | Reference to an artifact stored by the runtime, scoped to the run that produced it. |
| `offset` | integer ≥ 0 | no | First byte to return. Absent means 0. |
| `limit` | integer ≥ 0, ≤ 1048576 | no | Maximum number of bytes. Absent means 65536. 0 returns the descriptor only. |

<!-- members: schema/host.schema.json#/$defs/ArtifactResult -->
| Member | Type | Required | Meaning |
|---|---|---|---|
| `artifact` | ArtifactRef | yes | Descriptor of an artifact stored by the runtime. Large logs and patches travel as references, never inline. |
| `offset` | integer ≥ 0 | yes | Offset of the first returned byte. |
| `next` | integer ≥ 0 | yes | Offset of the first byte that was not returned. |
| `eof` | boolean | yes | True when `next` equals the size of the artifact. |
| `encoding` | `"utf8"` \| `"base64"` | yes | `utf8`: `content` is the text itself. `base64`: `content` is RFC 4648 base64 of the bytes. |
| `content` | string | yes | The returned bytes, encoded as `encoding` says. |

`offset` and `limit` count bytes of the stored artifact. For `utf8` the runtime MUST NOT split a UTF-8
sequence: it shortens the chunk to the preceding character boundary, and it returns at least one whole
character when `limit` is greater than 0 and the artifact has bytes left. A host reads a whole artifact by
starting at 0 and passing `next` as the following `offset` until `eof` is true. The runtime chooses `utf8` for
artifacts of kind `diff`, `log`, `json` and `text`, and `base64` for `binary`. `content` is always exactly the
stored bytes from `offset` to `next`: when those bytes of a text kind are not valid UTF-8 (a log of a command
that printed Latin-1, or an `offset` inside a character), the runtime MUST return that chunk as `base64` rather
than replace bytes, so the joined chunks have the descriptor's `bytes` and `digest`. A host therefore decodes
every chunk as its `encoding` says, whatever the artifact's kind, and MAY check the joined bytes against the
descriptor.

Errors: `not_found` when the reference does not belong to the run; `invalid_message` when `offset` is beyond
the end.

<!-- fixture: fixtures/valid/host/ArtifactReply/whole-diff.json -->
```json
{
  "v": 1,
  "id": "h20",
  "result": {
    "artifact": {
      "ref": "diff_21",
      "kind": "diff",
      "bytes": 148,
      "media_type": "text/x-diff",
      "digest": "sha256:fa3ea0c49e006900111bd25c23cc19b2d4057e923ec93a1793f636a58ad44d1d"
    },
    "offset": 0,
    "next": 148,
    "eof": true,
    "encoding": "utf8",
    "content": "--- a/shout.py\n+++ b/shout.py\n@@ -1,2 +1,4 @@\n def shout(text):\n+    if not text:\n+        return \"\"\n     return text.upper() + \"!\"\n"
  }
}
```

### 8.12 Controllers and adapters served by the host

A host that listed something under `provides` in `hello`, or provided it later with `provide` (section 8.15;
revision 1.4), serves it on the same connection. The runtime then sends requests *to the host*: `decide`
(section 6) for a provided controller, `invoke` (section 7) for a provided tool, model, policy, context builder
or observer (section 7.9), and `cancel` notifications for them. The host answers with the replies of those
sections. A model's `features` (`ProvidedModel`, section 7.2) are the chat features it supports (section 7.7).

The connection therefore carries two independent request streams, one per direction, each with its own
identifier space (section 2.3). The host tells inbound messages apart by `op`: an inbound object without `op`
is a reply to one of the host's requests; `decide` and `invoke` are requests to answer; `event`, `end` and
`cancel` are notifications. The runtime always sends `"op":"decide"` to a host.

The capability set for these `decide` exchanges is the one negotiated in the host's `hello`, or, for a controller
that declared its own capabilities in `provide`, the set of section 3.2 (revision 1.4).

What a host withdraws with `provide` is missing for the runs that use it from then on, even those already
active (section 8.15).

One host connection carries the requests of every run the host started, and call IDs are unique within a run
only (section 7.3). The `id` of an `invoke` on this connection is therefore not the bare call ID: the reference
runtime sends `<run>/<call>`, with `~<n>` appended when that `id` was used on the connection before, and a
policy query `<effect>/policy`. A `decide` carries its usual `id` (section 6.1). The host does not parse these
identifiers (section 2.4); it finds the run in `run`, the effect in `effect`, and keys any state it keeps per
call by `id`.

None of this exists over HTTP: an HTTP host serves nothing, and obtains controllers, tools and models through
remote workers instead (section 11.4).

A host-served tool creates artifacts with `put_artifact` (section 8.16) and reads them with `artifact` (section
8.11), with host capability `artifacts` (revision 1.4).

### 8.13 The event stream

Every run has one ordered log of *durable* events.

* A durable event has a `seq`. The first event of a run has `seq` 1 and each following event has the `seq` of
  its predecessor plus 1. There are no gaps.
* Durable events are never dropped, reordered or changed. They can be read again at any time with a cursor,
  including after the run ended and from another process.
* The first durable event is `run.started`. Exactly one of `run.completed`, `run.failed` and `run.cancelled`
  is emitted, and it is the last durable event of the run.

*Ephemeral* events report progress within a call: `model.delta` and `tool.progress`.

* An ephemeral event carries `"ephemeral": true` and the `seq` of the last durable event that preceded it. It
  has no sequence number of its own.
* Ephemeral events are delivered only to live subscriptions. They are not stored, never returned by `events`
  and never replayed.
* When a consumer falls behind, the runtime MAY merge consecutive ephemeral events of one call into one, or
  drop all but the latest, and sets `coalesced` to the number of adapter deltas the event stands for. For
  canonical model deltas, merging concatenates `text`. A slow consumer never delays a run and never causes a
  durable event to be lost: durable events stay in the log until the consumer reads them.

The cursor is the `seq` of the last durable event a host has processed. A host that reconnects passes it as
`after` and continues without loss. Delivery across a reconnect is at-least-once; a host that must not process
an event twice compares `seq` with its cursor.

**Hosts MUST ignore events whose `type` they do not know**, and MUST still advance their cursor past them.
New event types can appear in a minor release. The schema `AnyEvent` describes what a host has to accept: a
defined event, or an object with an unknown `type` and valid `type`, `run` and `seq`.

Every event has these members, plus those of its type:

| Member | Type | Required | Meaning |
|---|---|---|---|
| `type` | string | yes | Event type. |
| `run` | RunId | yes | Run the event belongs to. |
| `seq` | integer ≥ 1 | yes | Position in the durable log; for an ephemeral event, the position of the last durable event. |
| `ts` | Timestamp | no | When the event was recorded. |
| `ephemeral` | `true` | ephemeral events only | Marks an ephemeral event. Durable events do not have this member. |

Events never contain controller state, signal content, input values or credentials.

### 8.14 Event catalogue

All events of version 1. "D" is durable, "E" ephemeral. The members listed are in addition to those of
section 8.13; a member in *italics* is optional. Full definitions are in
[`events.schema.json`](schema/events.schema.json).

| Type | | Members | Emitted when |
|---|---|---|---|
| `run.started` | D | `controller`, *`workspace`*, *`workspace_revision`*, *`parent`* | The run was created. Always `seq` 1. |
| `run.status` | D | `status`, *`previous`* | The run moved between `running`, `awaiting_approval` and `awaiting_input`. |
| `run.resumed` | D | `revision`, `status`, `pending` | The run was recovered from the store. |
| `run.completed` | D | *`output`*, `diffs`, `evidence`, `usage` | A `finish` was accepted. The event fits in one message (section 8.10). |
| `run.failed` | D | `error`, `usage` | The run ended with an error. |
| `run.cancelled` | D | *`reason`*, `usage` | The run was cancelled. |
| `step.decided` | D | `revision`, `effect`, `action` `{type, name?}` | A decision was accepted and recorded with the intent to run its action. |
| `model.started` | D | `call`, `effect`, `name`, `provider`, *`model`*, *`attempt`* | A model adapter was invoked. |
| `model.delta` | E | `call`, `name`, `delta`, *`coalesced`* | A model adapter sent a delta. |
| `model.completed` | D | `call`, `effect`, `name`, *`provider`*, *`model`*, *`usage`*, *`stop`*, *`value`* or *`value_ref`*, *`duration_ms`* | A model call returned. |
| `model.failed` | D | `call`, `effect`, `name`, *`provider`*, *`model`*, `error`, *`fallback`* | A model call failed. `fallback` names the provider tried next. |
| `tool.started` | D | `call`, `effect`, `tool`, *`args`* or *`args_ref`*, *`workspace`*, *`workspace_revision`* | Execution of a tool began. |
| `tool.progress` | E | `call`, `tool`, `delta`, *`coalesced`* | A tool sent a delta. |
| `tool.completed` | D | `call`, `effect`, `tool`, *`value`* or *`value_ref`*, *`workspace_revision`*, *`duration_ms`* | A tool returned a value. |
| `tool.failed` | D | `effect`, `tool`, `error`, *`call`*, *`duration_ms`* | A tool action ended with an error, whether or not execution began. |
| `policy.decided` | D | `effect`, `tool`, `decision`, *`reason`*, *`rule`*, `request` (exactly when `decision` is `defer`) | Policy was evaluated for a tool action. |
| `approval.requested` | D | `id`, `tool`, *`effect`*, *`workspace`*, *`workspace_revision`*, *`patch_ref`*, *`args`* or *`args_ref`*, *`args_hash`*, *`effects`*, *`paths`*, *`base_hashes`*, *`expires_at`*, *`reason`* | Policy deferred a tool action. |
| `approval.resolved` | D | `id`, `decision`, *`identity`*, *`reason`*, *`tool`*, *`effect`* | The host answered. |
| `approval.expired` | D | `id`, *`tool`*, *`effect`* | The deadline passed unanswered. |
| `approval.invalidated` | D | `id`, *`tool`*, *`effect`*, *`paths`*, *`workspace_revision`*, *`reason`* | What the approval was bound to changed. |
| `input.requested` | D | `id`, `prompt`, *`schema`*, *`expires_at`*, *`effect`* | The controller asked the host for information. |
| `input.resolved` | D | `id`, *`identity`* | The host answered. |
| `input.expired` | D | `id` | The deadline passed unanswered. |
| `signal.accepted` | D | `signal` | A signal was queued. |
| `signal.delivered` | D | `signal`, `revision` | A signal was handed to the controller. |
| `checkpoint.saved` | D | `revision`, *`label`*, *`effect`* | A `checkpoint` action was recorded. |
| `evidence.recorded` | D | `evidence` | The engine added an item to the evidence ledger. |
| `context.assembled` | D | `effect`, `name`, *`builder`*, `items`, `bytes`, *`tokens`* | A context builder assembled the input of a model call. |
| `effect.reconciled` | D | `effect`, `tool`, `outcome` | The engine determined what happened to an interrupted effect: after a restart, or when the process serving the call was lost during it. |
| `budget.exceeded` | D | `limit`, `max`, `used` | A limit was reached. `run.failed` follows. |
| `child.started` | D | `child`, `key`, *`effect`* | A child run was created by a `spawn`. A child that waits for a slot is created too (section 10.11). |
| `child.finished` | D | `child`, `key`, `status` | The parent observed that a child run ended. Not emitted after the parent itself ended. |
| `custom` | D | `name`, *`data`*, *`revision`* | The controller published an event with `emit`. |

Ordering guarantees within one run, beyond `seq` order:

1. `step.decided` precedes every event that carries its `effect`.
2. For a tool action: `policy.decided`; if deferred, `approval.requested`, `run.status` (`awaiting_approval`),
   then exactly one of `approval.resolved`, `approval.expired` and `approval.invalidated`, then `run.status`
   (`running`); if execution begins, `tool.started`; finally exactly one of `tool.completed` and `tool.failed`.
3. `tool.started` is emitted before the tool is invoked. For a tool that is not idempotent the event is the
   durable *started* mark of section 10.3.
4. For a model action: per attempt `model.started` then exactly one of `model.completed` and `model.failed`.
5. `evidence.recorded` follows the `tool.completed` of the call that produced the evidence.
6. `budget.exceeded` directly precedes the `run.failed` it causes.

This is the approval request of the plan of the project, exactly as given there. It is a valid
`approval.requested` event:

<!-- fixture: fixtures/valid/events/ApprovalRequested/plan-example.json -->
```json
{
  "type": "approval.requested",
  "run": "run_42",
  "seq": 17,
  "id": "req_8",
  "tool": "workspace.apply_patch",
  "workspace_revision": "rev_5",
  "patch_ref": "diff_21"
}
```

And one that uses every binding member:

<!-- fixture: fixtures/valid/events/ApprovalRequested/fully-bound-hashed.json -->
```json
{
  "type": "approval.requested",
  "run": "run_42",
  "seq": 17,
  "ts": "2026-12-14T09:30:00.250Z",
  "id": "req_8",
  "tool": "workspace.apply_patch",
  "effect": "run_42/5",
  "workspace": "ws_1",
  "workspace_revision": "rev_5",
  "patch_ref": "diff_21",
  "args": {
    "patch_ref": "diff_21"
  },
  "args_hash": "sha256:41012274788a149f203b21768d52ece6d5a65936c5ffc668ba8d4ce60267094f",
  "effects": [
    "fs.write"
  ],
  "paths": [
    "shout.py",
    "tests/test_shout.py"
  ],
  "base_hashes": {
    "shout.py": "sha256:723acf80efba43c7be0aef80a254cfcd2df912f5a663398d8d8795f981469582",
    "tests/test_shout.py": null
  },
  "expires_at": "2026-12-14T09:45:00Z",
  "reason": "rule 1 defers every edit of the workspace"
}
```

### 8.15 provide

`provide` changes what the host serves on its connection (revision 1.4). It needs the host capability `provide`,
and exists on the pipe only: an HTTP host serves nothing (section 11.4), and a remote worker changes what it
provides by announcing again (section 11.6).

<!-- members: schema/host.schema.json#/$defs/ProvideParams -->
| Member | Type | Required | Meaning |
|---|---|---|---|
| `provides` | HostProvision | no | Items to add. An item whose kind and name the host already provides replaces it; the latest wins. |
| `withdraw` | HostWithdrawal | no | Names to stop providing, per kind. A name the host does not provide is ignored. |

`params` has at least one of the two.

<!-- members: schema/host.schema.json#/$defs/HostProvision -->
| Member | Type | Required | Meaning |
|---|---|---|---|
| `controllers` | array of ProvidedController | no | Controllers, invoked with `decide` (section 8.12), each with the capabilities it handles when it declares them (section 3.2). |
| `tools` | array of ToolSpec | no | Tools, invoked as `tool:<name>`. |
| `models` | array of ProvidedModel | no | Models, invoked as `model:<name>`, each with its chat features (section 7.7). |
| `policies` | array of NamedItem | no | Policies, invoked as `policy:<name>` (section 7.8). |
| `context_builders` | array of NamedItem | no | Context builders, invoked as `context:<name>` (section 7.9). |
| `observers` | array of NamedItem | no | Observers, invoked as `observer:<name>` (section 7.9). |

`HostProvision` has at least one member.

<!-- members: schema/host.schema.json#/$defs/HostWithdrawal -->
| Member | Type | Required | Meaning |
|---|---|---|---|
| `controllers` | array of Name | no | Controllers to withdraw. |
| `tools` | array of Name | no | Tools to withdraw. |
| `models` | array of Name | no | Models to withdraw. |
| `policies` | array of Name | no | Policies to withdraw. |
| `context_builders` | array of Name | no | Context builders to withdraw. |
| `observers` | array of Name | no | Observers to withdraw. |

`HostWithdrawal` has at least one member, and no name twice in one kind.

The result is a `ProvideResult`, what the connection provides afterwards:

<!-- members: schema/host.schema.json#/$defs/ProvideResult -->
| Member | Type | Required | Meaning |
|---|---|---|---|
| `provides` | ProvidedNames | yes | What the connection provides after the request. |

<!-- members: schema/host.schema.json#/$defs/ProvidedNames -->
| Member | Type | Required | Meaning |
|---|---|---|---|
| `controllers` | array of Name | yes | The controllers, sorted. |
| `tools` | array of Name | yes | The tools, sorted. |
| `models` | array of Name | yes | The models, sorted. |
| `policies` | array of Name | yes | The policies, sorted. |
| `context_builders` | array of Name | yes | The context builders, sorted. |
| `observers` | array of Name | yes | The observers, sorted. |

<!-- fixture: fixtures/valid/host/ProvideRequest/add-and-withdraw.json -->
```json
{
  "v": 1,
  "id": "p1",
  "op": "provide",
  "params": {
    "provides": {
      "controllers": [
        {
          "name": "script",
          "capabilities": [
            "input",
            "signal",
            "run_info"
          ]
        }
      ],
      "tools": [
        {
          "name": "parity",
          "description": "Run the parity suite on the workspace and report each mismatch as evidence.",
          "input_schema": {
            "type": "object",
            "properties": {
              "package": {
                "type": "string"
              }
            },
            "required": [
              "package"
            ],
            "additionalProperties": false
          },
          "effects": [
            "fs.read",
            "exec"
          ],
          "idempotent": true,
          "isolation": "process"
        }
      ],
      "models": [
        {
          "name": "vision",
          "features": [
            "image"
          ]
        }
      ]
    },
    "withdraw": {
      "tools": [
        "ci.run"
      ],
      "policies": [
        "strict"
      ]
    }
  }
}
```

The rules:

* **All or nothing.** The request is refused with `invalid_message` and `data.path`, changing nothing, when a
  name appears twice within one kind of `provides`, when a name is both added and withdrawn in one request, or
  when a tool specification fails the checks `hello` applies to it. A request that would make the connection
  provide more than a bound of the runtime fails with `invalid_message`, `data.reason` `too_large`,
  `data.limit` the bound and `data.bound` the setting: `host.max_controllers` (default 256), `host.max_tools`
  (1 024), `host.max_models` (256), `host.max_policies` (64), `host.max_context_builders` (64) and
  `host.max_observers` (16), counted per connection.
* **Negotiation.** Before `hello`, `provide` fails with `conflict` `hello_required`, like every operation.
  Without the negotiated capability it fails with `unsupported_capability` and `data.capability` `provide`. A
  runtime of revision 1.3 answers `unsupported_op`, which tells a host to fall back to what its `hello`
  provided.
* **Effect on runs.** What the host serves is taken when a run becomes active (start or recovery), as for
  `hello`; runs that become active after the reply see the change. An active run keeps its resolved controller,
  tools, models, policy, context builder and observers, and a replaced item (same name, new specification) is
  not resolved again for it. But for every request the runtime forms for an active run, it checks that the
  host still provides the item, as for a remote worker (section 11.6). A withdrawn item is missing for the run:
  a `decide` for a withdrawn controller fails the run with `controller_failed`, `data.cause` `not_found` with
  `data.controller`; a withdrawn tool fails the call with `unsupported_capability` and `data.capability`
  `tool:<name>`; a withdrawn model fails the call with `model_failed`, `data.cause` the same error; a query to a
  withdrawn policy fails closed (`denied`, `data.source` `policy`, `data.reason` `withdrawn`); a withdrawn
  context builder fails the model call as an unknown builder does, with `validation_failed`, `data.stage`
  `config` and `data.path` `/config/context/builder`; and a withdrawn observer receives nothing more.
* **Order.** `provide` requests are applied in the order the runtime reads them, and each is atomic: a `start`
  sent at the same time sees what the connection provided before or after it, never a mixture.
* **Durability.** What a connection provides is held in memory only. When the connection ends it is gone; a
  host that connects again says `hello` and `provide` again, and its runs recover under the origin rule.

### 8.16 put_artifact

`put_artifact` creates an artifact for a call of a host-served tool in flight on the connection (host capability
`artifacts`, revision 1.4). `params` is a `PutArtifactParams` (section 7.10), whose `invoke` is the `id` of the
`invoke` on the host connection (section 8.12), and the result is the new `ArtifactRef`. The kinds, the bounds,
the errors and the durability are those of section 7.10; a host reads artifacts with `artifact` (section 8.11),
which needs no call in flight. `put_artifact` for an `invoke` that is not in flight on the connection, or for a
call that may not create artifacts, fails with `conflict`, `data.reason` `not_in_flight` and `data.invoke`.

<!-- fixture: fixtures/valid/host/PutArtifactRequest/log.json -->
```json
{
  "v": 1,
  "id": "h7",
  "op": "put_artifact",
  "params": {
    "invoke": "run_42/call_3",
    "kind": "log",
    "content": "collected 412 items\n410 passed, 2 failed\n",
    "media_type": "text/plain"
  }
}
```

## 9. Run configuration

`start` takes a versioned configuration document. It is persisted with the run, so a run can be resumed by a
process that was started differently. Schema: [`config.schema.json`](schema/config.schema.json).

Where runs are kept is a setting of the runtime process, not part of a run: a host that needs runs kept
elsewhere uses a runtime with that store. `RunConfig` therefore has no member that names a store.

<!-- members: schema/config.schema.json#/$defs/RunConfig -->
| Member | Type | Required | Meaning |
|---|---|---|---|
| `version` | `1` | yes | Version of this configuration format. |
| `controller` | Controller | yes | Which controller drives the run. |
| `models` | object of ModelBinding | no | Model roles, by role name. |
| `tools` | array of Name | no | Tools the run may use. Absent means none. |
| `workers` | object of Worker | no | Worker processes, by worker name. |
| `policy` | Policy | no | Absent means `{"default": "deny"}`. |
| `verify` | Verify | no | Verification gate. |
| `context` | Context | no | Context builder settings. |
| `budget` | Budget | no | Limits of a run. An absent member means no limit. |
| `grants` | EffectClasses | no | Side-effect classes the task may cause at all. Absent means none. |
| `deadlines` | Deadlines | no | Deadlines of single requests, in milliseconds. |

`version` is the version of the configuration format, not of the protocol
([`VERSIONING.md`](VERSIONING.md)). A `start` request whose configuration has another version does not
validate and is refused with `invalid_message`.

**`controller`**

<!-- members: schema/config.schema.json#/$defs/Controller -->
| Member | Type | Required | Meaning |
|---|---|---|---|
| `kind` | `"builtin"` \| `"host"` \| `"worker"` | yes | `builtin`: compiled into the runtime. `host`: served by the host on its connection. `worker`: served by a worker, a process or a remote worker. |
| `name` | Name | yes | Name of a controller, tool, model role, model provider, policy, worker, evidence item or custom event: 1 to 128 characters from A-Z a-z 0-9 _ . - and not starting with . or -. |
| `worker` | Name | no | Key in `workers`. Required when `kind` is `worker`, forbidden otherwise. |
| `options` | object | no | Settings for a built-in controller. Sent on the wire only as `run_info.options` (revision 1.4). |

`builtin` selects a controller compiled into the runtime. `host` selects a controller the host listed under
`provides.controllers`; it is not available to a host that uses HTTP (section 11.4). `worker` selects a
controller served by the worker named in `worker`, a process worker or a remote worker. `options` is
passed to a built-in controller when it is constructed. On the wire it is sent only as `run_info.options`, to a
controller that negotiated the capability `run_info` (section 6.1; revision 1.4); any other host or worker
controller takes its settings from the task input.

**`models`** maps role names to bindings.

<!-- members: schema/config.schema.json#/$defs/ModelBinding -->
| Member | Type | Required | Meaning |
|---|---|---|---|
| `provider` | Name | yes | Model adapter: built into the runtime, or listed under `provides.models` by a worker or the host. |
| `model` | string | no | Provider's model identifier. |
| `options` | object | no | Provider options, for example `{"api_key_env": "NAME"}`. Never a credential. |
| `fallback` | array of ModelTarget | no | Bindings tried in order when the previous one fails with `model_failed` or `deadline_exceeded`. |

`provider` names a model adapter: one built into the runtime, or one listed under `provides.models` by a
worker or by the host. `options` is handed to the adapter. `fallback` is an ordered list of
`{provider, model?, options?}`.

Which providers are built in is implementation-defined. The examples in this document use `scripted` as the name
of a provider of the reader's choosing. A deterministic test needs no built-in provider: a worker that provides
a model answering from a script of its own is enough (section 13). The reference runtime can also answer from a
recorded file, with providers its settings configure (`models.replay` in its documentation).

**`tools`** lists the names of the tools the run may use. Tools come from the runtime's built-in set and from
the `provides.tools` of the configured workers and of the host. A tool that is not listed does not exist for
the run.

**`workers`** maps worker names to processes, and to remote workers.

<!-- members: schema/config.schema.json#/$defs/Worker -->
| Member | Type | Required | Meaning |
|---|---|---|---|
| `kind` | `"process"` \| `"remote"` | no | Absent means `process`. `remote` requires the host capability `remote_workers`; a remote entry has no other member, and its key is the remote worker name. |
| `command` | array of string | no | Program and arguments. No shell is involved. Required for a process worker. |
| `handshake` | boolean | no | Absent means true. With false the runtime sends no `hello` and uses only the base capabilities. |
| `env` | object of EnvValue | no | Variables added to the environment of the worker. Beyond these and the fixed baseline the specification lists, nothing is inherited from the runtime. |
| `provides` | WorkerProvides | no | What the worker serves. Required when `handshake` is false, forbidden otherwise. |

The runtime starts the process without a shell: `command` is the argument vector, and its first item is
looked up on the runtime's own `PATH` when it contains no path separator. The worker does not inherit the
runtime's environment. Its environment consists of

* a fixed baseline that the runtime copies from its own environment where set: `PATH`, `HOME`, `LANG`,
  `LC_ALL`, `TZ` and `TMPDIR`, and on Windows also `SystemRoot`, `PATHEXT`, `TEMP`, `TMP` and `USERPROFILE`;
* the variables in `env`, which take precedence over the baseline.

A value in `env` is either a literal string, which MUST NOT be a secret because the configuration is stored
and may be shown, or `{"from": "NAME"}`, which copies the variable `NAME` from the runtime's own environment
when the worker starts and fails the start with `validation_failed` when it is not set. `{"from": …}` is the
only way to hand a credential to a worker.

An entry `{"kind": "remote"}` names a remote worker (section 11.6) instead of a process. Its key is the remote
worker name, which the runtime's settings must allow a principal to serve; it has no other member, because the
runtime starts nothing and passes no environment, and what it provides comes from the worker's announcement.
It requires the host capability `remote_workers` (section 3.3), which is always in effect over HTTP. Revision
1.3 added `kind`; an entry without it is a process worker, as before.

An entry with `handshake: false` lists what the worker serves in `provides`. `provides.policies` there requires
the host capability `worker_policies` instead of the worker capability `policies`, which such a worker cannot
negotiate (revision 1.4).

**`policy`** is either a static policy evaluated by the runtime, or a reference to a policy served by the host
or by a worker.

<!-- members: schema/config.schema.json#/$defs/StaticPolicy -->
| Member | Type | Required | Meaning |
|---|---|---|---|
| `default` | PolicyDecisionKind | yes | Decision when no rule matches. |
| `rules` | array of PolicyRule | no | Evaluated in order; the first rule that matches an effect class decides for it. |

<!-- members: schema/config.schema.json#/$defs/PolicyRule -->
| Member | Type | Required | Meaning |
|---|---|---|---|
| `tool` | string | no | Tool name; `*` matches any run of characters. |
| `effect` | EffectClass | no | Side-effect class that policy reasons about. |
| `paths` | array of string | no | Globs over workspace-relative paths. The rule matches when every path of the call matches one of them. |
| `decision` | PolicyDecisionKind | yes | Outcome of a policy evaluation. |
| `deadline_ms` | integer ≥ 1 | no | With `defer`: milliseconds after which the approval request expires. |

A host policy is `{"kind": "host", "name": <name>}`. A worker policy (revision 1.4) names a policy that a
configured worker serves; it requires the host capability `worker_policies` (section 3.3), which is in effect
over HTTP:

<!-- members: schema/config.schema.json#/$defs/WorkerPolicy -->
| Member | Type | Required | Meaning |
|---|---|---|---|
| `kind` | `"worker"` | yes | Served by a worker. |
| `worker` | Name | yes | Key in `workers` of the worker that serves the policy. |
| `name` | Name | yes | Name of the policy, as the worker lists it under `provides.policies`. |

At `start` the worker must exist and provide the policy, after its `hello` or announcement; otherwise the start
fails with `validation_failed`, `data.stage` `config` and `data.path` `/config/policy/worker` or
`/config/policy/name`. Section 10.4 defines evaluation. When `policy` is absent the policy is
`{"default": "deny"}`: no tool runs.

**`verify`**: `{"require": [<evidence name>, …]}`. Section 10.9.

**`context`**

<!-- members: schema/config.schema.json#/$defs/Context -->
| Member | Type | Required | Meaning |
|---|---|---|---|
| `builder` | Name | no | Context builder to use. Absent means the runtime's default. |
| `max_tokens` | integer ≥ 1 | no | Upper bound on the assembled context, in tokens. |
| `max_bytes` | integer ≥ 1 | no | Upper bound on the assembled context, in bytes. |
| `options` | object | no | Settings for the builder. |

`builder` names a built-in builder, or one a host or a worker provides (section 7.9; revision 1.4). A name that
no source provides, or more than one, refuses the run with `validation_failed`, stage `config`, and `data.path`
`/config/context/builder`. A served builder receives `options` in its `invoke`.

**`budget`**

<!-- members: schema/common.schema.json#/$defs/Budget -->
| Member | Type | Required | Meaning |
|---|---|---|---|
| `max_steps` | integer ≥ 1 | no | Accepted decisions. |
| `max_tokens` | integer ≥ 1 | no | Input plus output tokens over all model calls. |
| `max_elapsed_ms` | integer ≥ 1 | no | Active time in milliseconds. |
| `max_cost_usd` | number ≥ 0 | no | Reported cost of all model calls in US dollars. |
| `max_concurrency` | integer ≥ 1 | no | Child runs executing at the same time. |

**`grants`** lists the side-effect classes the task may cause at all. Absent means none.

**`deadlines`**

<!-- members: schema/config.schema.json#/$defs/Deadlines -->
| Member | Type | Required | Meaning |
|---|---|---|---|
| `decide_ms` | integer ≥ 1 | no | Absent means 30000. |
| `model_ms` | integer ≥ 1 | no | Absent means 300000. |
| `tool_ms` | integer ≥ 1 | no | Absent means 120000. |

Credentials never appear in the configuration, in events or in results. A provider adapter reads its
credential from the runtime's own environment; `options` may name the variable, as in
`{"api_key_env": "NAME"}`, and never holds the value.

<!-- fixture: fixtures/valid/config/RunConfig/coding-loop.json -->
```json
{
  "version": 1,
  "controller": {
    "kind": "builtin",
    "name": "coding.repair",
    "options": {
      "max_repairs": 2
    }
  },
  "models": {
    "coder": {
      "provider": "anthropic",
      "model": "claude-opus-5-5",
      "options": {
        "api_key_env": "ANTHROPIC_API_KEY"
      },
      "fallback": [
        {
          "provider": "local",
          "model": "qwen2.5-coder-32b",
          "options": {
            "base_url": "http://127.0.0.1:8080/v1"
          }
        }
      ]
    }
  },
  "tools": [
    "workspace.read",
    "workspace.search",
    "workspace.apply_patch",
    "exec.check"
  ],
  "policy": {
    "default": "deny",
    "rules": [
      {
        "effect": "fs.read",
        "decision": "allow"
      },
      {
        "tool": "workspace.apply_patch",
        "paths": [
          "src/**",
          "tests/**"
        ],
        "decision": "defer",
        "deadline_ms": 900000
      },
      {
        "tool": "exec.check",
        "decision": "allow"
      },
      {
        "effect": "net",
        "decision": "deny"
      }
    ]
  },
  "verify": {
    "require": [
      "tests"
    ]
  },
  "context": {
    "builder": "coding.repo",
    "max_tokens": 60000
  },
  "budget": {
    "max_steps": 24,
    "max_tokens": 400000,
    "max_elapsed_ms": 900000,
    "max_cost_usd": 5,
    "max_concurrency": 1
  },
  "grants": [
    "fs.read",
    "fs.write",
    "exec"
  ],
  "deadlines": {
    "decide_ms": 10000,
    "model_ms": 180000,
    "tool_ms": 60000
  }
}
```

A run with a controller in a worker that has no handshake:

<!-- fixture: fixtures/valid/config/RunConfig/worker-controller-without-handshake.json -->
```json
{
  "version": 1,
  "controller": {
    "kind": "worker",
    "name": "one-pass",
    "worker": "jq"
  },
  "models": {
    "coder": {
      "provider": "scripted"
    }
  },
  "workers": {
    "jq": {
      "command": [
        "jq",
        "--unbuffered",
        "-c",
        "-f",
        "controller.jq"
      ],
      "handshake": false,
      "provides": {
        "controllers": [
          {
            "name": "one-pass"
          }
        ]
      }
    }
  }
}
```

## 10. Execution semantics

This section defines the behaviour of the runtime that is observable through the three contracts. A controller
or tool author needs it to know what to expect; a runtime implementer needs it to be conforming.

### 10.1 Run states

A run is in exactly one of six states. `completed`, `failed` and `cancelled` are final.

| From | To | Cause |
|---|---|---|
| (none) | `running` | `start` |
| `running` | `awaiting_approval` | policy deferred the tool action of the current step |
| `awaiting_approval` | `running` | the approval request was resolved, expired or was invalidated |
| `running` | `awaiting_input` | an `input` action was accepted |
| `awaiting_input` | `running` | the input request was resolved or expired |
| `running` | `completed` | a `finish` action was accepted and verification holds |
| `running` | `failed` | a `fail` action; `controller_failed`; `budget_exceeded`; `verification_failed` without the capability `verify` |
| `running`, `awaiting_approval`, `awaiting_input` | `failed` | an unexpected failure inside the runtime (`internal`) |
| `running`, `awaiting_approval`, `awaiting_input` | `cancelled` | `cancel` |

Waiting is a durable state. Nothing has to stay in memory, no thread has to stay blocked, and the host may
come back in another process (section 10.3). A run executes one action per step, so it has at most one pending
request at a time. A run that waits in `join` for its children is `running`.

### 10.2 Steps, revisions and effect IDs

    request  id = <run>/<r>   state S(r)    event E(r)         E(0) = start
    reply    id = <run>/<r>   state S(r+1)  action A(r)        effect ID of A(r) = <run>/<r>
    … the runtime executes A(r); its outcome is E(r+1) …
    request  id = <run>/<r+1> state S(r+1)  event E(r+1)

* The *revision* `r` counts accepted decisions. It starts at 0.
* The runtime accepts **one decision per revision**. Accepting is a compare-and-swap on the revision: a
  decision for revision `r` is accepted only if the stored revision still is `r`, and it makes it `r + 1`.
* A *step* is one accepted decision. Steps count against `budget.max_steps`.
* The `id` of the decide request for revision `r` is the **effect ID** of the action that the reply proposes.
  It is stable: every attempt to execute that action, in any process, carries the same effect ID.
* A *call ID* identifies one attempt to invoke an adapter. One effect may need several calls (a model
  fallback, a re-execution after a restart). Events carry both.

### 10.3 Durability and recovery

Obligations of the runtime:

1. **Decision and intent together.** Accepting a decision is one atomic transaction that stores the next
   state, the action as an intent to run it, its effect ID, the new revision and the resulting events
   (`step.decided`, `custom`, `signal.delivered`). Nothing of a decision is visible unless all of it is.
2. **Check, then execute.** After that transaction the runtime performs the permission check
   (section 10.4) and executes the action.
3. **Started mark.** Before invoking a tool that is not idempotent, the runtime durably records that execution
   starts. The `tool.started` event is that record.
4. **Result and next event together.** Recording an outcome is one atomic transaction that stores the result
   of the effect, the next controller event and the resulting host-facing events.
5. **Known results are reused.** An effect ID has at most one recorded result. An effect with a recorded
   result is never executed again.

When a run is recovered, the runtime looks at what is recorded for its current revision:

| Recorded | The runtime |
|---|---|
| a controller event, no decision for it | sends the decide request again, with the same content (apart from `deadline_ms`, and `run_info`, which describes the run as the recovering runtime resolved it and may differ; section 6.1, revision 1.4) |
| an intent, no started mark | continues the permission check where the record ends, then executes; a recorded policy decision or approval response is used, not asked for again |
| a pending approval or input request | keeps waiting; deadlines are evaluated against the wall clock, so a request may have expired meanwhile |
| a started mark without a result, for a model call or an idempotent tool | executes again, with a new call ID and the same effect ID |
| a started mark without a result, for a tool that is not idempotent | *reconciles*: it determines from the tool's own evidence (for a patch, the hashes of the files it would have produced) whether the effect happened |
| a result | reuses it |

Reconciliation has three outcomes, reported by `effect.reconciled`: `applied` (the effect happened; the result
is reconstructed and used), `not_applied` (it did not; the runtime executes it) and `unknown`. For `unknown`
the runtime MUST NOT execute the tool again. The controller receives the error `unknown_outcome` and decides
what to do. Version 1 has no reconcile message for tools served by workers: an interrupted call to a worker
tool that is not idempotent is always `unknown`. A worker tool avoids this by being idempotent, for instance by
remembering the `effect` IDs it has completed. A remote worker that lists the worker capability
`durable_leases` avoids it too: the reply to a lease that survived the restart decides the reconciliation
(section 11.6).

When a call to a tool that is not idempotent fails during the call with `unknown_outcome` (the process serving
it was lost), the runtime reconciles at once, as after a restart, except that `not_applied` ends the call with
`tool_failed` (retryable) instead of executing again. `effect.reconciled` reports the outcome; for `unknown`
the controller receives `unknown_outcome` with `data.effect` and `data.cause`, the error that interrupted the
call (revision 1.4).

**Auditing exactly-once execution** (revision 1.4). For each `effect`, the durable event log holds at most one
result: one `model.completed` or `tool.completed`, or one `tool.failed` or `model.failed` without `fallback`,
and at most one `effect.reconciled` with outcome `applied` or `unknown`. Every `tool.started` of a tool that is
not idempotent after the first for the same effect is preceded by an `effect.reconciled` with outcome
`not_applied` for that effect. A host can check this from the event log alone, without access to the store.

Recovery is triggered by `resume`. `resolve` and `signal` for a run that is stored but not active in this
process MUST recover it first, as if `resume` had been called. `events`, `result`, `artifact` and `cancel`
work on a stored run without recovering it. A runtime MAY recover the non-final runs of its store when it
starts. Every recovery appends `run.resumed`.

At most one runtime process may be active for a run. A runtime MUST NOT execute effects of a run that another
live process owns; `resume` fails with `conflict` in that case (`data.reason` `run_owned`, section 8.9). A lease
ends when it expires or is released. A runtime MAY also treat the lease of a process as released when the
operating system guarantees that the process has ended: for example, the process took an exclusive file lock
before its first lease write, and that lock is now free. A lease whose owner's state cannot be determined is
honoured until it expires (revision 1.4). A final state recorded by a process that does not hold the run (a
`cancel` of a stored run, or the cancellation of the children of an ended parent, section 10.11) ends the lease
as well.

**Retention** (revision 1.4). A runtime MAY reclaim the workspaces of a final run, and MAY remove a final run
from its store, after retention periods that it documents. Reclaiming workspaces does not change the run's
result, events or artifacts. A removed run is `not_found` for every operation, as if it had never existed.

Obligations of the other parties:

* **Controllers**: section 6.6. After a recovery a controller may see a request it has already answered.
* **Controllers that keep execution state outside `state`** use checkpoints. A `checkpoint` action has no
  effect other than making the accompanying `state` durable as one step, and it produces the event
  `{"type":"checkpoint","value":{}}`. After a restart such a controller receives the decide request of the
  current revision, finds that it has no live execution for that run, restarts its logic from what it saved
  in `state` at its last checkpoint, and disregards the event of that request. Everything it did after that
  checkpoint may therefore happen again, with new effect IDs; the controller's author chooses checkpoints
  accordingly.
* **Tools**: declare `idempotent` truthfully and use `effect` to deduplicate where needed (section 7.3).
* **Hosts**: keep the event cursor. Every host operation is safe to repeat after a lost reply: `start` with a
  host-chosen `run` answers `conflict` when the run already exists; `resolve` answers `already_resolved`;
  `cancel` and `resume` are idempotent; reads have no effect. A repeated `signal` is the exception: it is
  accepted again as a new signal.

### 10.4 Permissions, policy and approvals

Model proposals and repository content are untrusted data. Nothing they contain can grant a permission. A
`tool` action is executed only if it passes the following check, which the runtime performs **at execution
time**, in this order:

1. **Earlier denial.** If the same tool with the same arguments on the same workspace was denied earlier in
   this run, the action is denied again without asking anyone (`data.source` `previous`). A denial is final
   for that exact action in that run.
2. **Grants.** Every side-effect class the tool declares MUST be in `config.grants`. The classes `fs.read`,
   `fs.write` and `exec` MUST also be in the grants of the workspace the action runs on. Otherwise the action
   is denied (`data.source` `grants`) and policy is not consulted.
3. **Policy.** The static policy or the host policy decides `allow`, `deny` or `defer`.

The effective permission is thus the intersection of host policy, workspace grants, task scope and the tool's
own declaration. An extension can only narrow it: a tool cannot return grants, a policy cannot widen
`config.grants`, a worker cannot provide a policy, and a child run cannot have grants its parent lacks. Only
the host authorizes, through the configuration it passes to `start` and through `resolve`.

`model` actions are not subject to policy rules. They are limited by the roles the configuration defines and
by the budgets. The effect class `model` exists for tools that call models themselves.

**Static policy.** Let E be the effect classes the tool declares and P the workspace-relative paths the call
touches, when the tool can tell. A rule matches for an effect class `e` when all of its selectors match:

* `tool`, if present, matches the tool name; `*` in it matches any run of characters;
* `effect`, if present, equals `e`;
* `paths`, if present, requires that P is known and not empty and that every path in P matches at least one
  of the globs. In a glob `*` matches any run of characters except `/`, `**` matches any run of characters
  including `/`, `?` matches one character except `/`, and matching is case-sensitive and covers the whole
  path.

For each `e` in E the decision is that of the first matching rule, in the order of `rules`, or `default` when
none matches. For a tool that declares no effects the rules are evaluated once, and rules with an `effect`
selector do not match. The overall decision is the most restrictive one: `deny` before `defer` before `allow`.
When it is `defer`, the deadline is the smallest `deadline_ms` of the rules that decided `defer`, if any has
one.

**Host policy.** The runtime sends a policy query (section 7.8). No answer means `deny`.

**Approval requests.** A `defer` creates a pending approval request. The run becomes `awaiting_approval`, the
event `approval.requested` announces the request, and nothing executes until the host allows it.

An approval is *bound* to:

* the tool and the exact arguments (`args_hash`: `sha256:` followed by the hexadecimal SHA-256 of the
  [RFC 8785](https://www.rfc-editor.org/rfc/rfc8785) canonical form of `args`);
* the resource scope (`effects`, `paths`);
* the workspace and its revision (`workspace`, `workspace_revision`), and for a patch the digest of every file
  the patch touches (`base_hashes`; `null` for a file that must not exist);
* once resolved, the identity that resolved it.

The runtime MUST state the binding in the `approval.requested` event: `effect`, `args_hash`, `effects`, and
`args` or `args_ref` always; `workspace` and `workspace_revision` when the action runs on a workspace; `paths`
when the tool can tell them; `base_hashes` and `patch_ref` for a patch. The schema leaves these members
optional so that an abbreviated event, such as the example in section 8.14, is still a valid event; a host
MUST NOT read their absence as "unbound".

The lifecycle of a request:

| State | Entered when | Consequence |
|---|---|---|
| pending | policy deferred | the run waits |
| resolved | `resolve` recorded the one accepted response | `allow`: the action executes, once; `deny`: the controller receives `denied` (`data.source` `host`) |
| expired | `expires_at` passed without a response | the action does not run; the controller receives `request_expired` |
| invalidated | something the request is bound to changed, or the run ended | the action does not run; the controller receives `request_invalidated` |

* A state other than pending is final. Stale and duplicate responses are rejected as section 8.7 lists.
* **No response means no execution.** A request without a deadline waits indefinitely.
* Before executing an allowed action the runtime MUST verify that the binding still holds: every file in
  `base_hashes` still has the recorded digest, or, where there are no base hashes, the workspace still has
  the bound revision. If the binding does not hold, the action MUST NOT run and the controller receives
  `request_invalidated`. This verification precedes the first start of the approved call; an idempotent
  call executed again after a recovery (section 10.3) is not verified again (revision 1.4). The runtime SHOULD
  also verify when a response arrives and MAY verify at other times. A pending request found invalid becomes
  invalidated (`approval.invalidated`), and a later `resolve` for it fails with `request_not_pending`.
* A deny, by policy or by the host, is recorded for rule 1 above.
* `identity` is an opaque string that names who authorized the decision. The runtime records it and reports
  it in `approval.resolved`. Over pipes it is whatever the host supplies. Over HTTP section 11 applies.

### 10.5 Input requests

An accepted `input` action creates a pending input request. The run becomes `awaiting_input` and the event
`input.requested` announces the request with its `prompt`, optional `schema` and, when the action had a
`deadline_ms`, `expires_at`. The host answers with `resolve` and a `value`. If the request has a `schema` the
runtime validates the value; a value that does not satisfy it is refused with `validation_failed` and the
request stays pending. The controller then receives `{"type":"input","value":…}`. If the deadline passes
first it receives the error `request_expired`. The stale and duplicate rules of section 8.7 apply.

The value comes from the host and is as trusted as the task input. It is not echoed in events.

### 10.6 Signals

A signal lets a host supply a correction or a new constraint to a running task.

1. `signal` records the signal durably, assigns its ID and appends `signal.accepted`.
2. Signals are delivered at a **step boundary**: all signals accepted since the previous decision travel in
   the `signals` member of the next decide request, oldest first. A signal does not interrupt an action in
   flight and does not wake a run that waits for approval or input.
3. When the decision for that request is accepted, the signals are recorded as delivered in the same
   transaction and `signal.delivered` is appended for each. A request that is sent again after a recovery
   carries the same signals.
4. A signal that is still queued when the run ends is not delivered.

Signal content comes from the host and is as trusted as the task input.

### 10.7 Cancellation and late responses

`cancel` takes effect when the runtime accepts it:

* the status becomes `cancelled`, durably, and `run.cancelled` is the last event of the run;
* no further action is dispatched and no further decide request is sent;
* a pending request of the run becomes invalidated;
* every request in flight for the run is closed and its receiver is sent a `cancel` notification;
* child runs are cancelled too;
* the partial result is kept and returned by `result`.

A request is *closed* by its reply, by its deadline or by cancellation, whichever comes first. What arrives
for a closed request afterwards never changes any state:

| What arrives | Classification | The runtime |
|---|---|---|
| a reply or delta for a request closed by deadline or cancellation | late | discards and logs it |
| a second reply for a request that was answered, or a reply whose `id` was never issued | mismatched | discards and logs it with `mismatched_reply`, and rejects the `decide` requests in flight on that connection (section 6.5) |
| a delta after the final reply | late | discards and logs it |

To tell late from mismatched, the runtime MUST remember the identifiers of the requests it closed by deadline
or cancellation for as long as the connection lives.

### 10.8 Budgets and deadlines

| Limit | Counts | Checked |
|---|---|---|
| `max_steps` | accepted decisions | before each decide request: when `usage.steps` equals the limit, no further request is sent |
| `max_tokens` | input plus output tokens of all model calls | after each model call |
| `max_cost_usd` | reported cost of all model calls | after each model call |
| `max_elapsed_ms` | active time: time spent in `running`, not in a waiting state and not while no process is active for the run | continuously; work in flight is cancelled |
| `max_concurrency` | child runs admitted and not ended; a child waiting for an approval or an input keeps its slot | when children are created and when one ends; the others are created and wait, not driven; a runtime may admit fewer |

Reaching one of the first four fails the run with `budget_exceeded` (`data.limit` names it). The event
`budget.exceeded` precedes `run.failed`. The partial result is kept. `max_concurrency` never fails a run.
The consumption of a child run counts against the limits of its parent as well as its own (revision 1.4 says
how):

* When a `spawn` executes, the runtime first computes, for each of `max_steps`, `max_tokens` and
  `max_cost_usd` that the parent has, what the parent has left: its limit, less what counts as used against it
  (its own consumption, that of its ended children and what its other children hold in reserve), and for
  `max_steps` less two more steps, which the parent keeps to join and to act on the join. Taking the
  specifications in order, a child that names a value gets it capped by what is still left, and what it gets
  is no longer left for the children after it. Each child without a value gets an equal share of what remains then, of which the
  parent keeps one share; integer shares are rounded down. A limit the parent does not have is, for each
  child, the value its specification names, or none.
* A child's `max_elapsed_ms` is capped by the parent's remaining active time, and its `max_concurrency` by the
  parent's.
* The parent **reserves** these amounts: until it observes the child's end, they count as used by the parent.
  The child's actual consumption then replaces them.
* A `spawn` for which a capped value or a share falls below a limit's minimum fails with `validation_failed`,
  `data.reason` `budget`, `data.bound` the member of `Budget` and `data.limit` the largest value the parent
  could give (what was still left). For `max_cost_usd`, whose minimum is 0, a named value capped to 0 and a
  share of 0 count as below it; a child that names 0 gets 0. The first such value, in the order of the members
  of `Budget` and then of the children, is the one reported.
* The parent's `usage` includes the steps, tokens and cost of its ended children. Its `elapsed_ms` is its own,
  because children run while the parent's time counts.
* `budget_exceeded` of a parent carries the reserved part of `used` in `data.reserved`.
* Tokens and cost are known only after a model call, so each run of a tree can exceed its own limit by its last
  model call. Steps cannot be exceeded.

Every request the runtime sends has a deadline: `config.deadlines.decide_ms` for `decide` (default 30 000),
`model_ms` for model calls (default 300 000) and `tool_ms` for tool calls (default 120 000). If less active
time than that remains in the run's budget, the deadline is the remainder. `invoke` carries the deadline as
`deadline_ms`. A deadline that passes closes the request (section 10.7); for an effect the controller receives
`deadline_exceeded`, for a decision the run fails.

### 10.9 Evidence and the verification gate

1. A tool returns evidence with its value (section 5.3).
2. The engine binds each item to the call ID, the effect ID, the tool, the workspace and **the revision that
   the workspace handle of the call carried**, and appends it to the run's evidence ledger
   (`evidence.recorded`). A tool has no way to state or alter the binding. If a call changes the workspace,
   its evidence still describes the revision it was given, not the one it left behind.
3. A `finish` action names a *candidate*: the workspace in its `workspace` member, or the run's default
   workspace, at the revision it has when the action is accepted.
4. If `config.verify.require` is set, the runtime accepts the `finish` only if, for every required name, the
   most recent ledger item with that name **and exactly the candidate revision** has `passed` true. Evidence
   for any other revision does not count, however recent. For a run without a workspace, items without a
   revision count. A candidate workspace that the run does not have or has discarded (section 10.10) has no
   revision: the gate rejects that `finish` whether or not `config.verify.require` is set, with `missing`
   listing every required name (empty when none is required) and without `revision` (revision 1.4).
5. If the gate rejects the `finish`: with the capability `verify` the controller receives
   `{"type":"finish","error":{"code":"verification_failed","data":{"missing":[…]}}}` and the run continues;
   without it the run fails with `verification_failed`.
6. If the gate accepts, the run completes. Its result carries the diff reference or references that lead from
   the base revision of the candidate workspace to the candidate revision, and every ledger item bound to the
   candidate revision.

Evidence of a child run is returned to its parent in the `join` event and is added to the parent's ledger with
its original binding: its `call`, `effect`, `workspace` and `revision` identify objects of the child run. It
counts at the parent's gate under the same rule: only for the identical revision, which section 10.10 makes
comparable between a run and its descendants (revision 1.4).

### 10.10 Workspaces, revisions and handles

A run may have a *default workspace*, given by `task.workspace`:

| Kind | Meaning |
|---|---|
| `local` | The runtime works in place on the directory `root`. |
| `disposable` | The runtime works on a private copy of `root`. The original is never changed. |
| `x_…` | Implementation-defined. |

* A workspace has an identifier and, at every moment, a *revision*: an opaque identifier of its content state.
  Within a run and its descendants (its child runs, transitively), **equal revision identifiers MUST denote
  identical content**, across all their workspaces (descendants: revision 1.4). Whenever content changes, the
  revision changes.
* Within one store, a runtime SHOULD give equal content equal revision identifiers in every run, so that hosts
  and tools can compare revisions across runs; the reference runtime does (revision 1.4).
* A tool MAY accept a revision produced in another run of the same store. It MUST then refuse a revision whose
  workspace did not have the same `root`, with `not_found` and `data.revision`, so that a run reaches another
  run's content only when both worked on the same directory (revision 1.4).
* The runtime changes a workspace only through tools. Content of a `local` workspace can also change behind
  its back; the runtime detects that at the latest when it verifies a binding or the base hashes of a patch.
* A diff is applied or reverted only after the base hash of every file it touches was checked. A mismatch is
  `stale_revision`, and nothing is changed.
* Tools may create further workspaces of a run from an existing revision (a fork, for a trial). All start
  from a recorded base revision, so concurrent edits never share a working directory. Such a tool returns the
  identifier of the new workspace in its value, and a controller addresses the workspace with the `workspace`
  member of `tool` and `finish`, which requires the capability `workspaces`. In version 1 only tools linked
  into the runtime can create workspaces.
* A linked tool MAY discard a fork of the run, removing its content. The default workspace is never
  discarded: a tool asked to discard it fails with `validation_failed`, `data.stage` `input` and `data.reason`
  `default_workspace`. A `tool` action that names a discarded workspace fails with `not_found` and
  `data.workspace`, as for a workspace the run never had; a `finish` whose candidate is a discarded workspace
  is rejected by the verification gate, as for one the run never had (section 10.9) (revision 1.4).
* An adapter receives a workspace as a *handle* (section 5.5) for the duration of one call. Its `grants` are
  the classes that the call may cause on that workspace: the intersection of `config.grants`, the workspace's
  grants and the tool's declaration.
* The runtime never copies the content of a `disposable` workspace back to its origin. The host receives the
  verified diff and chooses whether to apply it.

### 10.11 Child runs

A `spawn` action creates one child run per item. A child is a run of its own: it has a run ID, a status, an
event log and a result, and a host observes and resolves it under its own run ID, which the parent's
`child.started` event announces. A child inherits the configuration of its parent with these restrictions:

* Its grants are the parent's, or the subset named in the child specification (an empty `grants` names none;
  an absent one, the parent's). A specification that names a grant the parent lacks is rejected: the `spawn`
  fails with `validation_failed` and creates no child.
* Its limits are those in the child specification, each capped by what the parent has left, or a share of it
  (section 10.8). Whatever a child consumes also counts against the parent.
* Its task is the specification's `input`, and its controller the one the specification names, else the
  parent's. A child may therefore name any controller that the parent's controller configuration provides; a
  name it does not provide fails the `spawn` with `data.reason` `unknown_controller`. A child negotiates
  capabilities of its own: its parent's, intersected with what its controller declares.
* It works on a workspace of its own, a private copy of the parent's default workspace at the revision that
  workspace has when the `spawn` executes. That revision, with the same identifier, is the base revision of the
  child's workspace (`run.started.workspace_revision`). A parent without a default workspace has children
  without one.
* It cannot use a tool, a model role or a policy its parent does not have.

The rest of this section is revision 1.4.

*Validation.* Before it creates any child, the runtime checks every specification, in this order. The first
failure fails the `spawn` with `validation_failed`, `data.stage` `input`, and the `data.path` and
`data.reason` of the check, and no child is created:

| Check | `data.path` | `data.reason` |
|---|---|---|
| The runtime's bounds on the children of one `spawn`, on the children of one run and on the depth of child runs; `data.bound` names the bound, `data.limit` is its value and `data.size` the number the `spawn` would reach. | `/children` for the first two, the empty pointer (the whole action) for the depth | `fan_out` |
| Keys are unique within one `spawn`. | `/children/<i>/key` | `duplicate_key` |
| Each grant is one the parent holds. | `/children/<i>/grants/<j>` | `grant_not_held` |
| The controller is one the parent's controller configuration provides. | `/children/<i>/controller` | `unknown_controller` |
| Each limit of section 10.8 can be given: `data.bound` is the member of `Budget`, `data.limit` the largest value the parent could give. | `/children/<i>/budget/<member>` for a value in the specification, `/children/<i>` for a share | `budget` |
| No run that is not this `spawn`'s child already has the identifier the runtime derives for the child. | `/children/<i>/key` | `run_exists` |

The reference runtime's bounds are its settings `children.per_spawn`, `children.per_run` and
`children.depth`, which `data.bound` names.

The `input` of a child is a free-form value of the decide reply. One that nests too deeply for the runtime
fails the reply with `controller_failed` (section 12, rule 8), like any other such value, not the `spawn`.

*Creation and admission.* A valid `spawn` creates every child at once, with one `child.started` each in the
parent's log. At most `max_concurrency` children (section 10.8) are admitted and executed. The others wait
until an admitted child ends: they are `running` with only `run.started` in their log. A waiting child
consumes no active time, `resume` changes nothing for it, and a signal to it is queued for its first decision.
The runtime itself activates only admitted children that are `running` (a child waiting for the host is
recovered by `resolve`, as any run, section 10.3), never a waiting one. A child's first activation is not a
recovery and appends no `run.resumed`; a child that cannot be activated (its controller cannot be created, for
example) fails with that error, so that its parent does not wait for it forever.

*While the parent waits for a decision*, nothing of its children is recorded in its log: a child's end and the
admission of a waiting child are recorded once the decision is accepted. A decide request sent again after a
recovery therefore has the same content (section 10.3).

*Join.* `join` waits for children to end and returns one `ChildResult` each, with the child's diffs and
evidence, so that the parent can resolve conflicts and verify (sections 6.2, 6.4).
* A `join` that names a run that is not a child of this run (a grandchild is not), or a child already
  joined, fails with `validation_failed`, `data.path` `/runs/<i>` and `data.reason` `not_a_child` or
  `already_joined`.
* A `join` whose value would be larger than the runtime's bound fails with `validation_failed`, `data.path`
  `/runs` (also when the action has no `runs`), `data.reason` `too_large`, `data.limit` and `data.size` in
  bytes, and joins nothing; the controller can join fewer children at a time. The reference runtime's bound is
  its setting `children.join_bytes`.
* The children's evidence joins the parent's ledger, so the bounds of section 5.3 apply to it: a `join` with an
  evidence item larger than the runtime's bound on one item, or that would take the parent's evidence for one
  revision over the bound on it, fails the same way (`data.path` `/runs`, `data.reason` `too_large`), with
  `data.bound` naming the bound (`results.evidence_item_bytes` or `results.revision_evidence_bytes`),
  `data.limit` and `data.size`, and joins nothing.
* A child's `finish` output larger than the runtime's bound fails the child with `controller_failed`, whose
  `data.cause` is `validation_failed` with `data.stage` `output`, `data.path` `/output` and `data.reason`
  `too_large` (the reference runtime's bound: `children.output_bytes`).

*Waiting for the host.* A pending request of a child is resolved by the host under the child's run ID. The
parent's status stays `running` meanwhile, its active time counts, and its `pending` lists only its own
requests.

*End of the parent.* When a run ends, however it ends, the runtime cancels each of its children that has not
ended: `run.cancelled`, with a `reason` that names the parent (the reference runtime: `the parent run <id>
ended`). Cancelling a parent therefore cancels its children. A child that ends after its parent produces no
`child.finished`, and what it consumes after the parent ended is not part of the parent's `usage`. A request a
child had pending is invalidated with it: a later `resolve` of it fails with `request_not_pending`
(section 8.7).

*Recovery.* A child is recovered like any run (section 10.3). The children of a runtime process that died are
taken over when their leases end: when they expire, or at once by `resume` or by a runtime that knows the owner
ended.

*What the host sees.* `child.started` and `child.finished` in the parent's log, `run.started` with `parent`
in the child's log, and each child's own log and `result` under its run ID.

### 10.12 Isolation

A tool declares the isolation it requires (`none`, `process`, `sandbox`; section 5.2). What a runtime
guarantees for a call at each level (revision 1.4):

| Level | Guarantee |
|---|---|
| `none` | Nothing beyond the protocol. The tool may run inside a trusted process. |
| `process` | The call runs in a separate process that the runtime started: a scrubbed environment, its own process group, a deadline after which the whole group is ended, and output caps. That process and everything it starts that stays in its process group are ended with the runtime, however the runtime ends. A descendant that leaves the group (on POSIX systems with `setsid`) is not guaranteed to be ended at this level, by the deadline or with the runtime; at `sandbox` it is. |
| `sandbox` | Everything of `process`, and also: no network; its own process namespace, so that nothing it starts outlives it; a file system that is read-only except the call's workspace directories and a private temporary directory; the home directory of the runtime's user replaced by an empty one; and no gain of privileges by executing a program. |

Who provides the level:

* **Extensions linked into the runtime** are trusted. Commands the runtime executes on behalf of a tool run
  through an executor, with a working directory confined to the workspace, at the level the tool declares.
* **Process workers** (section 9) are started by the runtime, which contains them: a worker runs, as a whole,
  at the highest level that the tools it provides declare. A worker that provides a `sandbox` tool therefore
  has no network for any of its tools; a tool that needs the network belongs in another worker. A sandboxed
  worker can write only the workspaces of its own run, also those created after it starts, and a private
  temporary directory.
* **Tools served by a host** (section 8.12) **or a remote worker** (section 11.6) run in that peer, in a process
  the runtime did not start and cannot contain. By default the runtime accepts the level such a tool declares
  as the peer's claim about how it runs its tool, and that peer is responsible for providing it. A runtime's
  settings MAY refuse such claims: a tool served by a host or a remote worker that declares `process` or
  `sandbox` is then disabled with `isolation_unavailable` and `data.reason` `not_contained`.

*No network* means no network interface: a Unix-domain socket on a path that the call can read is reached
through the file system. The reference runtime hides the usual places of session sockets (on Linux `/run`,
`/var/run` and the directory `XDG_RUNTIME_DIR` names) and removes the variables that name such sockets
(`DBUS_SESSION_BUS_ADDRESS`, `DBUS_SYSTEM_BUS_ADDRESS`, `SSH_AUTH_SOCK`, `GPG_AGENT_INFO`, `XDG_RUNTIME_DIR`)
from the environment; a socket bound on another readable path stays reachable.

A level is available on a machine only if the runtime can provide every guarantee of it there; a runtime finds
out by trying, and a level whose setup fails is not available. If the runtime cannot provide the level a tool
requires on the machine it runs on, the operation is disabled: the action fails with `isolation_unavailable`,
`data.isolation` the level, `data.tool` the tool and `data.reason` `machine`, and nothing runs. A `start` whose
workspace is of a kind the runtime cannot provide fails with `isolation_unavailable` and `data.reason`
`workspace` (section 8.3).

*Platforms (the reference runtime).* `sandbox` is provided on Linux only. It is not available on Windows or
macOS, where a tool that requires it fails with `isolation_unavailable` and `data.reason` `machine`. On Windows
`process` is provided with job objects, through the crate `reins-sys`, which wraps the `win32job` crate in safe
code: the runtime places itself in a job that ends every process in it when the runtime ends, however it ends,
and every process it starts, with everything that process starts, is ended when its call ends or its deadline
passes; a job reaches every descendant, so on Windows `process` also ends a descendant that leaves its process
group. On Linux and macOS `process` uses the process group, which a `setsid` descendant leaves; the Linux
`sandbox` reaches it through its own process namespace. On Linux the runtime's resident launcher is also a
child subreaper (revision 1.4, phase 4): a descendant whose parent ends is reparented to the launcher instead of
to init. When the call's process ends, at its deadline and when the call is cancelled, before its group is
ended, every live descendant of the launcher is ended, found through `/proc`, whether it left the group with
`setsid` or not; the runtime does the same before it ends the group of a process worker. Not reached are the
descendants of a launcher that is killed outright, which are reparented above it, and processes that do not
descend from the launcher (one that a daemon starts on the call's behalf). macOS has no subreaper, so there
`process` reaches the process group only. The runtime enforces no resource limits on Windows: its settings
`workers.limits` and `tools.limits` are refused there when the settings are loaded, naming the member. A
sandboxed worker of the reference runtime writes its run's directory of workspace copies,
`<state_dir>/workspaces/runs/<run>`, and the root of the run's `local` workspace; the runtime removes that
directory when it is empty, after a failed `start` and when the run closes (a crash between its creation and
its removal can leave it, empty). The worker's own program, and the interpreter and libraries it loads, must
therefore lie outside the home and temporary directories, or in the root of that `local` workspace; otherwise the
worker does not start and `start` fails with `validation_failed` at `/config/workers/<name>`.

### 10.13 Context provenance

When a context builder assembles the input of a model call, the runtime records for every candidate item its
provenance (`source`, `ref`), its size and whether it was selected, in the event `context.assembled`. The
event never contains the content itself. A context builder served by a host or a worker (section 7.9; revision
1.4) reports the items; the runtime records them as given, after checking their form.

## 11. HTTP mapping and remote workers

The HTTP binding carries the same operations as the pipe transport. Its machine-readable description is the
OpenAPI 3.1.1 document [`openapi.yaml`](openapi.yaml) in this directory; request and response pairs for every
operation are in [`fixtures/http/`](fixtures/http) (section 14). This section fixes the mapping so that both
transports stay equivalent, and it is authoritative where `openapi.yaml` says less. Sections 11.2 to 11.7 were
added in revision 1.3 ([VERSIONING.md](VERSIONING.md), section 8); they settle what revision 1.0 left open
without changing anything it stated.

### 11.1 General rules

* Authentication is a bearer token: `Authorization: Bearer <token>`. A missing or invalid token is HTTP 401
  with code `unauthorized`. Requests are made over TLS, except to a loopback address.
* There is no `hello` for hosts. The version is the path prefix `/v1`. Bodies carry no `v` and no `id`.
* A request body is the `params` object of the operation without the members that are in the path. For `GET`
  the remaining members are query parameters. A successful response body is the `result` object.
* A failed response body is `{"error": <error object>}`. The status code is derived from the code:

| HTTP status | Codes |
|---|---|
| 400 | `invalid_message`, `unsupported_version`, `unsupported_op`, `unsupported_action`, `unsupported_capability` |
| 401 | `unauthorized` |
| 404 | `not_found` |
| 409 | `conflict`, `stale_revision`, `request_not_pending`, `already_resolved`, `mismatched_reply`, `cancelled` |
| 410 | `lease_expired` |
| 422 | `validation_failed`, `isolation_unavailable` |
| 504 | `deadline_exceeded` |
| 500 | every other code |

The status describes the HTTP operation, not the run. A run that failed is reported with HTTP 200 and
`"status":"failed"` in its result.

"Every other code" is, in the order of section 4.2: `request_expired`, `request_invalidated`, `denied`,
`budget_exceeded`, `verification_failed`, `tool_failed`, `model_failed`, `controller_failed`,
`unknown_outcome`, `blocked`, `internal`. Every code of the registry therefore has exactly one status.
Application-defined codes (`x_…`) appear only inside results and events, which are HTTP 200, and never as the
code of an HTTP error response.

* A client MUST branch on `error.code` and on the members of `error.data` (section 4.3), never on the status
  alone: one status stands for several codes, and `already_resolved`, although 409, means success.
* Every successful operation answers **200** with a body, except `lease` without work, which answers **204**
  without a body (section 11.6). A server sends no other status together with a protocol body.
* `retryable` and `data` have the meaning of section 4 on both transports.

The JSON body of an error response is `ErrorBody`:

<!-- members: schema/common.schema.json#/$defs/ErrorBody -->
| Member | Type | Required | Meaning |
|---|---|---|---|
| `error` | Error | yes | Structured error. |

<!-- fixture: fixtures/valid/common/ErrorBody/lease-expired.json -->
```json
{
  "error": {
    "code": "lease_expired",
    "message": "the lease was already answered",
    "data": {
      "reason": "answered",
      "lease": "lease_V7kq2mX9bLr4TfK1sZ0aWc"
    }
  }
}
```

### 11.2 Principals and tokens

A *principal* is an identity that the runtime's settings define. Principals, their tokens and their
permissions are configuration of the runtime process: they never travel on the wire and never appear in a run
configuration, so no request can create, widen or reveal them. Each principal has

* a **name**, a Name (section 2.4). It is the identity recorded for `resolve` and the identity in logs;
* one or more **bearer tokens**. Each token is read from a file, or from an environment variable that the
  settings name explicitly. A token is never accepted from a command-line argument, a run configuration or a
  request. Several tokens per principal allow rotation;
* the **host** role, which permits every host operation (section 11.4), or not;
* a list of **remote worker names** (section 11.6) the principal may announce and lease as, possibly empty;
* whether it may **act for others** in `resolve` (below). Absent means no;
* whether, as a host, it reaches **every run** or only the **runs it started** (below; revision 1.4). Absent
  means every run;
* the **remote workers its runs may name** (below; revision 1.4). Absent means any.

A principal may be a host, a remote worker, or both. A host principal has the authority of a pipe host: a run
configuration it starts can name process workers, which run programs as the runtime's user. The settings MAY
restrict what an HTTP host may configure; a `start` they do not allow fails with `denied` before a run is
created.

A runtime records which principal started each run over HTTP. By default a host principal may operate on
every run of the runtime's store. The settings MAY restrict a host principal to the runs it started: for it,
every other run (one another principal started, one started on a pipe or before revision 1.4) does not exist,
and an operation that names it fails with `not_found`, exactly as for an unknown run. The settings MAY also
restrict which remote workers the runs of a principal may name; a `start` they do not allow fails with `denied`
(section 8.3). Separate tenants can share one runtime this way, but the runtime process, its user and its store
stay shared: a principal that may name process workers can still reach everything the runtime's user can, so a
tenant's principal does not get `process_workers` (revision 1.4). A `start` with a host-chosen `run` that
exists still answers `conflict` (`run_exists`), which reveals only that the identifier is taken.

Rules for tokens:

* A token has the syntax `b64token` of RFC 6750, at least 32 and at most 1024 characters. A runtime MUST refuse
  to start with a configured token outside these bounds, and a client MUST NOT send one.
* A token is sent only in the `Authorization` header with the scheme `Bearer` (case-insensitive) and exactly
  one space before the token. A token in the query, in a cookie or in the body is not a credential: such a
  request is treated as one without a token.
* The server MUST compare the presented token with every configured token in time that does not depend on the
  content of either, for instance by comparing fixed-length digests in constant time and examining every
  configured token whatever the outcome.
* Tokens MUST NOT appear in events, results, artifacts, the store, error messages, logs or traces, and an
  error MUST NOT repeat the presented token or the `Authorization` header.

Failures, all HTTP 401 with code `unauthorized` and a `WWW-Authenticate: Bearer realm="reins"` header (with
`error="invalid_token"` or `error="insufficient_scope"` as listed):

| `data.reason` | Situation | `WWW-Authenticate` error |
|---|---|---|
| `token_missing` | no `Authorization` header, another scheme, or a malformed header | none |
| `token_invalid` | the token matches no configured token | `invalid_token` |
| `not_permitted` | the principal lacks the host role for a host operation, or the worker name in the path is not in its list | `insufficient_scope` |
| `identity_not_allowed` | a `resolve` names another `identity` and the principal may not act for others | `insufficient_scope` |

For `resolve` the recorded identity is the authenticated principal of the token. A body that names a
different `identity` is refused with `unauthorized` unless the deployment trusts that principal to act for
others. In detail: a response without `identity` is recorded with the principal's name; one whose `identity`
equals that name is recorded as it is; one that names another identity is recorded with that identity only
when the principal may act for others, and the runtime SHOULD then log the principal next to it.

### 11.3 Requests and responses

A server examines a request in this order and answers with the first failure:

1. **Limits of the HTTP layer**: the request target and the header section (section 11.7). These are refused
   by the HTTP layer itself (414, 431), without a protocol body.
2. **Authentication** (section 11.2): 401. Nothing about runs, workers or leases is revealed to a request
   without a valid token, and its body is not read.
3. **Version**: a path that starts with `/v<n>/` with a number `n` the server does not speak is 400
   `unsupported_version` with `data.received` `n` and `data.supported` the server's range.
4. **Route**: a method and path that match no operation are 400 `unsupported_op` with `data.op` the method,
   a space and the path, for example `"DELETE /v1/runs/run_42"`. This includes `HEAD`, and `OPTIONS` unless
   the server is configured for CORS. A server sends no CORS headers unless it is configured to, for a list of
   origins.
5. **Permission** (section 11.2): 401 `not_permitted`.
6. **Body**: size, media type and JSON syntax (below): 400 `invalid_message`.
7. **Parameters**: path, query and body together form the `params` of the operation (for a remote-worker step,
   its body), which are validated as on a pipe: 400 `invalid_message` with `data.path` a JSON Pointer into the
   params, for example `/config/version`, `/run` or `/wait_ms`.
8. **Operation**: the operation runs, and fails with the codes of section 8 or 11.6.

**Path parameters.** `{run}`, `{request}`, `{ref}`, `{worker}` and `{lease}` are one path segment each.
Identifiers may contain `/`, `?`, `#`, `%` and other characters with a meaning in URLs (section 2.4), so a
client MUST percent-encode every byte of a path parameter outside `A-Z a-z 0-9 - . _ ~`, with upper-case hex
digits. A server splits the path at `/` first and percent-decodes each segment exactly once; a segment that
does not decode to a valid identifier (or, for `{worker}`, a valid Name) fails at step 7 with `data.path`
`/run`, `/request`, `/ref`, `/worker` or `/lease`. Paths have no trailing `/` and no empty segments.

A path parameter made only of `.` characters, such as the run ID `..`, is encoded completely: every `.` as
`%2E` (protocol 1.3). URL libraries, proxies and servers remove the dot segments `.` and `..` from paths
(RFC 3986 section 5.2.4), and would send such a request to another route. A client MUST NOT pass the request
target through a parser that also takes `%2E` for a dot, as the WHATWG URL parser does; it sends the encoded
path as it is. A server routes the path it receives and never removes dot segments itself.

**Query parameters.** Only the names in the operation's row of section 11.4 are allowed, each at most once.
The steps of a remote worker (section 11.6) have none: any query parameter refuses them, `wait_ms` of `lease`
included, which is a member of the body (protocol 1.3). An integer is written in decimal without sign or leading zeros (`0|[1-9][0-9]*`), at most 2^53 − 1, and then
checked against the schema bounds. An unknown, repeated, empty or malformed parameter fails at step 7 with
`data.path` `/<name>`.

**Request bodies.**

* A body is one JSON text with the rules of section 2.1 except framing: UTF-8 without a byte order mark, an
  object, no duplicate member names. Line feeds and other insignificant whitespace are allowed. A body nested
  deeper than the server accepts (section 12, rule 8) is a JSON text all the same: it fails at step 7 as on a
  pipe, with `data.path`, not with `not_json`.
* `Content-Type` is `application/json`, optionally with the parameter `charset=utf-8` (case-insensitive). A
  non-empty body with another or no media type fails with `data.reason` `content_type` and `data.path` `""`.
  A body that is not a JSON object fails with `data.reason` `not_json` and `data.path` `""`. A server MAY
  refuse a body with a `Content-Encoding` other than `identity` (`data.reason` `content_type`).
* An empty body (`Content-Length: 0`, or no body) of a `POST` means `{}`. `cancel`, `resume`, `lease` and
  `renew` are therefore sent without a body when they have nothing to say; for `start`, `signal` and `resolve`
  an empty body fails at step 7 because members are required.
* A `GET` has no body; a client MUST NOT send one, and a server MAY refuse it with `invalid_message`.

**Responses.**

* A response with a body has `Content-Type: application/json` (UTF-8) and the body is one JSON object: the
  result, the `Lease`, or `ErrorBody`. The only exception is the event stream of section 11.5.
* Every response carries `Cache-Control: no-store`.
* A server ignores `Accept`, except to select the event stream of `GET /v1/runs/{run}/events`.

**Transport failures.** A client MUST treat as a transport failure every answer that is not a protocol answer:
a closed connection, a timeout, a status with a body that is not `application/json` (from a proxy, or the 414
and 431 of the HTTP layer), and any status not used by this section. The outcome of the operation is then
unknown, exactly as for a lost reply on a pipe, and the client repeats it under the rules of section 10.3 for
hosts and of section 11.6 for remote workers.

### 11.4 Host operations

| Operation | Request |
|---|---|
| `start` | `POST /v1/runs` |
| `events` | `GET /v1/runs/{run}/events?after=&limit=&wait_ms=` |
| `subscribe` | the same `GET` with `Accept: text/event-stream` |
| `signal` | `POST /v1/runs/{run}/signal` |
| `resolve` | `POST /v1/runs/{run}/requests/{request}/resolve` |
| `cancel` | `POST /v1/runs/{run}/cancel` |
| `resume` | `POST /v1/runs/{run}/resume` |
| `result` | `GET /v1/runs/{run}/result?wait_ms=` |
| `artifact` | `GET /v1/runs/{run}/artifacts/{ref}?offset=&limit=` |

Bodies, by definition in the schemas:

| Operation | Request body | 200 response |
|---|---|---|
| `start` | `StartParams` | `StartResult` |
| `events` | none; query `after` (required), `limit`, `wait_ms` | `EventsResult` |
| `subscribe` | none; query `after`, or the header `Last-Event-ID` (section 11.5) | event stream |
| `signal` | `SignalBody` | `SignalResult` |
| `resolve` | `ResolveBody` | `ResolveResult` |
| `cancel` | `CancelBody`, or none | `CancelResult` |
| `resume` | `Empty`, or none | `ResumeResult` |
| `result` | none; query `wait_ms` | `ResultResult` |
| `artifact` | none; query `offset`, `limit` | `ArtifactResult` |

<!-- members: schema/host.schema.json#/$defs/SignalBody -->
| Member | Type | Required | Meaning |
|---|---|---|---|
| `input` | any JSON | yes | Host-defined content, delivered to the controller verbatim. |

<!-- members: schema/host.schema.json#/$defs/ResolveBody -->
| Member | Type | Required | Meaning |
|---|---|---|---|
| `response` | ApprovalResponse or InputResponse | yes | An approval response for an approval request, an input response for an input request. |

<!-- members: schema/host.schema.json#/$defs/CancelBody -->
| Member | Type | Required | Meaning |
|---|---|---|---|
| `reason` | string | no | Why, for people. Reported in `run.cancelled`. |

Each operation fails with the codes section 8 gives it, and with the codes of sections 11.2 and 11.3. `unsubscribe`
is closing the event stream. `hello` does not exist: there is nothing to negotiate, because a host that sends no
`hello` provides nothing (section 8.12) and every host capability (section 3.3) is in effect over HTTP.
`provide` and `put_artifact` (revision 1.4) do not exist either. A host that uses HTTP provides nothing; a remote
worker changes what it provides by announcing again (section 11.6), and creates artifacts with the lease step
`artifact_put`.

**Host-served extensions are not available over HTTP.** An HTTP request is answered by the server and cannot
carry requests from the runtime to the host, so an HTTP host serves no controller, tool, model or policy, and
version 1 defines no callback mechanism. A `start` whose configuration names a controller of kind `host` or a
policy of kind `host` fails with `validation_failed`, `data.stage` `config` and `data.path`
`/config/controller/kind` or `/config/policy/kind`, and creates no run, as it fails on a pipe whose host does not
provide them. An HTTP host obtains

* controllers, tools and models from **remote workers** (section 11.6), which may be programs the host runs
  itself, next to its HTTP client, or from process workers and the runtime's built-in set;
* policy decisions from a static policy: a rule with the decision `defer` turns a call into an approval
  request, which the host answers with `resolve`;
* policy decisions from a policy of kind `worker` (section 9; revision 1.4): a host serves its policy through a
  remote worker instead, which provides it with the worker capability `policies` (section 11.6).

A run started on a pipe with host-served extensions can be read, followed and cancelled over HTTP. An operation
that recovers it over HTTP (`resume`, and `resolve` or `signal` for a run that is not active, section 10.3)
fails as recovery fails for a pipe host that does not provide those extensions. A runtime that serves a pipe
host and HTTP at once offers what the pipe host serves only to runs a pipe operation starts or recovers: a run
that an HTTP operation starts or recovers, and a run started over HTTP whoever recovers it later, is served as
if the pipe host provided nothing (protocol 1.3), so that an HTTP principal never makes the pipe host serve a
run it did not start.

**Waiting reads.** `events` and `result` with `wait_ms` are long polls: the server answers when the condition
of section 8.4 or 8.10 holds or the wait is over, and then with 200 and whatever the operation returns at that
moment (an `events` page may be empty). The server MAY cap `wait_ms`; the cap MUST NOT be lower than 30 000
(section 8.4) and the server answers no later than the cap. A client sets `wait_ms` no larger than what is left
of its own deadline for the call, and its HTTP timeout longer than `wait_ms`. When a principal has reached its
limit of concurrent waiting requests (section 11.7), the server answers at once as if `wait_ms` were 0 and adds
`Retry-After`; the client MUST NOT send the next waiting request of that principal before the time it states.

**Repeating operations.** The rules of section 10.3 for hosts apply unchanged. A host that must be able to
repeat `start` after a transport failure chooses the run ID itself: a repeated `start` then answers `conflict`
with `data.reason` `run_exists`.

### 11.5 Server-sent events

As a server-sent event stream, each event is one SSE message whose `data` is the event object and whose
`event` field is the event type. A durable event has `id` set to its `seq`; an ephemeral event has no `id`,
so that the `Last-Event-ID` a client sends when it reconnects is always the cursor of section 8.13. The server
closes the stream after the last durable event of a run in a final state.

* **Selection.** `GET /v1/runs/{run}/events` is `subscribe` when its `Accept` header lists `text/event-stream`
  with a non-zero quality, and `events` otherwise.
* **Cursor.** The header `Last-Event-ID`, when present, is the cursor; otherwise the query parameter `after`
  is, and one of them is required. Both use the syntax of an integer query parameter (section 11.3); a bad
  value fails with `invalid_message` and `data.path` `/after`. `limit` and `wait_ms` are not allowed with a
  stream (`invalid_message`, `data.path` `/limit` or `/wait_ms`).
* **Before the stream.** Every failure up to the first byte of the stream (authentication, `not_found`, a bad
  cursor) is an ordinary JSON error response. After the response headers have been sent, failures cannot be
  reported: the server closes the stream and the client learns the error when it reconnects.
* **Headers.** `200`, `Content-Type: text/event-stream`, `Cache-Control: no-store`, and no content coding.
* **Messages.** A message is the lines `id: <seq>` (durable events only), `event: <type>` and
  `data: <the event as one line of JSON>`, then an empty line. The JSON is written without line breaks.
* **Heartbeat.** While no event is sent, the server sends a comment line (a line that starts with `:`) at least
  every 15 seconds. A client that receives nothing for 45 seconds treats the stream as dead, closes it and
  reconnects. The server MAY send `retry: <ms>` to set the delay before a reconnection.
* **End.** A client knows the stream is complete when it has received `run.completed`, `run.failed` or
  `run.cancelled`, which is always the last durable event (section 8.13); the server closes the stream after
  it. A stream that closes earlier was disconnected, and the client reconnects. Subscribing to a run in a
  final state delivers the remaining durable events, then closes.
* **Slow readers.** The server keeps a bounded queue per stream. When it fills, the server first merges or
  drops ephemeral events (section 8.13) and then MAY close the stream. Durable events are never lost: the
  client reconnects with `Last-Event-ID` set to its cursor and reads them from the log.
* **Closing.** A server MAY close any stream at any time, for example when it shuts down or when a stream has
  been open for long. A client reconnects with its cursor and backs off (at least the `retry` delay, at least
  one second after repeated failures).
* **Limits.** A principal that has reached its limit of concurrent streams (section 11.7) receives `200` with
  `Retry-After` and a stream that contains only a `retry:` line, which the server then closes.
* **Browsers.** `EventSource` cannot send an `Authorization` header; a browser client reads the stream with
  `fetch` instead.

Delivery across reconnects is at-least-once, as on a pipe: a client compares `seq` with its cursor.

### 11.6 Remote workers

A worker that cannot be a child process of the runtime connects to it instead and *leases*
requests.

| Step | Request | Meaning |
|---|---|---|
| announce | `POST /v1/workers/{worker}/hello` | The body is what a worker's `hello` result contains, with `protocol` as a range `{min, max}`. The response is `{protocol, runtime, capabilities}`. |
| lease | `POST /v1/workers/{worker}/lease` | Long poll. The response is `{lease, expires_in_ms, request}`, where `request` is a complete `decide` or `invoke` message, or HTTP 204 when there is no work. |
| stream | `POST /v1/workers/{worker}/leases/{lease}/delta` | The body is a stream item. |
| renew | `POST /v1/workers/{worker}/leases/{lease}/renew` | Extends the lease. The response is `{expires_in_ms}`. |
| reply | `POST /v1/workers/{worker}/leases/{lease}/reply` | The body is the reply message. |
| artifact_read | `GET /v1/workers/{worker}/leases/{lease}/artifacts/{ref}?offset=&limit=&run=` | Reads part of an artifact for the leased request: the worker request `artifact` of section 7.10. Worker capability `artifacts`. Revision 1.4. |
| artifact_put | `POST /v1/workers/{worker}/leases/{lease}/artifacts` | Creates an artifact during the leased `invoke` of a tool: the worker request `put_artifact` of section 7.10. Worker capability `artifacts`. Revision 1.4. |

* A lease gives one worker the exclusive right to answer one request until the lease expires.
* **A reply, a delta or a renewal is accepted only while its lease is valid.** Afterwards it fails with
  `lease_expired` and has no effect.
* A worker that needs longer than `expires_in_ms` MUST renew before the lease expires.
* When a lease expires without a reply, the runtime treats the request as unanswered. A `decide` request, a
  model call or a call to an idempotent tool may be leased again, to the same or to another worker. A call to
  a tool that is not idempotent is not leased again: its outcome is unknown (section 10.3).
* When the request of a lease was closed by cancellation or by its deadline, `renew`, `delta` and `reply`
  fail with `cancelled` or `deadline_exceeded`, and the worker SHOULD stop working on it.
* The deadline and the lease are independent. The deadline belongs to the request; the lease to the worker.

Transport details stay out of controller and tool code: the messages a worker handles are the same over a
pipe and over a lease.

Bodies, by definition in the schemas (`Empty` responses are `{}`):

| Step | Request body | Success |
|---|---|---|
| announce | `WorkerAnnouncement` | 200 `HostHelloResult` |
| lease | `LeaseParams`, or none | 200 `Lease`, or 204 without a body |
| stream | `InvokeDelta` | 200 `Empty` |
| renew | `Empty`, or none | 200 `LeaseRenewal` |
| reply | `DecideReply`, `InvokeReply` or `ErrorReply` | 200 `Empty` |
| artifact_read | none | 200 `ArtifactResult` |
| artifact_put | `ArtifactPut` | 200 `ArtifactRef` |

**Remote worker names and the run configuration.** `{worker}` is a Name. A remote worker name is global to
the runtime process, not scoped to a run: the settings list the names principals may serve (section 11.2),
and a run uses a remote worker through an entry of kind `remote` in its `workers` (section 9) whose key is
that name, for example `"workers": {"ci-runner": {"kind": "remote"}}`. The entry has no other member: a
remote worker has no command, receives no environment from the runtime, and states what it provides in its
announcement. Such an entry requires the host capability `remote_workers` (section 3.3); over HTTP it is
always in effect. When the run is started, an announcement of that name MUST be in effect, and what the run
names from the worker (its controller, tools, models and policy) is checked against it as for a process
worker; a `start` without one fails with `validation_failed`, `data.stage` `config` and `data.path`
`/config/workers/<name>`. Remote workers connect to the runtime process that serves the HTTP endpoint, and
requests of runs active in that process are offered there only.

**announce.** The body is a `WorkerAnnouncement`:

<!-- members: schema/adapter.schema.json#/$defs/WorkerAnnouncement -->
| Member | Type | Required | Meaning |
|---|---|---|---|
| `protocol` | ProtocolRange | yes | Inclusive range of protocol major versions a peer can speak. |
| `worker` | PeerInfo | yes | Name and version of an implementation, for diagnostics only. |
| `capabilities` | Capabilities | yes | Protocol capabilities a peer supports. |
| `provides` | WorkerProvides | yes | What a worker serves. |

* The path fixes the major version: `protocol` in the response is 1 under `/v1`. An announcement whose range
  does not contain it fails with `unsupported_version`, `data.received` its `protocol.min` and
  `data.supported` the server's range.
* `capabilities` in the response are those the runtime supports for workers, as in its worker `hello`
  (section 7.2). The negotiated set of the remote worker is `base ∪ (announced ∩ response)` (section 3.2).
* `provides` follows section 7.2; a name provided twice within one kind fails with `invalid_message`.
* An announcement is in effect from its response until it is replaced by the next announcement of the same
  name or the runtime process stops. Announcing again is harmless, so a worker announces whenever it starts
  and whenever `lease` answers `conflict` with `data.reason` `hello_required`. Every instance that serves one
  name MUST announce the same `capabilities` and `provides`, apart from the members described next; the latest
  announcement wins.
* **Members that a worker capability permits** (revision 1.4). A worker first announces without the members
  that worker capabilities permit. When the response lists a capability, it announces again with those
  members. Two announcements of one worker may differ only in such members. In revision 1.4 such members are
  `provides.policies` (worker capability `policies`), and, with the worker capability `provide` (phase 4), the
  `capabilities` of a controller item, the `features` of a model item, `provides.context_builders` and
  `provides.observers` (section 7.2). A runtime that does not list the capability never receives the members,
  and the worker cannot serve them there. When the second announcement is refused with `invalid_message` whose
  `data.path` points into such a member (a runtime that listed the capability but does not accept it, or a
  proxy that removes it), the worker announces again without those members and keeps the set of the plain
  announcement. A run created between the two announcements gets the plain set, which is the narrower one. An announcement that negotiates a worker
  capability but leaves out the members it permits does not withdraw them: when the announcement it replaces
  negotiated the same capability, its members stay in effect, so that the first announcement of a restarting
  instance does not take them from the other instances of its name. Only an announcement that lists the
  members (an empty list withdraws all of them) or that does not negotiate the capability replaces them.
* A request is formed under the announcement in effect when it is leased, and its reply is checked against the
  negotiated set of that announcement. The runtime leases a `decide` request only under an announcement that
  negotiated every capability of the run's set (section 3.3), or, when the announcement's item of the run's
  controller declares `capabilities`, whose set for that controller (section 3.2) holds every capability of
  the run's set (revision 1.4); otherwise the request fails, and the run fails with `controller_failed` and
  `data.cause` `unsupported_capability`.
* When the runtime needs what a remote worker provides and no announcement of it is in effect (for example
  after a restart of the runtime), it waits for one; the wait counts against the deadline of the request it is
  forming. A tool, model or context builder that the announcement in effect no longer provides is missing for
  the run, as for a process worker that no longer provides it and for an item a host withdraws (section 8.15): a
  call of such a tool fails with `unsupported_capability` and `data.capability` `tool:<name>`, not with
  `tool_failed`, and a model call with such a builder as for an unknown builder.

<!-- fixture: fixtures/valid/adapter/WorkerAnnouncement/model-only.json -->
```json
{
  "protocol": {
    "min": 1,
    "max": 2
  },
  "worker": {
    "name": "gpu-box",
    "version": "0.9.2"
  },
  "capabilities": [],
  "provides": {
    "models": [
      {
        "name": "local"
      }
    ]
  }
}
```

**lease.** The body is a `LeaseParams`, or empty:

<!-- members: schema/adapter.schema.json#/$defs/LeaseParams -->
| Member | Type | Required | Meaning |
|---|---|---|---|
| `wait_ms` | integer ≥ 0 | no | How long to wait for a request when none is available. Absent means 0. The runtime MAY cap it; a cap MUST NOT be lower than 30 000. |

* Without an announcement of `{worker}` in effect, `lease` fails with `conflict`, `data.reason`
  `hello_required`.
* Every request addressed to a remote worker name (a `decide` request for a controller it provides, an
  `invoke` for a tool, model or policy it provides) waits in one queue per name, oldest first. A request whose
  lease expired goes back to the front.
* When a request is queued, the response is a `Lease` at once. Otherwise the server waits up to `wait_ms`
  (capped as for `events`, section 11.4) for one, and answers 204 without a body when the wait is over.
  A principal that has reached its limit of concurrent waits or of leases held (section 11.7) receives 204 at
  once, with `Retry-After`. `Retry-After` goes with a 204 only: a `Lease` is answered without it, also when it
  is granted at once to a principal whose waits are all taken (protocol 1.3).
* One lease carries one request. A worker that can work on several requests at once calls `lease` several
  times; workers that call `lease` concurrently for one name compete, and each request goes to exactly one of
  them.

<!-- members: schema/adapter.schema.json#/$defs/Lease -->
| Member | Type | Required | Meaning |
|---|---|---|---|
| `lease` | LeaseId | yes | Identifier of a lease that gives one remote worker the right to answer one request (section 11.6). Chosen by the runtime, unique across restarts and not guessable. |
| `expires_in_ms` | integer ≥ 1 | yes | Milliseconds from the response until the lease expires unless it is renewed. |
| `request` | DecideRequest or InvokeRequest | yes | The leased request: a complete `decide` or `invoke` message, as it would be written to a worker's pipe. It always carries `op`. |

* **Leasing is writing.** Granting a lease is the equivalent of writing the request to a worker's pipe.
  Everything the runtime records before it writes an `invoke` to a pipe (for a tool that is not idempotent,
  the started mark of section 10.3) it records before it sends the `Lease` response, and the request's
  deadline began when the request was queued. `deadline_ms` of a leased `invoke`, and of a leased `decide`
  with capability `deadline`, is the time that is left of that deadline when the lease is granted.
* A request that is leased again keeps its `id`: it is the same request, offered again. The `decide` deadline
  covers every lease of the request together, as it covers resending to a restarted worker (section 6.5).
* The `id` of a leased `invoke` is its call ID, the `call` of the run's events, as on a pipe (section 7.3); a
  leased `decide` has its usual `id` (section 6.1). Call IDs are unique within a run only, and one queue holds
  the requests of every run that names the worker, so two leases can carry the same `id`. A step names its
  lease, which tells them apart; a worker that keeps state per request keys it by `run` and `id`, or by the
  lease (protocol 1.3).
* The runtime chooses `expires_in_ms`; it SHOULD NOT be shorter than 10 000. A lease ID is chosen by the
  runtime, has at least 128 bits of randomness, uses only the characters `A-Z a-z 0-9 - . _ ~`, and is never
  reused, not even by another runtime process on the same store.

<!-- fixture: fixtures/valid/adapter/Lease/decide.json -->
```json
{
  "lease": "lease_V7kq2mX9bLr4TfK1sZ0aWc",
  "expires_in_ms": 30000,
  "request": {
    "v": 1,
    "op": "decide",
    "id": "run_42/0",
    "run": "run_42",
    "controller": "triage",
    "input": {
      "task": "Find out why the nightly build fails."
    },
    "state": {},
    "event": {
      "type": "start"
    }
  }
}
```

**stream, renew and reply.** A lease is in one of four states: *active*; *answered*, once a reply was taken
(whether accepted or rejected); *expired*, once `expires_in_ms` passed without a renewal; *closed*, once its
request was closed by cancellation or by its deadline. The first transition out of *active* wins. The server
remembers an ended lease at least until the time it would have expired, and MAY forget it afterwards. Each of
the three steps is examined in this order, after steps 1 to 5 of section 11.3:

1. **The lease.** A lease that the server does not know for `{worker}`, including one of another worker name
   and one from before a restart, fails with `lease_expired`, `data.reason` `unknown`. An answered lease fails
   with `lease_expired`, `data.reason` `answered`; an expired one with `lease_expired`, `data.reason`
   `expired`; a closed one with `cancelled` (409) or `deadline_exceeded` (504). `data.lease` is the lease.
2. **The body** (`delta` and `reply` only). A body that is not a JSON object with a string `id` fails with
   `invalid_message` and has no effect; the lease stays as it was. A body with an `op` member is a request,
   which a worker never sends: it fails as such a line does on a pipe (section 2.7, steps 3 and 4:
   `unsupported_version`, `invalid_message` with `data.path` `/op`, or `unsupported_op`) and has no effect
   either (protocol 1.3).
3. **The request.** An `id` that is not the `id` of the leased request fails with `mismatched_reply` and has no
   effect; the lease stays as it was. A `delta` for a leased `decide` request fails with `invalid_message`
   and has no effect.
4. **The message.** The reply or stream item is examined as on a pipe (sections 2.7, 6.5 and 7.4), against the
   negotiated set it was leased under. If that fails, the request fails exactly as it would on a pipe (for a
   `decide` reply, the run fails with `controller_failed`), the lease is answered, and the response carries the
   error with its status.
5. **Accepted.** A `delta` is forwarded as on a pipe and does not renew the lease. A reply answers the request
   and the lease. The response is 200 with `{}`. It means that the runtime took the message, not that its
   consequences are durable.

`renew` has no body, or `{}`, and examines only the lease. Its response is a `LeaseRenewal`; the lease then
expires `expires_in_ms` after the response. A renewal never extends the request's deadline. Workers SHOULD
renew when half of the time is left: a renewal is also how a worker learns that its request was cancelled.

<!-- members: schema/adapter.schema.json#/$defs/LeaseRenewal -->
| Member | Type | Required | Meaning |
|---|---|---|---|
| `expires_in_ms` | integer ≥ 1 | yes | Milliseconds from the response until the lease expires unless it is renewed again. |

**Duplicate and late replies.** A second reply to the same lease fails with `lease_expired` and `data.reason`
`answered`, and changes nothing; it is what a worker sees when it repeats a reply whose response it did not
receive, and it tells the worker that the request is closed. A reply after the lease expired fails with
`lease_expired` and `data.reason` `expired` (or `unknown`, once the server has forgotten the lease); it is
*late* in the sense of section 7.5 and changes nothing, even when nobody has leased the request since.

**Expiry.** When a lease expires, a `decide` request, a model call or a call to an idempotent tool goes back to
the front of its queue with the same `id`, and its deadline keeps running. A call to a tool that is not
idempotent fails with `unknown_outcome`: the worker may have executed it, and version 1 has no reconcile
message for worker tools (section 10.3). A lost `Lease` response cannot be told apart from a lease the worker
abandoned and has the same consequence, which is one more reason for a remote tool to be idempotent, for
instance by remembering the `effect` IDs it has completed.

**Cancellation and deadlines.** When a run is cancelled or a request's deadline passes, a queued request leaves
its queue and a leased one is closed; the effect fails with `cancelled` or `deadline_exceeded` as on a pipe
(section 7.5). The runtime cannot send `cancel` to a remote worker: the worker learns it from the response to
its next `renew`, `delta` or `reply`.

**Restarts.**

* A worker that restarts loses its leases. They expire and are treated as above. The new process announces
  again and leases anew.
* Announcements, queues and leases live in the memory of the runtime process and do not survive it, as a pipe
  does not survive the process at either end. After a restart of the runtime, every earlier lease is unknown
  (`lease_expired`, `data.reason` `unknown`) and `lease` answers `conflict` with `data.reason`
  `hello_required` until the worker announces again. Runs are recovered by section 10.3: a `decide` request
  is formed again and queued with its `id`; a model call or a call to an idempotent tool with a started mark
  and no result runs again with a new call ID; a call to a tool that is not idempotent whose `Lease` was sent
  has a started mark and reconciles as `unknown`, while one that was only queued has none and is queued again.
* With the worker capability `durable_leases` in the announcement under which a call of a tool that is not
  idempotent was leased, the runtime records the lease before it sends it and restores it when it starts
  again: `renew`, `delta` and `reply` with that lease are answered as before the restart, until it expires
  (`expires_in_ms` is renewed from the restart), and a reply decides the reconciliation of the call (section
  10.3): a value means `applied`; an error or expiry means `unknown`. A worker that lists the capability keeps
  a lease's work when a step fails with a transport failure, and keeps trying until the lease would have
  expired. Revision 1.4.

**Answers to a worker** (protocol 1.3). How a worker treats what it receives, besides the successes above:

* To `announce` and `lease`: 204 means lease again, after `Retry-After` if it is given. 409 `conflict` with
  `data.reason` `hello_required` means announce again. 400, 401 and 404 mean that the configuration is wrong
  (the version, the token, the worker name or the body) and that repeating the request will not help: the
  worker reports it and stops, or keeps trying after a growing delay until an operator fixes it. A 500 with
  `Retry-After` means wait that long; any other 500, and every transport failure (section 11.3), means try again
  after a growing delay.
* To `renew` and `delta`: 409 `cancelled`, 504 `deadline_exceeded` and 410 `lease_expired` mean that the lease is
  over: the worker stops the work and sends nothing more for it.
* To `reply`: 200, and 410 `lease_expired` with `data.reason` `answered`, mean done. Every other protocol answer
  also ends the worker's part: the reply was not taken, sending it again cannot change that, and the worker logs
  it. A transport failure leaves the outcome unknown: the worker sends the same reply again until the lease
  would have expired, and a duplicate is answered `answered`.

**Artifacts** (revision 1.4). With the worker capability `artifacts` in the announcement under which a request
was leased, the worker reads and creates artifacts for it with the lease steps `artifact_read` and
`artifact_put`, which are the worker requests `artifact` and `put_artifact` of section 7.10 with the lease in
place of `invoke`: the same scope by reference, kinds, bounds and errors. The query parameters of
`artifact_read` are the members `offset`, `limit` and `run` of `WorkerArtifactParams`; the body of
`artifact_put` is an `ArtifactPut`, `PutArtifactParams` without `invoke`. Both are examined like `renew`: valid
only while the lease is active (`lease_expired` otherwise, with its reasons), and `cancelled` or
`deadline_exceeded` once its request was closed. A `decide` lease may read; only the lease of an `invoke` of a
tool may create; any other lease answers 409 `conflict` with `data.reason` `not_in_flight` and `data.lease`.
Without the capability in that announcement both fail with 400 `unsupported_capability` and `data.capability`
`artifacts`. A reference the lease may not read answers 404 `not_found` with `data.ref`, as a missing one does.

<!-- fixture: fixtures/http/artifact_put/json.json -->
```json
{
  "operation": "artifact_put",
  "description": "A worker stores a JSON report during its leased tool call; the response follows the durable write (revision 1.4).",
  "request": {
    "method": "POST",
    "target": "/v1/workers/ci-runner/leases/lease_Qm3nB8xY1cZ5vD0aL6tR2e/artifacts",
    "headers": {
      "authorization": "Bearer example-worker-token-not-a-real-secret",
      "content-type": "application/json"
    },
    "body": {
      "kind": "json",
      "content": "{\"failed\":[\"empty-input\"]}",
      "media_type": "application/json"
    }
  },
  "response": {
    "status": 200,
    "headers": {
      "content-type": "application/json",
      "cache-control": "no-store"
    },
    "body": {
      "ref": "json_8c1d0e5a7f3b2946",
      "kind": "json",
      "bytes": 26,
      "media_type": "application/json"
    }
  }
}
```

**What a remote worker is trusted with.** A principal that may serve a worker name receives every request of
every run that names it: task input, controller state and tool arguments. Workspace handles in an `invoke`
name paths on the runtime's machine, so a remote tool that uses them must run where those paths are
reachable. A remote worker provides policies only with the worker capability `policies` (revision 1.4). A
policy query is leased as an `invoke` request; it has no effect, so one whose lease expired is leased again.

### 11.7 Limits

A server MUST enforce the limits marked MUST and SHOULD enforce the others. None of them needs an error code
of its own.

| Limit | Rule | When it is exceeded |
|---|---|---|
| Request body | MUST accept 16 777 216 bytes (section 2.1) and MUST refuse more. | 400 `invalid_message`, `data.reason` `too_large`, `data.limit` the limit; the server need not read the rest of the body. |
| Response body | At most 16 777 216 bytes. `events` returns fewer events rather than a larger page. | — |
| Request target (path and query) | MUST accept 4 096 bytes. | 414 from the HTTP layer, a transport failure. |
| Header section | MUST accept 16 384 bytes. | 431 from the HTTP layer, a transport failure. |
| JSON nesting | SHOULD accept 128 levels, the body object included (section 12), and MAY refuse deeper bodies. | 400 `invalid_message` at step 7, with `data.path` the first value nested too deeply and no `data.reason`: the body is a JSON text (protocol 1.3). |
| `wait_ms` of `events`, `result` and `lease` | MAY be capped; a cap is at least 30 000. | The server answers when the cap is reached. |
| Concurrent waiting requests per principal (`events`, `result` and `lease` that wait) | SHOULD be limited, to no fewer than 16. | Answered at once as if `wait_ms` were 0, with `Retry-After`. |
| Concurrent event streams per principal | SHOULD be limited, to no fewer than 16. | A stream with `Retry-After` and only a `retry:` line, then closed (section 11.5). |
| Queue of one event stream | SHOULD be bounded. | Ephemeral events merged or dropped, then the stream MAY be closed. |
| Leases held per principal, and leases in total | SHOULD be bounded. | `lease` answers 204 with `Retry-After`. |
| Connections; time to read the request headers and body; idle connections | SHOULD be limited. | The connection is closed: a transport failure. |
| Requests in flight | MAY be limited. | 500 `internal`, `retryable` true, `data.reason` `too_many_requests`, with `Retry-After`. |

`Retry-After` is a number of seconds, at least 1. A client MUST NOT send the request it answered again before
that time has passed. Version 1 has no rate-limit code: a server limits load with the rules above, never with a
status this section does not use.

## 12. Security rules

1. **Untrusted content.** Model output, tool output and repository content are data. A runtime, controller or
   tool MUST NOT treat text found in them as an instruction from the host, and nothing in them can grant a
   permission, change a policy, resolve a request or alter a budget. Only three things carry the host's
   authority: the task and configuration passed to `start`, signals, and responses passed to `resolve`.
2. **Proposals are not actions.** A tool call inside a model output does nothing. It runs only if the
   controller issues a `tool` action, the arguments pass the tool's `input_schema`, and the permission check
   of section 10.4 passes at execution time.
3. **Least privilege.** The effective permission of a call is the intersection of host policy, workspace
   grants, task scope and the tool's declaration. Extensions can only narrow it. Denial is final for the
   exact action; no response means no execution.
4. **Approvals are specific.** An approval covers one action with exactly the arguments, scope and revision
   it is bound to, and executes at most once. It cannot be replayed, transferred to other arguments or used
   after the bound files changed.
5. **Credentials.** Credentials MUST NOT appear in the run configuration, in any protocol message, event,
   result, artifact, extension member or error message. A provider adapter reads its credential from the
   environment of the process it runs in. A worker does not inherit the runtime's environment (section 9),
   and a credential reaches a worker only through `{"from": "NAME"}`. Implementations SHOULD redact
   values that look like credentials from logs and traces, and exporting traces to a remote system is opt-in.
6. **Confinement.** A tool MUST resolve every path against the root of its workspace handle and MUST refuse a
   path that leaves it, including through `..`, absolute paths and symbolic links. A tool that needs
   containment declares `isolation`. The runtime contains the processes it starts (executor commands and
   process workers) at the declared level, disables what it cannot provide, and MAY refuse the levels that
   hosts and remote workers claim for the tools they serve (section 10.12; revision 1.4).
7. **Identifiers are not secrets and not paths.** Identifiers and names are restricted to ASCII so that they
   cannot smuggle path separators with special meaning, control characters or bidirectional overrides into
   logs and file names. An implementation MUST NOT use an identifier as a file path without encoding it.
8. **Resource limits.** A receiver MUST enforce the line limit of section 2.1 and SHOULD limit JSON nesting
   depth (128 levels is enough for every message this document defines, apart from free-form slots). Budgets
   and deadlines bound everything a controller can request. A receiver that limits nesting accepts at least
   128 levels of arrays and objects, the message object included (`{"a":[[1]]}` nests three). A deeper message
   is still a JSON text, not a malformed line: when its `id` can be read it fails at step 7 of section 2.7, as
   a string with an unpaired surrogate escape does (section 2.6), with `invalid_message` and `data.path` the
   first array or object nested too deeply (protocol 1.3). A runtime MUST accept free-form values (section
   2.5) of at least 100 levels of nesting, and controller `state` of at least 112, and MUST deliver them in
   every message it derives from them; the messages this document defines wrap a free-form value in at most 16
   further levels, so every such message stays within 128. A runtime MAY refuse a deeper value where it
   enters: a host operation with `invalid_message` (`data.path`, `data.reason` `too_deep`, `data.limit`); a
   decide reply with `controller_failed`, whose `data.cause` is that `invalid_message`; a tool's or model's
   value or evidence with `validation_failed` (stage `output`, `data.reason` `too_deep`); and an error reply of
   an adapter whose `data` is too deep with `tool_failed` for a tool, and `model_failed` for a model or a
   context builder (`data.reason` `too_deep`, `data.limit`, `data.path` into the error, `data.cause` the error
   without its `data`). The `schema` of an `input` action is bounded like a free-form value, because
   `input.requested` and the `pending` of a result carry it. A runtime MAY drop a stream item whose `delta`
   nests deeper than 100 levels instead of delivering it in `tool.progress` or `model.delta` (deltas may be
   dropped anyway, section 7.4), so that every message it derives stays within 128. Revision 1.4.
9. **Display.** Events carry untrusted strings (tool names from model output, file paths, prompts). A host
   MUST treat them as untrusted when rendering them.
10. **Transport.** Pipes to child processes are private to the two processes. The HTTP endpoint requires
    bearer authentication and, away from loopback, TLS.
11. **Principals and tokens.** Who may use the HTTP endpoint, as a host or as which remote worker, is decided
    by the runtime's settings alone (section 11.2). Tokens come from a file or from an environment variable the
    settings name, never from a request or a run configuration; they are compared in constant time and never
    appear in events, results, errors, logs or the store. A remote worker receives no environment and no
    credential from the runtime: it brings its own.
12. **Served extensions see only what they are given** (revision 1.4). An observer served by a host or a worker
    receives only redacted events (section 7.9). A context builder receives a workspace handle that grants at
    most `fs.read`. `run_info` carries no credential and no member of the configuration beyond what section 6.1
    lists.
13. **Artifacts by reference** (revision 1.4). A host or a worker reads an artifact only while a request that
    mentions its reference, or the call that created it, is in flight, and never a record private to the
    runtime (section 7.10). A peer never creates a `diff` artifact: a diff artifact always records a change the
    runtime produced from a workspace.

## 13. Implementing a worker from this document

Everything a worker needs is in sections 2, 3, 4, 6 and 7. The loop is the same in every language:

    for each line read from standard input, split on LF only:
        parse the line as JSON                      (failure: describe on standard error, continue)
        if it is not an object with a string "id":   describe on standard error, continue
        if v is not 1:                               reply error unsupported_version
        else if op is "hello":                       reply result {protocol: 1, worker, capabilities, provides}
        else if op is "decide", or op is absent and "event" is present:
                                                     reply {v: 1, id, state, action}
        else if op is "invoke":                      reply {v: 1, id, value}  or  {v: 1, id, error}
        else if op is "cancel":                      stop the work for that id; write nothing
        else if op is absent:                        reply error invalid_message
        else:                                        reply error unsupported_op
        write each reply as one line, then flush
    at end of input: exit

Read and write the pipe as bytes and decode and encode UTF-8 yourself (section 2.1). The runtime copies `LANG`
and `LC_ALL` to a worker only where it has them (section 9), so a worker may run without a locale, and a
language's default text encoding may then not be UTF-8 (Ruby, for one, reads standard input as US-ASCII).

**A controller worker** additionally:

1. computes its reply from `input`, `state` and `event` alone, and returns everything it must remember in
   `state` (section 6.6);
2. copies the request's `id` into the reply;
3. returns one of `model`, `tool`, `finish`, `fail`, and other actions only if it offered their capability in
   `hello` and the runtime's `hello` offered it too (section 3.3);
4. handles an `error` in any event, at least by returning `fail`;
5. replies with an error object, not with silence, when it cannot decide;
6. replies `not_found` with `data.controller` to a `decide` whose `controller` names a controller it does not
   provide; a worker that provides no controller replies the same to every `decide`.

A controller that implements only the base profile can be validated against `DecideRequestBase` and
`DecideReplyBase` and tested against the exchanges in [`fixtures/exchanges/`](fixtures/exchanges): send every
odd line, compare the reply with the following even line as JSON values.

**A tool worker** additionally:

1. declares each tool in its `hello` reply with `input_schema`, `effects` and `idempotent` (section 5.2), or,
   without a handshake, has the same declaration written in the run configuration;
2. answers `invoke` for `tool:<name>` with `value` (`null` if there is nothing to return) or with an error
   whose code section 4.4 passes through from a tool, or one of the protocol errors of section 2.7 and of
   point 5;
3. uses only the workspace in `handles` and stays within its `grants`, and fails a call without the handle or
   grant it needs with `tool_failed` and `data.missing` (section 7.6);
4. returns evidence as `{name, passed, summary?, data?}` and nothing else;
5. replies `unsupported_capability` to an `invoke` that names something it does not provide;
6. keeps standard output for protocol lines and writes diagnostics to standard error.

**A policy worker** (revision 1.4) additionally:

1. lists the worker capability `policies` in its `hello` reply only when the runtime's `hello` offered it, and
   then lists its policies under `provides.policies` (section 7.2);
2. answers `invoke` for `policy:<name>` with a `PolicyDecision` as `value` (section 7.8), within the request's
   `deadline_ms`; an error, or no answer in time, counts as `deny`.

**A worker that uses the extensions of revision 1.4** (phase 4) additionally:

1. lists the worker capability `provide` in its `hello` reply only when the runtime's `hello` offered it, and
   only then sends a controller's `capabilities`, a model's `features`, `provides.context_builders` and
   `provides.observers` (section 7.2);
2. answers `invoke` for `context:<name>` with a `ContextValue` and for `observer:<name>` with any value
   (section 7.9);
3. lists the worker capability `artifacts` only when the runtime offered it, and only then sends the requests
   `artifact` and `put_artifact`, while the request they name is in flight (section 7.10).

A worker that has passed these points and validates what it sends against the schemas interoperates with a
conforming runtime. No knowledge of the runtime's implementation, and no Reins package, is required.

**A remote worker** (section 11.6) runs the same handlers behind a different loop:

    POST /v1/workers/{worker}/hello with {protocol: {min: 1, max: 1}, worker, capabilities, provides}
    loop:
        POST /v1/workers/{worker}/lease with {wait_ms: 30000}
        204:                                         lease again (after Retry-After, if given)
        409 conflict, data.reason hello_required:    announce again, then lease again
        400, 401 or 404 (to hello or lease):         the configuration is wrong: report it and stop,
                                                     or retry after a growing delay
        500 with Retry-After:                        wait that long, then lease again
        other 500, or not a protocol answer:         wait (longer each time), then lease again
        200 {lease, expires_in_ms, request}:
            handle request as above, keeping any state per request by run and id (call IDs repeat
            across runs); renew the lease (POST …/leases/{lease}/renew) when half of expires_in_ms
            has passed; on 409 cancelled, 504 deadline_exceeded or 410 lease_expired, stop
            POST …/leases/{lease}/reply with the reply message
            200, or 410 lease_expired with data.reason answered:   done
            another protocol answer:                                 done; the reply was not taken (log it)
            not a protocol answer:                                   send the same reply again, until the
                                                                     lease would have expired

Every request carries `Authorization: Bearer <token>`, and `{worker}` and `{lease}` are percent-encoded. A
remote worker that serves policies announces without `provides.policies` first, listing `policies` in
`capabilities`, and announces again with its policies when the response lists `policies` (section 11.6); a
remote worker that uses the members of the worker capability `provide` does the same with them (revision 1.4).

## 14. Schemas, fixtures and validation

| Path | Content |
|---|---|
| [`schema/common.schema.json`](schema/common.schema.json) | identifiers, names, errors, usage, evidence, artifact and diff references, tool specification, workspace handle, budgets |
| [`schema/controller.schema.json`](schema/controller.schema.json) | decide request and reply, controller events, actions, and the base profile |
| [`schema/adapter.schema.json`](schema/adapter.schema.json) | worker `hello`, `invoke`, reply, delta, `cancel`, policy query and decision, the arguments and values of served context builders and observers, and the worker's artifact requests (revision 1.4) |
| [`schema/host.schema.json`](schema/host.schema.json) | every host operation with its params, result, request and reply; the two subscription notifications |
| [`schema/events.schema.json`](schema/events.schema.json) | every host-facing event type |
| [`schema/config.schema.json`](schema/config.schema.json) | the run configuration |
| [`schema/model.schema.json`](schema/model.schema.json) | the canonical chat request, output and delta, structured output and media blocks (revision 1.4) |
| [`fixtures/MANIFEST.json`](fixtures/MANIFEST.json) | what every fixture is and what is expected of it |
| [`openapi.yaml`](openapi.yaml) | the HTTP binding of section 11 as an OpenAPI 3.1.1 document |
| [`fixtures/http/`](fixtures/http) | HTTP request and response pairs for every operation of section 11 |
| [`fixtures/journal/`](fixtures/journal) | conversations with a script controller running `journal-echo`, and the journal's argument digests (section 6.8) |
| [`fixtures/vdiff/`](fixtures/vdiff) | verified diffs with the tree they apply to and the expected tree or error (section 5.6; MANIFEST member `vdiff`) |
| [`tools/validate.py`](tools/validate.py) | checks schemas, fixtures, manifest, `openapi.yaml`, the HTTP fixtures, the journal fixtures, the examples in this document and the sizes in the artifact fixtures, and plays every verified-diff fixture through an applier of its own (section 5.6) |
| [`tools/journal_fixtures.py`](tools/journal_fixtures.py) | writes `fixtures/journal/` (section 6.8.8); `--check` reports files that would change |

The schemas are JSON Schema draft 2020-12. Each has an `$id` under
`https://github.com/aryehlev/reins/protocol/v1/schema/` and refers to the others by relative `$ref`. The `$id`
values are identifiers, not download locations: a validator MUST be given the files and MUST NOT fetch
anything. Every top-level message and document has a named entry in `$defs`; the root of each schema file is
the union of the messages of its contract.

Fixtures are single JSON documents, one per file:

    fixtures/valid/<schema>/<definition>/<name>.json         MUST validate against that definition
    fixtures/invalid/<schema>/<definition>/<name>.json       MUST be rejected by that definition
    fixtures/invalid/<schema>/<definition>/<name>.reason.txt   one line: the single reason it is invalid
    fixtures/malformed/<name>.raw                            a line that MUST NOT be accepted as a message
    fixtures/malformed/<name>.reason.txt                     one line: why
    fixtures/exchanges/<controller>.jsonl                    request line, reply line, request line, …
    fixtures/journal/<name>.jsonl                            one decide request per line with its reply or error (section 6.8.8)
    fixtures/journal/args-digests.json                       actions and the digests a journal records for them (section 6.8.4)

Every invalid fixture differs from a valid message in exactly one deliberate way. Three fixtures are the
literal examples of the project plan, byte for byte followed by one line feed, and are pinned by digest in the
manifest: `valid/events/ApprovalRequested/plan-example.json`, `valid/controller/DecideRequest/plan-one-pass-0.json`
and `valid/controller/DecideReply/plan-one-pass-0.json`.

Where a valid fixture or an example of this document carries both `args` (an object) and `args_hash`, the
digest is that of the RFC 8785 canonical form of `args` (section 10.4), and `tools/validate.py` checks it, so a
binding can test its digest against the fixtures. Seven valid fixtures of revision 1.0 carry an illustrative
digest instead, and stay as they are because a valid fixture never changes (VERSIONING.md, section 4):
`valid/events/ApprovalRequested/fully-bound.json`, `valid/adapter/PolicyQuery/patch.json`,
`valid/adapter/PolicyQuery/command.json`, `valid/adapter/InvokeRequest/policy-query.json`, `valid/host/EventsReply/page.json`,
`valid/host/ResultReply/awaiting-approval.json` and `valid/host/EventNotification/durable-event.json`. Each has
a sibling named `<name>-hashed.json` that differs from it in the digest alone.

The sizes in an artifact fixture are those of its content: the answer to a put states the length (and the
digest) of what was put, and a chunk of a read holds `next - offset` bytes, with `eof` true exactly when `next`
is the artifact's `bytes` (sections 8.11 and 8.16); `tools/validate.py` checks both. Four chunks of revision 1.0 carry
illustrative sizes instead and stay as they are: `valid/host/ArtifactReply/middle-of-large-log.json`,
`unicode-chunk.json` and `whole-diff.json`, and `http/artifact/chunk.json`.

`MANIFEST.json` lets any language drive the fixtures without knowing the directory layout:

| Member | Content |
|---|---|
| `manifest` | the version of the manifest format, `1` |
| `protocol`, `schema_base`, `schemas` | the protocol version, the `$id` prefix, and the schema files by short name |
| `definitions` | every definition that has fixtures: its schema, name, kind (`message` or `type`) and fixture counts |
| `fixtures` | fixture path → `{schema, definition, expected}` with `expected` `valid` or `invalid`; invalid entries also carry `reason`; pinned entries carry `sha256` |
| `malformed` | path → `{reason}` |
| `exchanges` | path → `{schema, request, reply, controller, pairs}` |
| `http` | HTTP fixture path → `{operation, status, sha256}`; added in revision 1.3 |
| `journal` | journal fixture path → `{schema, script, pairs, sha256}` with `journal_limit` when the conversation needs a bound other than the default, and `{kind: "args-digests", sha256}` for the digest cases; added in revision 1.4 |

Paths in the manifest are relative to this directory. A binding or worker claims conformance to the message
shapes by passing every entry: accepting each `valid` fixture, rejecting each `invalid` fixture and each
malformed line.

**The HTTP binding.** `openapi.yaml` is an OpenAPI 3.1.1 document written in the JSON syntax of YAML: it is
valid YAML 1.2 and also valid JSON, so it can be read without a YAML library. It describes every operation of
sections 11.4 and 11.6 with its method, path, parameters, bodies and responses. Bodies refer to the definitions
of `schema/` by relative `$ref` (`schema/host.schema.json#/$defs/StartParams`); nothing is copied. Members
named `x-reins-…` carry what OpenAPI cannot express: `x-reins-operation` (the operation or step of section 11),
`x-reins-ops` (the pipe operations an HTTP operation carries), `x-reins-errors` (the codes an operation can
fail with), `x-reins-codes` (the codes of a response status) and, at the top level, `x-reins-status` (the
status table of section 11.1).

HTTP fixtures are JSON documents, one exchange per file:

    fixtures/http/<operation>/<name>.json

with the members `operation` (the operation or step, or `null` for a request that matches none),
`description`, `request` (`method`, `target` (path and query), `headers`, and at most one of `body`, the
parsed JSON body; `raw`, a body that is not a JSON object, as text; and `omitted`, a description of a body too
large to include, whose size is the `content-length` header) and `response` (`status`, `headers`, and either
`body` or, for an event stream, `stream`: a list of SSE messages `{id?, event?, data?, retry?, comment?}`
whose `data` is the parsed JSON). Header names are lower case; only the headers that matter to the exchange
are listed, and tokens are obviously fake. The manifest lists every HTTP
fixture with its SHA-256, which `tools/validate.py` checks, as it checks the bodies against the schemas the
operation refers to.

To check this directory itself:

    python3 protocol/tools/validate.py

The script needs Python 3.9 or later and the `jsonschema` package, version 4.18 or later. It works offline. It
checks, besides the schemas and fixtures: that `openapi.yaml` parses and that every `$ref` in it resolves; that
every operation of section 11 appears exactly once with the method and path of the tables there, with the same
parameters as its params definition; that every code of the registry has exactly one status in section 11.1
and in `x-reins-status`; and that every HTTP fixture matches its operation, its status and its schemas,
including a query parameter that is not an integer, such as the `run` of `artifact_read`, against the schema
`openapi.yaml` declares for it (revision 1.4).

## 15. Decisions recorded by this specification

The project plan and the architecture brief leave some details open. This specification settles them as
follows. Each is normative where it is stated above; the list is an index.

| Decision | Section |
|---|---|
| Identifiers are 1 to 200 printable ASCII characters. Names match `^[A-Za-z0-9_][A-Za-z0-9_.-]{0,127}$`. | 2.4 |
| A line is at most 16 MiB. A byte order mark, and an object with duplicate member names, are malformed. | 2.1 |
| Extension members (`x_…`) are allowed on the top-level object of a message, on event objects and on the top-level object of the run configuration, and nowhere else. `delta` is a free-form slot. | 2.5 |
| Strings are never normalized. Integers stay within ±(2^53 − 1). | 2.6 |
| A malformed line, or one without a readable `id`, cannot be answered and is a fault of the connection. There are no replies with a null `id`. | 2.7 |
| The order in which a receiver validates a message, and therefore which code a message with several faults gets. | 2.7 |
| `cancel` names the host operation when a host sends it and the notification when the runtime sends it. The notification carries the `id` of the request to stop. | 2.2 |
| Base capabilities are negotiated even when a peer does not list them. Unknown capability names are ignored. | 3.2 |
| `hello` is framed with the lowest version its sender speaks; the responder selects the highest common version. | 3.2 |
| Unknown or un-negotiated action type: `unsupported_action`. Un-negotiated member: `unsupported_capability`. Both are checked before schema validation. | 3.3 |
| `DecideRequestBase` and `DecideReplyBase` define the base profile as schemas. | 3.3 |
| `conflict` carries `data.reason` (`hello_required`, `hello_repeated`, `run_exists`, `run_final`, `run_owned`). | 4.3 |
| The codes an adapter may return are restricted; others are wrapped as `tool_failed` or `model_failed`. | 4.4 |
| Event payloads above 65 536 bytes are replaced by `args_ref` or `value_ref`. Hosts and workers create artifacts only with the capability `artifacts` (revision 1.4). | 5.4 |
| `finish` may omit `output`. An error reply from a controller fails the run. A reply with an unknown `id` rejects all decide requests in flight on that connection. | 6.4, 6.5 |
| `invoke` carries `effect` (stable across attempts) and, for models, `options` `{role, model?, options?}`. | 7.3, 7.7 |
| Two reference controllers, `one-pass` and `repair`, are defined so that recorded exchanges can test a controller in any language. | 6.7 |
| `verifier` adapters are not reachable over the wire; `context` and `observer` adapters are, from revision 1.4, when a host or a worker provides them with the capability `provide`. Workers provide controllers, tools and models, and, with the worker capability `policies`, policies (revision 1.4). | 7 |
| The shape of `ChatDelta`. A model adapter omits optional chat members that its provider does not accept. | 7.7 |
| A policy query and decision are defined for host and worker policies; failure to answer means `deny`. | 7.8 |
| `resolve`: an equal response to a resolved request is `already_resolved`; a different one is `request_not_pending` with `data.state` `resolved`. | 8.7 |
| `result` with `wait_ms` returns when the run leaves `running`. `end` is sent only when a run in a final state has been delivered completely. | 8.5, 8.10 |
| `artifact` reads byte ranges, never splits a UTF-8 sequence, and returns a text chunk that is not valid UTF-8 as `base64`. | 8.11 |
| The durable event log has no gaps. Hosts accept unknown event types (`AnyEvent`). | 8.13 |
| The members of every event type. | 8.14 |
| Configuration: `deadlines`; `workers.<name>.provides`; the baseline environment of a worker and `env` values that copy from the runtime's environment; `fallback` as an ordered list; `context` members; absent `policy` means deny. | 9 |
| A child that asks for a grant its parent lacks fails the `spawn`; child limits are capped by what the parent has left. | 10.11 |
| `resolve` and `signal` recover a stored run implicitly; reads and `cancel` do not. | 10.3 |
| A `checkpoint` action has no effect besides making `state` durable; restarting from it is the controller's job. | 10.3 |
| `model` actions are not subject to policy rules. The order of the permission check, the rule-matching algorithm and the glob syntax. | 10.4 |
| `path_args` names the paths of a call of a tool the runtime does not know; a call whose paths are not confined to its workspace fails with `validation_failed`. | 5.2, 10.4 |
| An approval that was allowed but whose binding no longer holds at execution time fails the action with `request_invalidated`. `args_hash` uses RFC 8785. | 10.4 |
| The runtime states the complete binding in `approval.requested`, although the schema keeps those members optional. | 10.4 |
| Signals are delivered with the next decide request and do not wake a waiting run. | 10.6 |
| `max_concurrency` queues children and never fails a run. `max_steps` is checked before each decide request. | 10.8 |
| Evidence is bound to the revision the call was given. Equal revision identifiers denote identical content within a run. | 10.9, 10.10 |
| Workspace kinds `local` and `disposable`; other kinds are prefixed `x_`. | 10.10 |
| The HTTP status mapping, the SSE mapping and the lease rules beyond the list of endpoints. | 11 |
| Principals and bearer tokens are runtime settings, never on the wire; which principal may host and which remote worker names it may serve. | 11.2 |
| The order in which an HTTP request is examined; percent-encoding of path parameters; query syntax; an empty `POST` body means `{}`; media types; what a non-protocol answer means. | 11.3 |
| A path parameter made only of dots is percent-encoded completely, and a server never removes dot segments. | 11.3 |
| Host-served extensions do not exist over HTTP; HTTP hosts use remote workers, worker policies and static policies with `defer`. Every host capability is in effect over HTTP. | 11.4, 3.3 |
| SSE: selection by `Accept`, `Last-Event-ID` before `after`, heartbeats every 15 s, no `end` message, slow readers are disconnected and resume from the log. | 11.5 |
| Remote workers: `workers` entries of kind `remote` (host capability `remote_workers`); announcements live in memory, the latest wins; leasing is writing; lease states and the order of checks; duplicate and late replies; expiry, cancellation and restarts. | 9, 11.6 |
| Call IDs are unique within a run only; a leased `invoke` carries the call ID, the host connection's `invoke` an `id` of its own; how a remote worker treats every answer it can receive. | 7.3, 8.12, 11.6 |
| Limits of the HTTP endpoint and `Retry-After` instead of a rate-limit code. | 11.7 |
| Schema `$id`s are under `https://github.com/aryehlev/reins/protocol/v1/schema/`; they are identifiers and are never fetched. | 14 |
| `fixtures/malformed/` for lines that no schema can describe, and the format of `fixtures/MANIFEST.json`. | 14 |
| Capability kind *worker*: negotiated with workers only, never part of a run's set (revision 1.4). | 3.3 |
| `data.limit` is a number for every code but `budget_exceeded`; `data.bound` names the bound by its settings path or `Budget` member; `data.size` is the measured value (revision 1.4). | 4.3 |
| Results are bounded where their parts enter (evidence, `DiffRef.files`, the whole result), and `events` pages are cut by size, instead of adding references such as `output_ref`; a host applies `diffs`, never a diff in `output` (revision 1.4). | 5.3, 5.4, 8.4, 8.10 |
| `deadline_ms` of a decide request is the time left; a request sent again differs from the first only in it (revision 1.4). | 6.1, 6.5, 10.3 |
| Script controllers keep a journal in `state`: its layout, the `args` digest, replay from the start, emits of the last step only, `data.reason` values, a bound on the RFC 8785 length of the state, and the reference script `journal-echo` (revision 1.4). | 6.8 |
| A policy query waits only as long as the run can, and is cancelled when the runtime stops waiting (revision 1.4). | 7.8 |
| An in-call `unknown_outcome` is reconciled at once and `not_applied` does not execute again; exactly-once execution can be audited from the event log alone (revision 1.4). | 10.3 |
| With the worker capability `durable_leases`, a lease of a call of a tool that is not idempotent survives a restart of the runtime, and its reply decides the reconciliation (revision 1.4). | 11.6 |
| Free-form values have a floor of 100 levels of nesting (`state` 112), messages add at most 16, and a deeper value is refused where it enters; an adapter's error whose `data` is too deep keeps the adapter's failure code, and a `delta` too deep may be dropped (revision 1.4). | 2.5, 4.3, 12 |
| A verified diff states the digest and mode of every path before and after; binary literals are zlib streams of stored blocks only; an applier checks everything before it writes anything, applies hunks at their exact positions, and refuses paths and links that leave the root or touch `.git` or a name NTFS or HFS+ reads as `.git`; an applier may refuse for limits of its own or of its platform with reasons of its own (revision 1.4). | 5.6 |
| Within one store, equal content SHOULD get equal revision identifiers in every run; a tool may accept another run's revision only from a workspace with the same `root` (revision 1.4). | 10.10 |
| A linked tool may discard a fork, never the default workspace; a `tool` action that names a discarded workspace is `not_found`, and a `finish` whose candidate is one is rejected by the verification gate (revision 1.4). | 10.9, 10.10 |
| A runtime may reclaim a final run's workspaces and remove final runs after documented retention periods; a removed run is `not_found` (revision 1.4). | 10.3 |
| A lease whose owner is proven ended may be taken over at once; `run_owned` carries `retry_after_ms` (revision 1.4). | 4.3, 8.9, 10.3 |
| An HTTP run records its principal; the settings may restrict a principal to its own runs (others are `not_found`) and to listed remote workers (revision 1.4). | 11.2 |
| Where runs are kept is a setting of the runtime process, not part of a run (revision 1.4). | 8.3, 9 |
| Policies served by workers: worker capability `policies`, host capability `worker_policies`, `{"kind": "worker"}` policies; a worker announces the members a worker capability permits only after the response lists it, and an announcement that negotiates the capability without them keeps those in effect (revision 1.4). | 3.3, 7.2, 7.8, 9, 11.6 |
| Child runs: validation in a fixed order, with its reasons and paths; every child created at once and admitted under `max_concurrency`, a child waiting for the host keeping its slot; the parent's budget reserved for its children, with shares for unnamed limits; join results, their order and bounds; the children of a run cancelled whenever it ends (revision 1.4). | 6.2, 6.4, 10.8, 10.11 |
| Revision identifiers are comparable across a run and its descendants; joined evidence keeps the child's binding (revision 1.4). | 10.9, 10.10 |
| Script controllers journal `spawn` and `join` like the other actions; `journal-echo` has steps for them and for the input loop of MCP tools (revision 1.4). | 6.8 |
| The isolation levels are defined by what the runtime guarantees; process workers run contained at the highest level their tools declare; the levels that hosts and remote workers claim may be refused; `isolation_unavailable` says why a level is not provided; `sandbox` is not provided on Windows or macOS, and `process` on Windows uses job objects (revision 1.4). | 4.3, 5.2, 10.12, 12 |
| What a parent has left for its children: its limit less what counts as used, and for `max_steps` less two steps it keeps; named values are capped in the order of the specifications, the others get equal shares of the rest; a `max_cost_usd` capped to 0 or a share of 0 refuses the `spawn` (revision 1.4). | 10.8 |
| While a parent waits for a decision nothing of its children is recorded; a child's first activation appends no `run.resumed`; a pending request of a child whose parent ended is invalidated; the children's evidence is bounded at `join` like a tool's (revision 1.4). | 10.11 |
| A final state recorded by a process that does not hold the run ends its lease; an approval's binding is verified before the first start of the call only (revision 1.4). | 10.3, 10.4 |
| `grants: []` names no grant, an absent `grants` the parent's; a reader of a `spawn` or `join` entry treats nested `null` members as absent; an input request of a kind the client did not declare fails with `undeclared_input` (revision 1.4). | 6.4, 6.8.3, 6.8.8 |
| `process` ends the descendants that stay in the call's process group; a descendant that leaves it is ended at `sandbox` (and on Windows by the job); *no network* does not cover Unix-domain sockets on readable paths (revision 1.4). | 10.12 |
| A decide request carries `run_info` (capability `run_info`): the run's tools, its roles' chat features, `verify`, `grants` and the controller's `options`, in every request, without credentials and bounded; it is an input like `input`, not journaled, and is rebuilt when a run is activated again (revision 1.4). | 6.1, 6.8, 10.3 |
| A controller served by a host or a worker may declare its own capabilities once the runtime listed `provide`; its runs are governed by the base set plus its declaration intersected with the runtime's list, which may be wider than the connection's set (revision 1.4). | 3.2, 7.2, 8.15, 11.6 |
| A host changes what it serves with `provide`, on the pipe only; validation is all or nothing, active runs keep what they resolved, and a withdrawn item is missing for them from then on (revision 1.4). | 8.15 |
| No verifier is invoked on the wire: a verifier is a tool that returns evidence, which the runtime binds to the candidate revision and gates `finish` on; a runtime-invoked verifier would give `finish` effects and bypass the policy and approvals (revision 1.4). | 7, 10.9 |
| No store is served over the wire: recovery must reach the store without the peer that would serve it, every commit is a compare-and-swap the runtime cannot verify a peer performs, and a served store would see every payload unredacted (revision 1.4). | 10.3 |
| A served observer's scope has no configuration member: a host's observer sees the runs the host serves under the origin rule, a worker's the runs that name the worker; delivery is redacted, best effort and at most once, and `events` is the complete record (revision 1.4). | 7.9 |
| A served context builder reads the default workspace only, with at most `fs.read`; its value is checked before the model call and recorded in `context.assembled` (revision 1.4). | 7.9, 10.13 |
| Artifacts by reference: a peer reads an artifact only when its reference appears in the request in flight or the same call created it; it creates `json`, `text`, `log` and `binary`, never `diff`; the reply to a put follows the durable write; the bounds are per call and per run and activation (revision 1.4). | 7.10, 8.16, 11.6 |
| Structured output is a member of the chat request (`structured`), not combined with `tools`; chat features (`structured`, `image`, `document`) are declared by providers and checked for the role before the call; artifact sources of media are resolved by the runtime, so providers see base64 only (revision 1.4). | 7.7 |
