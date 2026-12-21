# Reins

Reins is a headless SDK for building coding harnesses: the programs that drive a model through reading a
repository, proposing changes, running checks and repairing failures. A developer can start with a working
coding loop, replace one decision in it, or write the whole loop, using the same primitives in each case.

*Headless* means that Reins has no user interface, no terminal handling and no interactive input. The
application that embeds it, the **host**, owns the user experience and every authorization decision. The
Reins **runtime** owns what is hard to get right and tedious to rebuild: run state, permissions, budgets,
durability and an ordered event log. A **controller** decides what happens next, and **adapters** (models,
tools, policies) do the work.

    host application ──(1)── runtime ──(2)── controller      decide(input, state, event) → (next_state, action)
                                │
                               (3)
                                │
                             adapters                        models, tools, policies

## Status

This repository is being built in steps. **Today it contains the protocol, its Rust types, the engine as a
Rust library with an in-memory store, a durable SQLite store, live model adapters, repository tools, an MCP
client, the default coding loop and a read-only reviewer, the runtime process `reins-runtime` with its JSON Lines
pipe and its HTTP endpoint, remote workers that lease requests over HTTP, the Go, Python and TypeScript bindings
over both transports (each with a worker SDK and the script helpers for trial workspaces and structured model
calls), a conformance suite that all four of Rust, Go, Python and TypeScript pass over pipes
and over HTTP, a controller and tools in Ruby written from the specification alone, benchmarks with
deterministic fixtures, the Go-to-Rust migration harness example, and an in-memory Python prototype.** A Rust
program embeds the engine; a Go, Python or TypeScript program uses its binding (`bindings/go`,
`bindings/python`, `bindings/typescript`), which starts `reins-runtime` and speaks the protocol to it, or
connects to a runtime's HTTP endpoint; a program in any other language starts `reins-runtime` and speaks the
protocol to it over standard input and output itself, or uses HTTP (`curl` will do, as
[`examples/raw`](examples/raw) shows). Controllers, tools and models can also run as worker processes that the
runtime starts, in any language, or as remote workers on other machines that lease their requests over HTTP,
and one run can mix workers of several languages. On the SQLite store runs outlive the process that started
them, and another process can resume them. The
`reins` crate at the root re-exports the Rust crates as `reins::protocol`, `reins::core`, `reins::models`,
`reins::tools` and `reins::coding`, each behind a default feature of the same name (`coding` without
`tools` keeps the loop and the reviewer but leaves out `CodingAgent` and `ReviewAgent`, which use the
repository tools), `reins::sqlite` behind the feature `sqlite`, which is not a default because it compiles
SQLite from C source, and `reins::mcp` behind the feature `mcp`, which is not a default either.
The prototype in `examples/harness_demo` runs one small repair workflow against fixed model responses, so the
contracts are exercised end to end before the engine is built on them.

Step 8 closed the roadmap in four phases ([`docs/roadmap.md`](docs/roadmap.md)), which together make protocol
revision 1.4, complete and still unreleased. Its first phase: the script journal is part of the protocol, free-form
values have a nesting floor, results are bounded where their parts enter, every stop has a reason, decide requests
and policy queries carry their deadline, refusals by the runtime's settings are structured, leases of calls that
are not idempotent survive a restart of the runtime, and Go has a worker SDK. Its second phase: a revision names
content in every run, so a run reads, lists and diffs a revision of another run of the same root; a workspace can
be discarded and the runtime reclaims final runs; the verified-diff format is part of the protocol and the Go,
Python and TypeScript bindings apply it; a run whose owner the operating system has ended is taken over at once
(SQLite, one machine); a host principal can be limited to its own runs; and remote workers serve policies. Its
third phase: a controller spawns child runs and joins them, in Rust and in the script controllers of Go, Python and
TypeScript, over pipes and HTTP, and merges their diffs with explicit conflicts; the runtime contains every process
it starts (a resident launcher with limits, a Linux sandbox into which a worker whose tools declare `sandbox` is
restarted, Windows job objects without resource limits) and can refuse the isolation claims of its peers; MCP
servers are reached over Streamable HTTP and can ask for input; and the Go script controller detects a script that
blocks. Its fourth phase: a controller learns its run's tools, model features, verification requirement, grants and
options (`run_info`), and in Rust a run-aware factory builds it from them; hosts and workers declare a capability
set per controller and change what they serve on a live connection (`provide`); hosts and workers serve context
builders and observers; workers, host tools and in-process tools read and create artifacts during a call; models
answer structured requests and read images and documents; Go has the script helpers for trials and structured
calls; the bindings stop runtimes in a way that works on Windows; and synthetic wire recordings of the model APIs
are replayed offline. No entry of [`docs/missing-primitives.md`](docs/missing-primitives.md) is open; what remains
before a release are the steps only the owner can take ([`docs/releasing.md`](docs/releasing.md), section 2).
**Platforms:** the tests run on Linux. Every crate and test binary also cross-compiles and links for Windows
(`x86_64-pc-windows-gnu`), but no test runs on Windows here, because Wine does not start in this container; macOS
is type-checked only (`cargo check`, no SDK, no linking, no tests). `ci/cross-check.sh` runs both checks. For
phases 3 and 4: Windows: built and linked (x86_64-pc-windows-gnu) plus clippy, no test run (Wine does not start);
macOS: cargo check plus clippy only. Running the tests on Windows and macOS machines, and recording the model APIs
live, are release steps for the owner.

