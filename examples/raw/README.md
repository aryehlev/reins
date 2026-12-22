# Raw integrations: Ruby workers and a shell host, from the specification alone

This directory is the exit test of weeks 9 to 12: **a language with no Reins binding implements a controller and
a tool from the specification alone.** Ruby has no binding. The workers here were written by reading only
[`protocol/`](../../protocol) (README, VERSIONING, schemas, fixtures, `openapi.yaml`), the
[runtime README](../../runtime/README.md) and [reference](../../docs/reference/runtime.md) (to start `reins-runtime`), and `reins-runtime --help`. No code of
`bindings/`, `core/`, `runtime/src`, `adapters/`, `coding/`, `conformance/` or the other examples was read or
copied. Where the specification was not enough, the choice made is listed under [Findings](#findings).

| File | What it is |
|---|---|
| [`ruby/wire.rb`](ruby/wire.rb) | Both transports of a worker: the JSON Lines pipe (sections 2, 3, 7) and the remote-worker lease loop over HTTP (sections 11.6, 13). Framing, the checks of section 2.7, `hello` and negotiation, concurrent requests, `cancel`, deadlines, stream items, renewals. |
| [`ruby/controller.rb`](ruby/controller.rb) | The controller `ruby.repair` (section 6): read a file, ask a model for a fix, write it, run a test, try again with the failure, finish or fail. All of its memory is in `state`. |
| [`ruby/tool.rb`](ruby/tool.rb) | The tools `file.read`, `file.write` and `ruby.test`, each with `input_schema`, `output_schema`, `effects` and a truthful `idempotent`. They act only inside the workspace handle of the call and within its grants, refuse paths that leave the root (also through symbolic links), and `ruby.test` returns evidence `tests`. |
| [`ruby/model.rb`](ruby/model.rb) | The model `ruby-scripted`: canonical chat shapes (section 7.7), streamed `ChatDelta`s, answers from a script file. Needed because the runtime has no offline model a spec-only implementer can configure (finding F1). |
| [`sh/host.sh`](sh/host.sh) | A host in POSIX `sh` with `curl` and `jq`: starts a run over HTTP, follows its events with long polls, answers approval requests, fetches the result and the diff artifacts. Its exit status is the run's outcome. |
| [`test_raw.py`](test_raw.py) | The test (pytest, standard library only). |
| [`test_raw_http_faults.py`](test_raw_http_faults.py) | The Ruby remote worker and `host.sh` against a hostile HTTP server written on raw sockets (pytest, standard library only). |
| [`raw_schema.py`](raw_schema.py) | The JSON Schema (draft 2020-12) subset validator the test uses, and strict JSON reading (duplicate members, framing, integers beyond 2^53 − 1). |
| [`pipe_tap.py`](pipe_tap.py) | Sits between the runtime and a process worker and records every line in both directions, byte for byte. |

Ruby 3.3 standard library only: `json`, `net/http`, `uri` (with `socket` underneath), `digest`, `rbconfig`.

## Running the test

    cd examples && python3 -m pytest raw -q

Needs `ruby` (3.x; tested with 3.3.6), `curl` (tested with 8.5), `jq` (1.6 or later; tested with 1.7) and
`base64` for `host.sh`, and Python 3.9 or later. The test skips when `ruby` or `curl` is missing; without `jq`
the HTTP test fails, since `host.sh` cannot run. The runtime is `$REINS_RUNTIME`, else
`target/debug/reins-runtime`; when that is missing the test runs `cargo build --bin reins-runtime` first. It
needs no network beyond loopback and no credentials; the model is a script, so every run is the same.

What it does:

1. **The validator.** `raw_schema.py` is checked against every fixture of `protocol/fixtures/MANIFEST.json`
   (each valid fixture must pass, each invalid one fail, the counts must match the manifest) and every
   `malformed/*.raw` line must be rejected. Everything below rests on it.
2. **Each worker alone on its pipe.** The tool worker gets good calls, then hostile ones: `..`, absolute paths,
   NUL, a symbolic link to a file outside the workspace (read and write), missing grants, no workspace handle, a
   stale base digest, a repeated write, a test that outlives its deadline, a `cancel` in the middle of a test
   (no reply, process group gone), `v: 2`, an unknown `op`, a message without `op`, an integer beyond 2^53 − 1,
   a capability it does not provide, a `decide`, and lines that are not JSON, carry a BOM, repeat a member or
   are not UTF-8. The controller and model workers get a conversation, a denial, bad input, an unknown
   controller and a script that has run out; the model worker also gets a `cancel` in the middle of a slow
   stream (its deltas stop, the call is never answered, and it serves the next call). Every reply is checked against the schemas, tool values against
   the `output_schema` the tool declared.
3. **A run over stdio.** `reins-runtime` starts the three Ruby workers as process workers (through
   `pipe_tap.py`); a JSON Lines host written in the test (`StdioHost`) says `hello`, starts the run, subscribes,
   allows both approval requests, reads the result and reads the diff artifact in chunks of 1, 7, 61 and
   1048576 bytes (the fix contains multi-byte characters). The run must complete after two attempts, with the
   evidence bound to the candidate revision and the project directory untouched (a disposable workspace).
   Then a run whose write is denied (it fails `blocked` with the denial as cause), and one whose file is too
   large (the tool's `x_file_too_large` reaches the controller unchanged, section 4.4). Every line the runtime
   sends the host is checked against `host.schema.json` (events against `Event`); every line in the pipe logs is
   checked for framing and against the worker schemas, requests are paired with replies, and nothing is left
   unanswered.
4. **The same over HTTP.** `reins-runtime` serves HTTP only, with a host principal and a worker principal whose
   tokens are random strings the test writes to mode-0600 files. The Ruby workers run as remote workers, and
   `host.sh` is the host; both talk to the runtime through a recording reverse proxy. `http.lease_ms` is 2000
   and the model's first answer takes 2.5 s, so the model worker must renew its lease. The allowed run must
   complete (exit 0) with the diff fetched in 7-byte chunks matching the descriptor's digest; running `host.sh`
   again with the same run ID must report the same result (start answers `run_exists`); the denied run must
   exit 1. Every recorded request and answer is checked against the bodies sections 11.4 and 11.6 name
   (`WorkerAnnouncement`, `LeaseParams`, `Lease`, `InvokeDelta`, `LeaseRenewal`, `DecideReply`, `InvokeReply`,
   `ErrorReply`, `StartParams`, `EventsResult`, `ResolveBody`, `ResultResult`, `ArtifactResult`, `ErrorBody`, ...),
   and the leased requests and their replies go through the same pairing as on the pipe. While `host.sh` runs,
   a watcher reads every process's command line (and environment) and must never find a token; afterwards no
   token may appear in any body, path, log, event file or output.
5. **`host.sh` alone**: a token on the command line is refused, a missing or short token is a usage error, and
   a runtime that cannot be reached is exit status 4.
6. **A hostile server** (`test_raw_http_faults.py`, no runtime needed). The Ruby worker gets answers that break
   off, are not JSON, come gzip-compressed unasked, are 64 MiB long with and without a length, a `500` with
   `Retry-After` (to its announcement and to a lease), a `Retry-After` of years, a redirect to another port and
   a `401` that quotes its token; it must keep serving (or exit 3 on the 401), read no more than 16 MiB of an
   answer, wait out each `Retry-After`, never contact the other port and never print the token. Leases then
   come with a slow handler (renewed at half-life), a renewal answered `410`, renewals that trickle and never
   end until the lease runs out, a handler that never returns and is cancelled, Unicode arguments and a reply
   of 18 MiB: the ended leases get no reply, the lease slot is free again afterwards, the Unicode comes back
   unchanged and the oversized reply becomes an `internal` error. Renewals answered with an `expires_in_ms` of 1
   come at most ten times a second. `host.sh` gets a retryable `500` with
   `Retry-After`, a body that breaks off, a page whose `Retry-After` is followed by an approval, pages that skip
   or repeat a durable event, a `Retry-After` of years, 64 MiB bodies, a redirect (also with a `~/.curlrc` that
   says `location-trusted`) and a `401` that quotes its token.

## Running the pieces by hand

Over stdio, the run configuration names the workers as processes:

```json
"workers": {
  "ruby-controller": {"command": ["ruby", "/abs/path/examples/raw/ruby/controller.rb", "--stdio"]},
  "ruby-tools": {"command": ["ruby", "/abs/path/examples/raw/ruby/tool.rb", "--stdio"]},
  "ruby-model": {"command": ["ruby", "/abs/path/examples/raw/ruby/model.rb", "--script", "/abs/turns.json", "--stdio"]}
},
"controller": {"kind": "worker", "name": "ruby.repair", "worker": "ruby-controller"},
"models": {"coder": {"provider": "ruby-scripted"}},
"tools": ["file.read", "file.write", "ruby.test"]
```

Over HTTP, the settings list the principals (`http.principals`, [runtime reference](../../docs/reference/runtime.md#http)), the run configuration names
the same three workers as `{"kind": "remote"}`, and the workers and the host are started separately:

    reins-runtime --settings settings.json --log &
    ruby ruby/tool.rb --http http://127.0.0.1:8411 --worker ruby-tools --token-file worker.token &
    ruby ruby/controller.rb --http http://127.0.0.1:8411 --worker ruby-controller --token-file worker.token &
    ruby ruby/model.rb --script turns.json --http http://127.0.0.1:8411 --worker ruby-model --token-file worker.token &
    REINS_TOKEN_FILE=host.token sh sh/host.sh --url http://127.0.0.1:8411 --start start.json --run fix-1 \
        --decision allow --events-out events.jsonl --diff-out fix.diff

`start.json` is a `StartParams` without `run` (or with it; `--run` replaces it). `turns.json` is
`{"turns": [{"text": "...", "delay_ms": 0}, ...]}`; answer n of a conversation is turn n, where n is the number of
assistant messages in the request. The remote workers stop on SIGTERM or SIGINT after answering the requests they
hold; a lease poll that is still waiting is abandoned and its lease, if granted after all, expires (section 11.6).

`host.sh` options: `--decision allow|deny` answers every approval request; `--wait-ms N` is the long-poll wait
(at most 60000); `--chunk-bytes N` the artifact read size; `--attempts N` how often an exchange is tried after
transport failures. Standard output is the result as one JSON line, standard error the progress. **Exit status:
0 completed, 1 failed, 3 cancelled, 2 usage or token error, 4 HTTP or protocol failure.**

### Tokens

* `host.sh` reads the token from the file named by `REINS_TOKEN_FILE`, or from `REINS_TOKEN`; `--token` is
  refused. It hands the token to curl on curl's standard input (`--config -`, a here-document written by the
  shell itself), so neither the token nor the `Authorization` header is ever an argument of any process, and
  it unsets `REINS_TOKEN` before it runs anything, so curl and jq do not inherit it. The test checks both. One
  limit remains: a variable that was in a process's initial environment stays readable in
  `/proc/<pid>/environ` of that shell (and of subshells forked from it) to the same user and root, whatever the
  shell does later. Prefer `REINS_TOKEN_FILE`.
* The Ruby workers read the token from `--token-file`, or from `REINS_WORKER_TOKEN` (deleted from the
  environment once read, with the same `/proc` caveat). The file path, not the token, is on the command line.
* Both check that the token is a `b64token` of 32 to 1024 characters before sending it (section 11.2), never
  print it, and never put it anywhere but the `Authorization` header. Where a server quotes it back (an error
  message that repeats the header), both print `[token]` in its place.
* Neither follows a redirect: the token goes with every request. `host.sh` runs curl with `-q`, so that no
  curl configuration file can turn on `--location` or `--location-trusted`.

### Why jq

`host.sh` must read members out of arbitrary JSON (event types, request IDs, cursors, error codes nested in
`error.data`, artifact content with escapes) and build JSON bodies from values it did not write. Doing that
with `sed` or `awk` is wrong on legal input: escaped quotes inside strings, member order, the same member name
at several depths, `\u` escapes. A host that misreads an approval request is worse than one that needs `jq`,
which is small, ubiquitous and does exactly this. jq's `@uri` is also the percent-encoding section 11.3 asks
for (it keeps exactly `A-Z a-z 0-9 - _ . ~`). Everything else is POSIX `sh`, `curl`, `mktemp`, `sed`, `grep`,
`cat`, `date` and `base64` (for artifact chunks that come back as base64).

## What the Ruby workers do about the specification's rules

* **Framing and validation (sections 2.1, 2.6, 2.7).** Lines are split on LF only and read as bytes (16 MiB
  limit, longer lines discarded); invalid UTF-8, a BOM, a non-object, a duplicate member, an integer beyond
  ±(2^53 − 1), a non-finite number: malformed or `invalid_message`, in the order of section 2.7. A line
  without a readable `id` is logged on standard error and dropped; the worker keeps serving. Ruby's JSON parser
  rejects an unpaired surrogate escape, so such a line is treated as malformed, which section 2.6 allows a
  worker to do.
* **Concurrency and cancellation (sections 7.1, 7.5).** Each request runs on its own thread (at most 32 at
  once on the pipe; `--parallel N` concurrent leases over HTTP). `cancel`, a renewal answered with `cancelled`
  or `deadline_exceeded`, and an expired lease all stop the work; a cancelled request is never answered.
  `ruby.test` kills the test's process group and stops early enough to answer before the call's deadline.
* **Remote loop (section 13).** Announce, lease with `wait_ms` 30000, honour `Retry-After` on 204 and 500, announce
  again on `conflict`/`hello_required`, renew at half-life (at most every 0.1 s, whatever `expires_in_ms` the
  answer says), send the reply again only on transport failures, treat `410 answered` as done. A 4xx answer to the
  announcement, or a 400, 401 or 404 to a lease, is a configuration error: the worker exits with status 3 (finding
  F5). Each exchange has a limit for all of it (connecting, sending, the whole answer: 60 s for a lease poll, half
  the lease, at least 1 s, for a renewal) and reads at most 16 MiB of an answer, asking for no compression;
  anything else that goes wrong is a transport failure. The handler runs on a thread of its own: when the lease
  ends (`cancelled`, `deadline_exceeded`, `410`, or no renewal before it expired) the lease slot is free at once,
  even if the handler never returns, and nothing is sent for it. A reply larger than a message may be becomes an
  `internal` error reply, on the pipe as over HTTP.
* **`host.sh` against a server that misbehaves.** At most 16 MiB a body and `--max-time` an exchange; a `500`
  marked `retryable` is sent again after its `Retry-After` (every operation `host.sh` repeats is safe to
  repeat); a `Retry-After` longer than 600 s ends the script with status 4 instead of leaving it asleep; the
  `Retry-After` of an events page is kept apart from the headers of the resolve calls that follow it; a page of
  events that does not continue exactly after the cursor (a skipped or repeated `seq`, a `next` that jumps,
  sections 8.4 and 8.13) is status 4.
* **Tools (sections 5.2, 7.6, 10.10).** Each tool names its path argument with `"path_args": ["/path"]`, so
  the run's policy can select `file.write` by path and its approval requests carry the path. A call without a
  workspace handle, or whose handle lacks a grant, fails with `tool_failed` and `data.missing`. Paths are
  workspace-relative; the real path must stay under the real root. `file.write` takes `base_sha256` (the digest the change is based on, `null` for a new file): equal to the
  new content is `changed: false`, neither base nor new content is `stale_revision`, so repeating the call is
  harmless and `idempotent: true` is true. Writes go to a temporary file (`O_EXCL|O_NOFOLLOW`), are fsynced and
  renamed into place. `ruby.test` runs `ruby --disable-gems ./PATH` with an environment of `PATH`, `LANG` and
  `HOME` only, the workspace as working directory, a 64 KiB output cap, and streams its output as deltas that
  never split a code point.

## Findings

Places where the specification was not enough to write these programs, or where it says less than a raw
implementer needs. For each: the section, the problem, what was assumed here, and proposed wording.

**All nine findings and the runtime defect D1 are resolved** in protocol revision 1.3
([VERSIONING.md](../../protocol/VERSIONING.md), change log) and in the runtime. The entries below are the record
of what this attempt found; this table says where each one went.

| Finding | Resolution | Tested by |
|---|---|---|
| F1 | Section 9: which providers are built in is implementation-defined, `scripted` is a name of the reader's choosing, and a model worker is enough for a deterministic test. The replay file format is in the [runtime reference](../../docs/reference/runtime.md#replay-files) (`models.replay`). | `test_raw.py` (the Ruby model worker) |
| F2 | New optional `ToolSpec` member `path_args` (section 5.2); the runtime reads P from it, `paths` rules match, approvals carry `paths`, and paths that leave the workspace fail with `validation_failed`. The Ruby tools declare `"path_args": ["/path"]`, and the run's `file.write` rule is a `paths` rule. | `test_raw.py::test_stdio_run_with_ruby_workers` and the HTTP run (approvals carry `["greet.rb"]`); `runtime/tests/remote_workers.rs::path_args_give_a_remote_tool_the_paths_policy_and_approvals_are_bound_to`; one test per binding |
| F3 | Section 13, controller worker point 6, and `controller` in the `not_found` row of section 4.3. | `bindings/go/handlers_test.go::TestServedHandlersThatMisbehave`, `bindings/python/tests/test_worker.py`, `bindings/typescript/test/served.test.ts` ("every request that is not cancelled gets exactly one valid reply") |
| F4 | Section 4.4 (model adapters may use `x_` codes), section 13 tool worker point 2, and section 7.6 obligation 3: `tool_failed` with `data.missing`. The Ruby tools now answer `tool_failed` with `data.missing` `["fs.write"]` or `["workspace"]`. | `test_raw.py` (the tool worker alone) |
| F5 | Section 11.6, "Answers to a worker", and the remote loop of section 13. The bindings already behaved so. | `bindings/{go/http_test.go,python/tests/test_http.py,typescript/test/http.test.ts}`: an announcement refused with `not_permitted` is reported, a `500` with `Retry-After` is retried after it |
| F6 | Sections 7.3, 8.12 and 11.6 and `CallId`: a leased `invoke` carries the call ID; leases keep runs apart. | see D1 |
| F7 | Section 7.4: the deltas of a model call whose `args` are a `ChatRequest` must be `ChatDelta`s; the runtime drops one that is not and logs it. | `runtime/tests/remote_workers.rs::the_deltas_of_a_canonical_model_call_are_chat_deltas_and_others_are_free` |
| F8 | Section 13: read the pipe as bytes and decode UTF-8 yourself; the runtime copies `LANG` and `LC_ALL` only where it has them. | `ruby/wire.rb` does so |
| F9 | Section 8.7: a host that re-reads events skips requests that are no longer pending, or answers them and treats `already_resolved` and `request_not_pending` as done. | `test_raw.py` (`host.sh` run twice) |
| D1 | The runtime leases an `invoke` with the bare call ID; the bindings' remote-worker transports route by lease and give their handlers the call ID. | `runtime/tests/remote_workers.rs::a_leased_invoke_carries_the_call_id_of_the_events_and_its_lease_keeps_runs_apart`; `TestHTTPLeasesOfTwoRunsWithTheSameCallIDStayApart` (Go), `test_leases_of_two_runs_with_the_same_call_id_stay_apart` (Python), "the leases of two runs with the same call ID stay apart" (TypeScript) |

**F1. No offline model a spec-only implementer can configure** (sections 7.7, 9; examples at section 9 and in
`fixtures/valid/config/RunConfig/*`, `fixtures/http/start/*`).
The examples bind roles to `"provider": "scripted"`, which reins-runtime does not have. Its built-in providers
are `anthropic`, `openai` and the `models.replay` providers, whose file format is defined only by Rust code
(`reins_models::RecordingProvider`, [runtime reference](../../docs/reference/runtime.md#replay-files)). A deterministic test written from the documents therefore
needs its own model worker. *Assumed:* `ruby/model.rb`. *Proposed wording* (section 9, after the model binding
table): "A provider is a model a worker provides (`provides.models`), a model the host provides, or one the
runtime has built in; which are built in is implementation-defined. The examples use `scripted` as the name of
a provider of the reader's choosing. A deterministic test needs no built-in provider: a worker that provides a
model answering from a script is enough (section 13)." And in the runtime README, `models.replay`: document the
JSON Lines format of a replay file (one object per recorded call: the request key and the `ChatOutput`).

**F2. A worker tool cannot tell the runtime which paths a call touches** (sections 5.2, 10.4 static policy,
approval requests). The static policy matches `paths` rules against "the workspace-relative paths the call
touches, when the tool can tell", and approval requests carry `paths` "when the tool can tell them", but a
`ToolSpec` has no member through which a tool can tell, and policy is evaluated before the `invoke`. So a `paths`
rule never matches a worker tool, and `approval.requested` for `file.write` here carries no `paths` (observed).
*Assumed:* rules for these tools select by `tool` and `effect` only. *Proposed wording* (ToolSpec, new optional
member): "`path_args`: array of JSON Pointers into `args`. Each points to a string, or an array of strings,
holding a workspace-relative path the call touches. P (section 10.4) is the set of those strings. A tool without
`path_args` cannot tell P: rules with `paths` do not match it, and its approval requests carry no `paths`."

**F3. What a worker answers to a `decide` for a controller it does not provide** (sections 6.1 `controller`,
7.2 `provides.controllers`, 13). Section 13 gives `unsupported_capability` for an `invoke` that names something
the worker does not provide, but nothing for a `decide` whose `controller` names an unknown controller, nor for
a `decide` sent to a worker that provides no controller. *Assumed:* `not_found`, `data.controller` the name.
*Proposed wording* (section 13, controller worker): "replies `not_found` with `data.controller` to a `decide`
whose `controller` names a controller it does not provide (or `unsupported_capability`, if the registry prefers
one code for both requests); a worker that provides no controller replies the same to every `decide`." And add
`controller` to the `not_found` row of section 4.3.

**F4. Error codes a worker may use** (sections 4.4, 7.6, 13).
(a) Section 4.4 says only controllers (in `fail`) and tools (in error replies) may use `x_` codes, and the next
paragraph passes `x_` codes through from model adapters. (b) Section 13, tool worker point 2, limits the
codes to "those in section 4.4", which leaves out the protocol errors the same list requires (point 5,
`unsupported_capability`) and those of section 2.7. (c) There is no code for a call whose handle lacks a grant
the tool needs, or that has no workspace handle: `denied` is the runtime's and would be delivered as
`tool_failed`. *Assumed:* `x_grant_missing` (`data.missing`) and `x_no_workspace`. *Proposed wording:* 4.4: "A
controller in a `fail` action, and a tool or model adapter in an error reply, MAY use a code of its own." 13,
point 2: "...or with an error whose code section 4.4 passes through from a tool, or one of the protocol errors
of section 2.7 and of point 5." 7.6, obligation 3, add: "A call whose handle lacks a grant the tool needs, or
that has no workspace handle when the tool needs one, fails with `tool_failed` and `data.missing` the missing
classes or handle; the runtime's grants check (section 10.4) normally prevents such a call."

**F5. Remote-worker answers the loop of section 13 does not cover** (sections 11.6, 11.7, 13). The loop covers
204, `hello_required`, 200, and for the reply 200, `410 answered` and transport failures. It does not say what a
worker does with a 400, 401 or 404 to its announcement or lease (wrong token, a name the principal may not
serve, a malformed name: retrying cannot help), with `500 internal` and `Retry-After` (section 11.7
`too_many_requests`), or with the other protocol answers to a reply (`409 cancelled`, `504`, `410 expired`, `400
invalid_message`). *Assumed:* 400, 401 and 404 to announce or lease stop the worker with an error; other
statuses back off, honouring `Retry-After`; any protocol answer to a reply other than 200 and `410 answered` is
final and logged. *Proposed wording* (section 13, loop): "400, 401 or 404 to announce or lease: stop and
report, the configuration is wrong. 500 with `Retry-After`: wait that long and lease again. To a reply, any other
protocol answer: done; the reply was not taken (log it)."

**F6. Call IDs of leased invokes** (sections 7.3, 11.6; `CallId` in `common.schema.json`). `CallId` is "the `id`
of the `invoke` request", and events and evidence carry it as `call`. Call IDs need only be unique within a run,
but one remote worker name's queue holds requests of every run, so two leased invokes of different runs can
carry the same `id`. The specification does not say whether a lease may change the `id`; reins-runtime does
(defect D1). *Proposed wording* (section 11.6, lease): "The `id` of a leased `invoke` is its call ID, as on a
pipe. Call IDs are unique within a run only; a worker that keeps state per request keys it by `run` and `id`
(or by the lease)." If prefixed IDs are wanted instead, `CallId` must say that the `call` of events is the
invoke `id` without its `<run>/` prefix.

**F7. Model deltas are not checked** (sections 7.4, 7.7, 8.13). Section 7.4 says model adapters with canonical
shapes "send ChatDelta", and `model.delta` carries the delta "as the adapter sent it". reins-runtime forwards a
delta of such a worker that is not a `ChatDelta` (one with an extra member was accepted with 200 and became a
`model.delta` event; found by a mutation of `model.rb` that the test's validator caught). A host therefore cannot
rely on `model.delta.delta` having the `ChatDelta` shape. *Proposed wording* (section 7.4): "The runtime
validates the deltas of a model adapter with canonical shapes against `ChatDelta` and drops one that fails,
logging it; a host treats `delta` as untrusted in any case." (The runtime does validate tool values against
`output_schema` and controller `emit` items: the corresponding mutations failed the run, as they should.)

**F8. Text encoding of a worker's pipe** (sections 2.1, 7.1, 13). A worker gets exactly the environment its
configuration describes, so it usually has no locale. Ruby then reads standard input as US-ASCII and the first
UTF-8 line is mangled; other languages have the same trap. *Assumed:* the workers read and write the pipe as
bytes and decode UTF-8 themselves. *Proposed wording* (section 13, every worker): "reads and writes the pipe as
bytes and decodes UTF-8 itself (section 2.1): the runtime sets no locale, so the language's default text
encoding may not be UTF-8."

**F9. A host that follows a run from the start re-answers resolved approvals** (sections 8.4, 8.7, 10.3).
`host.sh` started again for the same run (start answers `run_exists`) reads events from 0 and sees
`approval.requested` for requests resolved long ago; it answers them again and accepts `already_resolved` and
`request_not_pending`, which section 10.3 makes safe. Nothing tells a host this is the intended behaviour.
*Proposed wording* (section 8.7): "A host that reads events from an earlier cursor meets `approval.requested`
events of requests that are no longer pending. It may skip one that a later `approval.resolved`,
`approval.expired` or `approval.invalidated` of the same `id` follows, or answer it and treat `already_resolved`
and `request_not_pending` as done."

## Runtime defects

**D1. A leased `invoke` carries an `id` that is not its call ID** (sections 7.3, 11.6; `CallId`). Over a pipe the
`invoke` for the first tool call of run `r1` has `"id": "call_1"`, and `tool.started`, `tool.completed` and the
bound evidence say `"call": "call_1"`. Over HTTP the same request in a `Lease` has `"id": "r1/call_1"`, while the
events still say `"call": "call_1"`. `CallId` is defined as "the `id` of the `invoke` request", so the worker and
the host see two different IDs for one call, and evidence a remote tool returned is bound to a call ID the tool
never saw. The runtime README says request IDs are `<run>/<call>` for calls "as on the pipe", which the pipe does
not do either. Either the runtime sends the call ID unchanged, or the specification adopts the prefix (F6) and
the README is corrected. Reproducer (stdlib Python, the runtime binary as argument):

```python
import http.client, json, os, secrets, subprocess, sys, tempfile, time
d = tempfile.mkdtemp(); tokens = {}
for p in ("h", "w"):
    tokens[p] = secrets.token_urlsafe(32)
    with open(os.open(f"{d}/{p}.token", os.O_WRONLY | os.O_CREAT, 0o600), "w") as f: f.write(tokens[p])
json.dump({"http": {"listen": "127.0.0.1:0", "address_file": f"{d}/addr", "principals": {
    "h": {"tokens": [{"file": f"{d}/h.token"}], "host": True},
    "w": {"tokens": [{"file": f"{d}/w.token"}], "workers": ["pw"]}}}}, open(f"{d}/s.json", "w"))
rt = subprocess.Popen([sys.argv[1], "--settings", f"{d}/s.json"])
while not os.path.exists(f"{d}/addr"): time.sleep(0.1)
host, port = open(f"{d}/addr").read().split(":")
def post(path, body, who="w", method="POST"):
    c = http.client.HTTPConnection(host, int(port)); c.request(method, path, json.dumps(body) if body is not None else None,
        {"Authorization": "Bearer " + tokens[who], "Content-Type": "application/json"}); r = c.getresponse(); return json.loads(r.read() or b"null")
tool = {"name": "t", "description": "t", "input_schema": {"type": "object"}, "effects": [], "idempotent": True}
post("/v1/workers/pw/hello", {"protocol": {"min": 1, "max": 1}, "worker": {"name": "probe", "version": "0"},
     "capabilities": [], "provides": {"controllers": [{"name": "c"}], "tools": [tool]}})
post("/v1/runs", {"run": "r1", "task": {"input": {}}, "config": {"version": 1, "controller": {"kind": "worker", "name": "c", "worker": "pw"},
     "tools": ["t"], "workers": {"pw": {"kind": "remote"}}, "policy": {"default": "allow"}}}, who="h")
lease = post("/v1/workers/pw/lease", {"wait_ms": 5000})
post(f"/v1/workers/pw/leases/{lease['lease']}/reply", {"v": 1, "id": lease["request"]["id"], "state": {}, "action": {"type": "tool", "name": "t", "args": {}}})
call = post("/v1/workers/pw/lease", {"wait_ms": 5000})["request"]
events = post("/v1/runs/r1/events?after=0", None, who="h", method="GET")["events"]
print("invoke id:", call["id"], "| tool.started call:", [e["call"] for e in events if e["type"] == "tool.started"])
rt.terminate(); rt.wait()
```

Output with `target/debug/reins-runtime` of 2026-12-16, before the fix: `invoke id: r1/call_1 | tool.started
call: ['call_1']`. Expected, and printed since the fix: the same ID on both sides (`call_1`).

No other deviation was found. Checked by hand against sections 11.1 to 11.6 besides what the test covers: the
order of checks of section 11.3 (version, route, permission, body, parameters), `token_missing` for a token in
the query and for two spaces after `Bearer`, case-insensitive `Bearer`, percent-decoding of path segments (upper
and lower case hex), query integers with leading zeros or repeated names, an announcement for protocol 2 to 3
(`unsupported_version`, `received` 2), `hello_required` before an announcement, an empty `lease` body as `{}`,
the `wait_ms` cap (a `wait_ms` of 2^53 answered 204 after 60 s), a `delta` for a `decide` (`invalid_message`,
lease unchanged), a mismatched reply (`mismatched_reply`, lease unchanged), `not_json` and `content_type`
bodies, renewals with and without `{}`, expiry (`410 expired`; the `decide` is leased again with the same `id`),
a late reply on the expired lease (`410 expired`), a second reply (`410 answered`), an expired lease of a
non-idempotent tool (`unknown_outcome` delivered to the controller), renew and reply after `cancel` (`409
cancelled`), renew past the `decide` deadline (`504 deadline_exceeded`, run `controller_failed`), and `resolve`
naming another identity (`401 identity_not_allowed`). No token appeared in the runtime's log.
