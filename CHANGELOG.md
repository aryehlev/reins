# Changelog

This file records the changes of every package in this repository: the Rust crates, the Go module, the
Python package and the TypeScript package, together with the protocol they implement. The format follows
[Keep a Changelog 1.1.0](https://keepachangelog.com/en/1.1.0/). Each package follows
[Semantic Versioning](https://semver.org/) for its own interface; the protocol has a version and revisions of
its own ([`protocol/VERSIONING.md`](protocol/VERSIONING.md), whose section 8 is the protocol's change log).
[`docs/releasing.md`](docs/releasing.md) says how an entry becomes a release.

## [Unreleased]

Work of step 7 of the plan (weeks 9 to 12) that is still in progress. Nothing below is released, and nothing
is recorded here before the work has landed with its tests. Each part adds its entries under the heading its
comment names; headings that stay empty are removed when the version is cut.

### Added

<!-- Part A, HTTP transport: protocol section 11 additions and revision 1.3 (VERSIONING.md), protocol/openapi.yaml
     and its validate.py checks, fixtures under protocol/fixtures/http/, `reins-runtime --http`, the HTTP connection
     option of the Go, Python and TypeScript bindings, the `http` column of conformance/MATRIX.md. -->
<!-- Part B, remote workers with leases: the worker endpoints of section 11, the `remote` worker kind of a run
     configuration, lease expiry and recovery. -->
<!-- Part C, raw integrations: the controller and tool workers and the curl host under examples/raw/, and what
     they changed in protocol section 13. -->
<!-- Part D, release tests: docs/release-tests.md and the tests it maps. -->
<!-- Part E, benchmarks: the bench binary and scripts, docs/benchmarks.md. -->

### Changed

<!-- Behaviour changes of existing packages made by step 7, one entry per package. -->

### Fixed

<!-- Defects found and fixed by step 7, each with the test that shows it. -->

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
  `unsupported_action`. See [`docs/roadmap.md`](docs/roadmap.md).
- The HTTP binding and remote workers of protocol section 11 are specified in prose only; the runtime speaks
  JSON Lines over standard input and output. (Step 7 work under Unreleased addresses this; the release
  procedure reconciles this entry with it.)
- The Go binding has no worker SDK and no script helpers for trial workspaces or structured model calls.
- Tested on Linux only. `reins-tools` does not support Windows; workers are tied to the runtime's lifetime
  (`PR_SET_PDEATHSIG`) on Linux only; macOS and Windows are not tested.
- The live smoke tests against model APIs are opt-in and were not run for this version; every other test is
  offline and deterministic.
- The gaps in the public API that are still open are listed in
  [`docs/missing-primitives.md`](docs/missing-primitives.md).