| Part | Path | Status |
|---|---|---|
| Wire specification | [`protocol/README.md`](protocol/README.md) | Available: version 1, revision 1.4 (complete, unreleased) |
| Version rules | [`protocol/VERSIONING.md`](protocol/VERSIONING.md) | Available |
| JSON Schemas (draft 2020-12) | [`protocol/schema/`](protocol/schema) | Available |
| Valid, invalid and malformed fixtures, recorded exchanges, manifest | [`protocol/fixtures/`](protocol/fixtures) | Available |
| Schema and fixture validator | [`protocol/tools/validate.py`](protocol/tools/validate.py) | Available |
| OpenAPI description of the HTTP binding | [`protocol/openapi.yaml`](protocol/openapi.yaml) | Available: OpenAPI 3.1 for every route of section 11 (host operations, event streams, remote-worker leases), checked by `validate.py` against the schemas, the status table and the HTTP fixtures. |
| Rust types, embedded schemas, validation and JSON Lines codec (`reins-protocol`) | `protocol/src/` | Available |
| Engine: session reducer, event log, budgets, policy, in-memory store (`reins-core`) | [`core/`](core) | Available: host API, run semantics, recovery (including from an unavailable store and from panicking extensions), cross-engine cancellation, script controller, `Agent` layer, controller factories and a per-run extension resolver, with an in-memory store and scripted effects only; child runs (capability `children`, revision 1.4): `spawn` and `join`, budget shares and reservations, admission under `max_concurrency`, a supervisor, the cancellation cascade and recovery of every phase, tested with a fault at every write and with two engines. Run information for controllers (`run_info`, run-aware controller factories, per-run controller options in `Agent::start_with`), observers and context builders per run, artifacts for tools and controllers during a call (`ToolCall::artifacts`), structured model calls and image and document blocks checked against each provider's declared features (revision 1.4, phase 4). Host and worker controllers are served by the runtime process (`reins-runtime`). |
| Live model adapters: Anthropic Messages, OpenAI-compatible chat completions, role router, recording and replay (`reins-models`) | [`adapters/models/`](adapters/models) | Available: streaming deltas, retries with backoff, deadlines, cancellation, credentials from the environment only (never in errors, deltas or outputs), redirects refused, Anthropic prices. Text, tool calls, structured output and image and document blocks, with each adapter's chat features declared (revision 1.4, phase 4). Tested against a local mock server and with synthetic wire recordings of both APIs replayed offline (`adapters/models/tests/wire/`); live smoke tests and live recordings are opt-in and were not run. |
| Workspaces, file tools, controlled execution, git tools, checks and verified diffs (`reins-tools`) | [`adapters/tools/`](adapters/tools) | Available: local and disposable directory workspaces with content-addressed revisions, path confinement that follows symbolic links, an executor with a scrubbed environment and process-group kill, a resident launcher (process group, parent watch, resource limits) and a Linux sandbox (no network, its own PID namespace, read-only outside its workspaces, the session sockets hidden), check profiles, verified diffs a host applies itself; one object store per root shared by the runs of that root (a run reads, lists and diffs a revision of another run), listings and reads at a revision, discards, and garbage collection one partition at a time; `workspace.apply_patch` with `diff_ref` (a joined child's diff, refused as `stale_revision` where it overlaps); on Linux the launcher is a child subreaper and ends every descendant of a command, also one that started a session of its own. Tested on Linux. Aliases of `.git` and file systems that fold names are handled on every platform; the Windows rules (names Windows cannot hold, `.exe` and `.com` lookup with batch files refused, modes from the manifests, links refused, rename retries) are tested on Linux as pure functions or through a test seam. The crate cross-compiles and links for Windows, where nothing has been run yet: there a command's tree is ended through job objects (`reins-sys`), and no resource limits are enforced. |
| Durable store on SQLite (`reins-sqlite`) | [`adapters/sqlite/`](adapters/sqlite) | Available: the store contract with the same semantics as the in-memory store (it passes the same conformance suite, `reins_core::testing::store_suite`), in one WAL-mode file that several processes on one machine share; schema versioning with migrations in code; full durability (`fsync` per commit, `F_FULLFSYNC` on macOS) by default. Tested with a crash at every write of a run, a reopened file per recovery, and real processes sharing leases, versions and the event log, including a run stopped while waiting for an approval and finished by another process. Final runs are deleted and their pages given back when the runtime's retention says so (`compact` converts a file of an earlier revision); a run whose owner the operating system has ended is taken over at once (owner locks). One machine and local file systems only: a store on a network file system is refused unless `allow_network_filesystem` is set. |
| MCP client: the tools of MCP servers as reins tools (`reins-mcp`) | [`adapters/mcp/`](adapters/mcp) | Available: MCP revision 2026-07-28 (re-checked on 2026-12-16) over stdio and over Streamable HTTP (a URL and a bearer token, with the legacy fallback and bounds on every answer), with the `initialize` fallback for servers of 2025-11-25, 2025-06-18, 2025-03-26 and 2024-11-05; tools named `mcp.<server>.<tool>` whose effects come from configuration (every class unless configured); deadlines and cancellation (`notifications/cancelled`), progress, restarts, misbehaving servers; content blocks as values, large content as artifacts; servers started without a shell under the environment baseline, in a process group of their own, or through the runtime's launcher, and on Windows in a job object; elicitation, sampling (with images) and roots, answered by the run's controller through the companion tool `mcp.<server>` (revision 1.4); large results stored through the call's artifacts handle, and an output schema that describes the whole value. The runtime registers servers with its `mcp` setting. Tested against standard-library Python servers (stdio and HTTP, on loopback), with the engine and through the runtime. Rust 1.88. |
| Default coding loop and read-only reviewer (`reins-coding`) | [`coding/`](coding) | Available: the repair loop (checks after each attempt, repair attempts with the failing output, append-only history with a recap at the size cap, the verification gate) and the reviewer (structured findings whose locations are checked against the workspace) as ordinary controllers built on the public API only; a repository-context builder; `CodingAgent`/`ReviewAgent` over `reins-tools` (feature `tools`); run-aware registration (`register_run_aware`), so the loop and the reviewer read the run's tools and verification requirement. Tested offline with scripted models, against local mock servers of both model APIs and with a recorded repair (synthetic); the live smoke test is opt-in. Gaps in the public API it had to work around are listed in [`docs/missing-primitives.md`](docs/missing-primitives.md). |
| Runtime process: JSON Lines over standard input and output, host-served extensions, worker supervisor (`reins-runtime`) | [`runtime/`](runtime) | Available: every host operation with schema validation and concurrent requests; controllers, tools, models and policies served by the host on the same connection; worker processes with the environment, restart and resend rules of the specification; the built-in store (memory or SQLite), workspaces, tools, model adapters and controllers; allowlists of model endpoints, the credential variables each may receive, and the variables workers may copy; clean shutdown and recovery by another process. The HTTP endpoint of section 11 on loopback, alone or next to the pipe: every host operation for bearer-token principals (tokens from files or allowlisted variables), long polls and server-sent events with `Last-Event-ID`, the limits of section 11.7, graceful shutdown; remote workers that announce themselves and lease decides, tool calls and model calls, with expiry, renewal, cancellation and deadlines, and no environment from the runtime; durable leases of calls that are not idempotent across a restart (revision 1.4), decide requests and policy queries that carry the time the runtime waits, result bounds (`results.*` settings), and refusals by the settings that name their source; policies served by workers over pipes and HTTP, host principals limited to their own runs and to listed remote workers, a retention sweeper (`retention.*`) and `--compact` (revision 1.4, phase 2); child runs over pipes and HTTP (`children.*`), every worker, MCP server and tool command started through its own binary as a resident launcher with `workers.limits` and `tools.limits`, sandboxed workers on Linux, `isolation.peer_claims`, a kill-on-close job object on Windows, and MCP servers over HTTP that ask for input (revision 1.4, phase 3); `run_info` for every controller, capability sets per controller, `provide`, context builders and observers served by hosts and workers, artifacts of a call over pipes and leases, and the chat features of served models, each bounded by a setting (revision 1.4, phase 4). Tested in-process, with the example workers in four languages as peers, with the recorded exchanges and the HTTP fixtures, and as a subprocess (an HTTP client finishing a run after the runtime was killed and restarted). |
| Go binding | [`bindings/go/`](bindings/go) | Available: starts or attaches to `reins-runtime`, or connects to its HTTP endpoint (`ConnectHTTP`, the served handlers leased as a remote worker); every host operation, typed events and errors; controllers, tools, models and policies served by the Go host; the script controller (checked against the Rust one on the same journals); the composition layer (`reins.New`, `Agent`); the worker SDK, the package `worker` (`Serve` on a pipe, `ServeHTTP` as a remote worker with durable leases), which also serves policies; a verified-diff applier (`ParseVerifiedDiff`, `ApplyTo`); `Spawn`, `Join` and `MCPCall` in scripts, and a watchdog for scripts that block (`WithBlockedLimit`); run information, `Provide` and `Update`, served context builders and observers, artifacts in tools, structured and media model calls, and the script helpers `Structured`, `Ask` and `Trial` (revision 1.4, phase 4). Standard library only, Go 1.24 or later. Tested against the real runtime (also with `-race`), a fake runtime, killed runtimes and recovery in a second process, with a Python tool worker in a run its host controls, and with the conformance suite. |
| Python binding | [`bindings/python/`](bindings/python) | Available: `reins.aio` (asyncio) and a synchronous `reins.Client`, on a pipe or over HTTP (`connect_http`); every host operation, typed events and errors; controllers, tools, models and policies served by the host; the script controller (checked against Rust and Go on the same journals); the composition layer (`reins.Agent`, `reins.tools`, `reins.coding`); the worker SDK (`reins.worker.serve`, and `serve_http` for a remote worker), which also serves policies; a verified-diff applier (`reins.VerifiedDiff`); `spawn`, `join` and `mcp_call` in scripts; run information, `provide`, served context builders and observers, artifacts in tools, structured and media model calls, and trials that discard their forks (revision 1.4, phase 4). Standard library only, Python 3.10 or later (the tests run on 3.13; 3.11 and 3.12 were smoke-tested). Tested against the real runtime, a fake runtime, killed runtimes and recovery in a second process, with workers of other languages, and with the exit test of weeks 6-8 (`tests/test_exit.py`). |
| TypeScript binding | [`bindings/typescript/`](bindings/typescript) | Available: the same surface for Node 22.18 or later (`Client`, `Client.connectHTTP`, served controllers, tools, models and policies, `script`, `Agent`, `reins/tools`, `reins/coding`, `reins/worker` with `serveHTTP`, policies served by workers, a verified-diff applier, `spawn`, `join` and `mcpCall` in scripts, and the additions of revision 1.4, phase 4: run information, `provide`, served context builders and observers, artifacts, structured and media model calls, trials that discard their forks), with no runtime dependencies; numbers kept exactly beyond 2^53. Tested against the real runtime, a fake runtime, killed runtimes, a packed `dist/`, workers of other languages, and with the exit test of weeks 6-8 (`test/exit.test.ts`). Bun and Deno are not tested. |
| In-memory Python prototype with Python, TypeScript, Perl and jq controller workers | [`examples/harness_demo/`](examples/harness_demo) | Available (prototype) |
| Go-to-Rust migration harness: a Go host and controller, a Python parity worker, a scripted editor model | [`examples/port/`](examples/port) | Available (example): offline and deterministic, no credentials; tested with a two-process exit test on SQLite. |
| Raw integrations: a controller, tools and a model in Ruby (no binding) from the specification alone, a host in POSIX `sh` with `curl` and `jq` | [`examples/raw/`](examples/raw) | Available (example): the exit test of weeks 9 to 12, over a pipe and as remote workers over HTTP; every wire line recorded and checked against the schemas; the specification's gaps it found (F1 to F9) and how each was resolved. Needs Ruby 3.3, `curl` and `jq`. |
| Other examples (reviewer) | `examples/` | Planned |
| Conformance suite for bindings | [`conformance/`](conformance) | Available: 90 language-neutral scenarios (results, signals and resolution, cancellation, recovery in a new runtime process and takeover after a kill, child runs (spawn and join, concurrency, a child's approval, the cancel cascade, overlapping diffs, refusals, recovery during a join), permissions with host-served, worker-served and static policies, discarded workspaces, principals limited to their own runs, isolation claims refused, approvals invalidated by a changed file, host-served extensions and decide deadlines, run information, capability sets per controller, `provide`, served context builders and observers, artifacts of a call, structured and image model calls (revision 1.4, phase 4), Go, Python and TypeScript workers serving a host of another language, local and remote, a durable lease across a restart, nesting depth, malformed messages in both directions, unknown types, payloads, versions, HTTP authentication, status codes and resumed event streams) with a schema, a runner per binding in its own test suite (Rust, Go, Python, TypeScript, all passing every scenario over their own transport and over HTTP, where a scenario applies there) and the generated transport, capability and worker-SDK matrix [`MATRIX.md`](conformance/MATRIX.md), which marks results for an older version of a scenario as stale. The worker scenarios need Python 3.10+, Node.js 22.18+ and Go 1.24+ next to every runner. |
| Missing public primitives found by building on the public API | [`docs/missing-primitives.md`](docs/missing-primitives.md) | Available: every entry resolved in steps 5 to 8 or recorded as by design |
| Release tests: each release test of the plan mapped to the tests that cover it, per package and transport, with the gaps | [`docs/release-tests.md`](docs/release-tests.md) | Available |
| Benchmarks with deterministic fixtures: decision latency, time to first model output, cancellation delay, memory per session, usage accounting, verified task success | [`bench/`](bench), [`docs/benchmarks.md`](docs/benchmarks.md) | Available: one run on one machine, not a performance guarantee; live evaluations are described, not run. |
| Change log of every package | [`CHANGELOG.md`](CHANGELOG.md) | Available: the 0.1.0 entry and the unreleased work of steps 7 and 8; nothing is published yet |
| Release procedure, pre-release checklist and packaging dry runs | [`docs/releasing.md`](docs/releasing.md) | Available: crates, Python wheel and sdist, npm package and the Go module tag were dry-run; two registry names are for the owner to settle |
| Roadmap: how child runs (parallel workers) were built, what each phase of step 8 closed, and the release steps left to the owner | [`docs/roadmap.md`](docs/roadmap.md) | Available |
| Guides | `docs/` | Planned. The transport and capability matrix of the bindings is [`conformance/MATRIX.md`](conformance/MATRIX.md). |

Every package is at version 0.1.0, and none is published to a registry yet. What each package provides is
in [`CHANGELOG.md`](CHANGELOG.md), the tested transports and capabilities of each package in
[`conformance/MATRIX.md`](conformance/MATRIX.md), which tests prove each release test of the plan in
[`docs/release-tests.md`](docs/release-tests.md), how a release is made in [`docs/releasing.md`](docs/releasing.md),
and what step 8 closed and what is left before a release in [`docs/roadmap.md`](docs/roadmap.md).

The protocol was written first so that every later part, in any language, is built against one fixed
description, and so that a language without an official binding can implement a controller or a tool from the
specification alone.

## The three contracts

**1. Host and runtime.** The host starts a run with a task, a workspace and a versioned configuration, and
then observes and steers it with a small set of operations: `start`, `events`, `subscribe`, `signal`,
`resolve`, `cancel`, `resume`, `result` and `artifact`. Events are ordered and numbered, so a host can
disconnect and continue from a cursor. Waiting for an approval or for input is a durable state, not a blocked
thread: the host can come back later, in another process, and resolve the pending request through code. See
[Contract 1](protocol/README.md#8-contract-1-host-and-runtime).

**2. Runtime and controller.** A controller is one function, `decide(input, state, event)`, that returns its
next state and exactly one action: call a model, run a tool, finish or fail, and with negotiated
capabilities also ask for input, checkpoint, or spawn and join child runs. The controller has no side effects
of its own. The runtime executes each action, subject to policy and budgets, and reports the outcome as the
next event, which makes decisions replayable and lets a controller be a native function, a worker process in
any language, or the host itself. See
[Contract 2](protocol/README.md#6-contract-2-runtime-and-controller).

**3. Runtime and adapter.** The runtime invokes models, tools and policies by name, with a call ID, validated
arguments, a deadline and scoped handles such as a workspace at a known revision. A tool declares its typed
input and output and the side effects it can cause, and returns a value plus evidence; the runtime, not the
tool, binds that evidence to the exact workspace revision, so that a result can only be reported as verified
for the revision that was actually checked. See
[Contract 3](protocol/README.md#7-contract-3-runtime-and-adapter).

On a pipe, all three use the same framing: one JSON object per line, each with `"v": 1`. The first decision
of a run looks like this:

```json
{"v":1,"id":"one-pass/0","run":"one-pass","input":{"task":"Return an empty string if the input is empty."},"state":{},"event":{"type":"start"}}
{"v":1,"id":"one-pass/0","state":{"attempt":1},"action":{"type":"model","name":"coder","args":{"task":"Return an empty string if the input is empty."}}}
```

## Repository layout

Paths marked *planned* do not exist yet.

```
protocol/                 the language-neutral protocol
  README.md               normative wire specification: framing, the three contracts, capabilities,
                          error codes, execution semantics, security rules
  VERSIONING.md           what the version number means and what may change without changing it
  schema/*.schema.json    JSON Schema draft 2020-12; shared data types are defined once
  fixtures/valid/         single messages that must validate, one JSON document per file
  fixtures/invalid/       single messages that must be rejected, each with a one-line reason next to it
  fixtures/malformed/     lines that are not messages at all
  fixtures/exchanges/     recorded decide conversations of two reference controllers
  fixtures/MANIFEST.json  what every fixture is and what is expected of it
  tools/validate.py       checks schemas, fixtures, manifest and the examples quoted in the specification
  openapi.yaml            the HTTP binding (section 11) as OpenAPI 3.1
  fixtures/http/          HTTP requests and answers that must validate against openapi.yaml
  src/, tests/            Rust crate reins-protocol
src/                      reins: the facade crate, re-exporting the crates below behind features
core/                     reins-core: engine, event log, budgets, policy, in-memory store
adapters/models/          reins-models: live model adapters, router, recording and replay
adapters/tools/           reins-tools: workspaces, file tools, controlled execution, checks, verified diffs
adapters/sqlite/          reins-sqlite: durable store on SQLite, shared by processes on one machine
adapters/mcp/             reins-mcp: MCP client over stdio and Streamable HTTP, MCP tools as Reins tools
sys/                      reins-sys: Windows job objects in safe code (win32job); empty on other platforms
coding/                   reins-coding: default coding loop and read-only reviewer, built on the public API only
runtime/                  reins-runtime: the runtime process (JSON Lines on stdio, HTTP, worker supervisor)
bindings/go/              Go package: the runtime connection, served extensions, scripts, agents
bindings/python/          Python package: the runtime connection, served extensions, scripts, agents, workers
bindings/typescript/      TypeScript package (Node): the same, with no runtime dependencies
examples/harness_demo/    in-memory Python prototype with controller workers in four languages
examples/port/            Go-to-Rust migration harness on the Go binding
examples/raw/             Ruby workers and a POSIX sh host written from the specification alone
examples/                 (planned) further demo harnesses
conformance/              compatibility suite every binding must pass: scenarios, schema, matrix generator
bench/                    benchmarks with deterministic fixtures (reins-bench, binding scripts, run.sh)
docs/                     release-tests.md: the release tests and the tests that prove them;
                          benchmarks.md: method and numbers; missing-primitives.md: gaps in the public
                          API; releasing.md: how packages are released; roadmap.md: how child runs were
                          built, what step 8 closed, and the owner's release steps; (planned) guides
CHANGELOG.md              changes of every package, by version
LICENSE                   the Apache License 2.0; every package directory holds a copy
```

## Checking the protocol

The schemas and fixtures check themselves. The validator needs Python 3 and the
[`jsonschema`](https://pypi.org/project/jsonschema/) package (4.18 or later) and does not use the network.

```
python3 protocol/tools/validate.py
```

It verifies that every schema is valid draft 2020-12 and every reference resolves, that every valid fixture
validates and every invalid fixture is rejected for exactly one reason, that the manifest and the files on
disk agree, and that the specification has not drifted: every example quoted in it is an exact copy of a
fixture and every member table matches its schema definition. It also recomputes every `args_hash` that sits next
to its `args` in a valid fixture or an example, so bindings can test their digest against the fixtures. It prints the number of fixtures per definition
and exits with a non-zero status if anything is off.

## Implementing against the protocol

A controller or tool does not need any Reins package. A program that reads lines from standard input and
writes lines to standard output can be a worker; the specification has a section for exactly this,
[Implementing a worker from this document](protocol/README.md#13-implementing-a-worker-from-this-document),
and `protocol/fixtures/MANIFEST.json` lists every fixture with the schema definition it belongs to, so the
fixtures can drive tests in any language.

## Licence

Reins is licensed under the [Apache License, Version 2.0](LICENSE). Every package carries the same text.
