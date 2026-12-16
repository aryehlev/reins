# reins-mcp

The tools of [Model Context Protocol](https://modelcontextprotocol.io) servers as Reins tools. An `McpServer`
starts one MCP server as a child process and speaks JSON-RPC 2.0 with it over the server's standard input and
output (the MCP stdio transport); each tool the server lists becomes an `McpTool`, an ordinary
`reins_core::tool::Tool` named `mcp.<server>.<tool>`, which an engine registers like any other tool. What a tool
may do (its effect classes, whether it is idempotent) comes from the configuration, never from the server.

The facade crate re-exports it as `reins::mcp` behind the feature `mcp` (not a default feature). The runtime
process (`reins-runtime`) registers servers with its `mcp` setting
([runtime README](../../runtime/README.md#mcp-servers)).

```rust
use std::sync::Arc;
use reins_core::engine::Engine;
use reins_core::store::{MemoryStore, Store};
use reins_mcp::{McpOptions, McpServer, ServerConfig};

let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
let config: ServerConfig = serde_json::from_value(serde_json::json!({
    "command": ["python3", "-m", "tracker_mcp"],
    "env": {"TRACKER_URL": "http://127.0.0.1:9000"},
    "effects": ["net"],
    "tools": {"search": {"effects": [], "idempotent": true}}
}))?;
let server = McpServer::new("tracker", config, McpOptions::default().with_artifacts(store.clone()))?;
server.start().await?; // process, version probe, handshake, tools/list
let mut builder = Engine::builder().store(store);
for tool in server.tools() {
    builder = builder.tool(tool); // mcp.tracker.search, mcp.tracker.create_issue, ...
}
let engine = builder.build()?;
// ... runs list "mcp.tracker.search" in config.tools ...
server.stop().await;
```

## Protocol revision

The client implements **MCP revision 2026-07-28** (`PROTOCOL_VERSION`), the current revision when this crate was
written. It was read at <https://modelcontextprotocol.io/specification/2026-07-28> (in particular
`basic/versioning`, `basic/transports/stdio`, `server/discover`, `server/tools`, `basic/patterns/cancellation`,
`basic/patterns/progress`, `server/utilities/pagination`, `server/utilities/logging` and the changelog) and in its
schema, `schema/2026-07-28/schema.ts` of the specification repository
(<https://github.com/modelcontextprotocol/modelcontextprotocol>). For the fallback, the 2025-11-25 pages on the
lifecycle, the stdio transport, cancellation, progress and tools were read as well.

* **Modern servers (2026-07-28).** The protocol is stateless: there is no `initialize`. Every request carries
  `_meta` with `io.modelcontextprotocol/protocolVersion` (`2026-07-28`), `io.modelcontextprotocol/clientCapabilities`
  (`{}`) and `io.modelcontextprotocol/clientInfo` (`{"name": "reins", "version": <crate version>}`). The client
  first sends `server/discover`; the server's `supportedVersions` must include 2026-07-28.
* **Legacy servers.** As the stdio transport's backward-compatibility section says, a server that answers the
  probe with a `DiscoverResult`, or with one of the modern errors (-32022, -32021, -32020), is modern and is never
  sent `initialize`; any other error, or no answer within `McpOptions::probe_ms`, makes it legacy (a server that
  exits on the probe is started again). The client then sends `initialize` asking for 2025-11-25 and accepts any
  of `LEGACY_VERSIONS` (2025-11-25, 2025-06-18, 2025-03-26, 2024-11-05) in the answer, then
  `notifications/initialized`. Another version fails the start.
* **Listing.** `tools/list` is read page by page (`nextCursor`, at most 1000 pages; a cursor that repeats fails
  the start), and only when the server declares the `tools` capability. The listing is taken at every start of a
  process; `notifications/tools/list_changed` is ignored.
* **Calls.** `tools/call` with `name`, `arguments` and `_meta.progressToken` (the request ID). Cancellation and
  deadlines send `notifications/cancelled` with `requestId` and a `reason`; `notifications/progress` for the call
  goes to the tool's progress sink as `{"progress", "total"?, "message"?}` (the engine's `tool.progress`).
  `resultType` `complete` (or absent) is a result; `input_required` (the multi-round-trip pattern) is not
  supported, since the client declares no capabilities, and fails the call.
* **What the server sends unasked.** `ping` is answered with `{}`. Other requests (sampling, elicitation, roots)
  are answered with -32601 (method not found) and reported as a diagnostic. `notifications/message` becomes a
  diagnostic line (`log <level> <logger>: <data>`). A response with an unknown ID (for example a late answer to a
  cancelled call) is dropped and reported. JSON-RPC batches are accepted only from a server that negotiated
  2025-03-26, the one revision that had them.
* **Faults.** A line on the server's standard output that is not a JSON-RPC message is a fault: the process (and
  its group) is killed, calls in flight fail as below, and the next call starts a new process.

## Configuration

`ServerConfig` (serde, unknown members refused):

| Member | Type | Default | Meaning |
|---|---|---|---|
| `command` | non-empty array of strings | (required) | The argument vector, never run through a shell. The first item is looked up on the caller's `PATH` unless it holds a path separator. No item may hold a NUL character. |
| `env` | object: variable → string or `{"from": NAME}` | `{}` | Added to the baseline below: a literal, or a copy of a variable of the caller's environment (`McpOptions::environment`), which must be set. |
| `effects` | array of effect classes | every class | The effects of every tool that `tools` does not classify. |
| `idempotent` | bool | `false` | Whether tools are idempotent unless `tools` says otherwise. |
| `tools` | object: MCP tool name → `ToolConfig` | `{}` | `effects` and `idempotent` of single tools, each falling back to the server's. A name the server does not list is reported as a diagnostic. |

A server name is 1 to 64 characters of `A-Z a-z 0-9 _ -`, not starting with `-`; a tool name 1 to 128 of
`A-Z a-z 0-9 _ - .`, and `mcp.<server>.<tool>` at most 128. `McpServer::new` checks the configuration, looks the
program up and resolves `env` at once, so a bad configuration fails before anything starts (`ConfigError`, with
the JSON Pointer of the member, such as `/command/0` or `/env/KEY`).

`McpOptions`:

| Member | Default | Meaning |
|---|---|---|
| `init_ms` | `DEFAULT_INIT_MS` (10000) | How long a start may take: the process, the probe, the handshake and the listing. |
| `probe_ms` | `DEFAULT_PROBE_MS` (3000) | How long `server/discover` waits for an answer before the server is taken to be legacy. |
| `stop_ms` | `DEFAULT_STOP_MS` (2000) | How long a server has to exit after its input was closed, and again after SIGTERM. |
| `max_inline_bytes` | `DEFAULT_MAX_INLINE_BYTES` (32768) | How many bytes of content a value holds inline. |
| `artifacts` | none | The store large content goes to (the engine's store, so that `Engine::artifact` reads it). Without one, everything stays inline. |
| `launcher` | none | A program servers are started through: `<program> <args>... <server program> <server args>...`. The runtime passes its worker launcher, which ties a server's life to the runtime's on Linux. |
| `diagnostics` | none | Where diagnostic lines go (`[the MCP server <name>] ...`): the server's standard error (`stderr: <line>`, cut at 8 KiB, never blocking the server) and what the client notices. Without one they are dropped. |
| `environment` | this process's environment | The caller's environment: the source of the baseline, of `{"from"}` and of the `PATH` programs are looked up on. |

## What a tool may do

* **Effects come from the configuration.** A tool whose effects are not configured declares every effect class
  (`EffectClass::ALL`): the most restrictive classification. The engine then needs every class in
  `config.grants` (and `fs.read`, `fs.write`, `exec` in the workspace's grants) and a policy that allows every
  class, which in practice means a rule for the tool itself (`{"tool": "mcp.tracker.*", "decision": "allow"}`).
  Classify the tools you know: `"effects": []` for a pure lookup, `["net"]` for a remote service.
* **Annotations are hints.** `readOnlyHint`, `destructiveHint`, `idempotentHint` and the rest are kept
  (`McpTool::annotations`, `McpTool::definition`) and never change the effects or the idempotence.
* **Idempotent only when configured.** A call of an idempotent tool in flight when the server exits is sent once
  more to a new process; any other call ends with `unknown_outcome`.
* **Schemas.** The input schema is the server's `inputSchema`, which must be an object schema (`"type":
  "object"`), compile, stay under 256 KiB and 64 levels of nesting; the engine checks every call against it. An
  `outputSchema` is checked by the adapter against `structuredContent`; the `ToolSpec` has no output schema, since
  the value is the converted result, not the structured content alone. A tool that fails these checks, has a name that cannot be part of `mcp.<server>.<tool>`, or
  is listed twice is not offered; `McpServer::skipped` says why.
* **Description.** The server's `description`, else its `title`, else `annotations.title`, else a generated one.

## Values

A tool's value is `{"content": [...], "structured": ...}`: the content blocks converted, and `structuredContent`
when the result has one.

| MCP content block | In the value |
|---|---|
| `text` | `{"type": "text", "text"}` |
| `image`, `audio` | `{"type", "media_type", "data"}` (base64, as the server sent it; it must decode) |
| `resource_link` | `{"type": "resource_link", "uri", "name", "title"?, "description"?, "media_type"?, "size"?}` |
| `resource` (embedded) | `{"type": "resource", "uri", "media_type"?, "text"}` or `{..., "data"}` (the `blob`, base64) |
| any other type | the block as the server sent it |

`annotations` of a block become `"annotations": {"audience"?, "priority"?, "last_modified"?}`.

**Large content.** The inline budget (`max_inline_bytes`) is spent on `structuredContent` first, then on the blocks
in order. What does not fit is stored as an artifact of the run when `artifacts` is set, and the value holds its
reference (an `ArtifactRef`: `{"ref", "kind", "bytes", "media_type", "digest"}`, as for the large outputs of other
tools):

* text: the first 1024 bytes (or what is left of the budget) as `text`, with `"truncated": true`, `"bytes"` and
  `"artifact"` (kind `text`);
* image, audio, resource blobs: `"bytes"` (decoded) and `"artifact"` (kind `binary`, the block's media type);
* another block: `{"type", "artifact"}` (kind `json`);
* `structuredContent`: `"structured_artifact"` in place of `"structured"` (kind `json`).

A store that refuses the artifact leaves the content inline and says so as a diagnostic.

## Errors

The adapter restricts its errors itself (`Tool::restricts_errors` is true), so the codes below reach the
controller as they are. Every one has `data.server` and `data.tool`.

| What happened | Error |
|---|---|
| The result has `isError: true` | `tool_failed`; the message holds the server's text (its text blocks and embedded text resources, at most 2 KiB) so that a model can correct its call; `data.content` and `data.structured` hold the converted result. |
| The server answers JSON-RPC -32602 (invalid parameters, also MCP's answer to an unknown tool) | `validation_failed`, `data.stage` `input`, `data.rpc_error` |
| Another JSON-RPC error | `tool_failed`, `data.rpc_error` (`code`, `message`, `data`) |
| The response or result is malformed (not an object, `isError` not a bool, a block without its members, data that is not base64, an unknown `resultType`) | `tool_failed` with `data.cause` `invalid_message` (and its `data.path`) |
| `resultType` `input_required` | `tool_failed`, `data.reason` `input_required` |
| `structuredContent` missing or not satisfying the tool's `outputSchema` | `validation_failed`, `data.stage` `output`, `data.path` |
| The deadline passed / the call was cancelled | `deadline_exceeded` / `cancelled`, after `notifications/cancelled` was sent |
| The server exited during the call, idempotent tool | the call is sent once more to a new process; if that one exits too, `tool_failed`, `data.reason` `server_exited`, retryable |
| The server exited during the call, other tool | `unknown_outcome` |
| The server cannot be started | `tool_failed`, `data.reason` `server_unavailable`, retryable |
| The server was stopped (`McpServer::stop`) | `internal` |

## Processes

* **No shell**, and the arguments are passed verbatim.
* **Environment.** Nothing is inherited but the baseline of protocol section 9 (`ENV_BASELINE`: `PATH`, `HOME`,
  `LANG`, `LC_ALL`, `TZ`, `TMPDIR`; on Windows also `SystemRoot`, `PATHEXT`, `TEMP`, `TMP`, `USERPROFILE`), where
  the caller has them, plus `env`. Credentials reach a server only through `env`.
* **Process group.** On Unix a server leads a process group of its own. Stopping closes its standard input, waits
  `stop_ms`, sends SIGTERM to the group, waits `stop_ms` again, then sends SIGKILL; after a server exits on its
  own, what is left of its group is killed the same way. Dropping the last reference to an `McpServer` kills it.
* **Restarts.** A server that exited, or was killed for a fault, is started again (probe, handshake, listing) at
  the next call. There is no limit on restarts; each start is bounded by `init_ms` and by the call's deadline.
* **Concurrency.** Calls run concurrently on one process, matched by request ID.

## Public API

| Item | What it is |
|---|---|
| `McpServer::new(name, ServerConfig, McpOptions) -> Result<Arc<McpServer>, ConfigError>` | A server; nothing starts yet. |
| `McpServer::{start, tools, tool, skipped, info, starts, pid, stop, name, config}` | Start (unless running), the offered tools (`Vec<Arc<McpTool>>`), one by MCP name, the tools not offered (`SkippedTool { name, reason }`), what the handshake established (`ServerInfo { era, protocol_version, server, instructions }`), the number of processes started, the running process's ID, stop for good. |
| `McpTool` | A `reins_core::tool::Tool`; also `server()`, `mcp_name()`, `annotations()`, `definition()` (the listing entry as the server sent it). |
| `ServerConfig { command, env, effects, idempotent, tools }`, `ToolConfig { effects, idempotent }` | The configuration; `ServerConfig::{effects_of, idempotent_of, check}`. |
| `McpOptions { init_ms, probe_ms, stop_ms, max_inline_bytes, artifacts, launcher, diagnostics, environment }` | Options; `with_artifacts`, `with_launcher`, `with_diagnostics`, `with_environment`. |
| `Launcher { program, args }`, `Diagnostics`, `EnvironmentSource` | The launcher, the diagnostics sink, the environment source. |
| `Era::{Modern, Legacy}`, `ServerInfo`, `SkippedTool`, `StartError { message }`, `ConfigError { path, message }` | |
| `PROTOCOL_VERSION`, `LEGACY_VERSIONS`, `TOOL_PREFIX`, `ENV_BASELINE`, `DEFAULT_INIT_MS`, `DEFAULT_PROBE_MS`, `DEFAULT_STOP_MS`, `DEFAULT_MAX_INLINE_BYTES` | Constants. |
| `tool_name(server, tool) -> Option<Name>`, `split_tool_name(name) -> Option<(&str, &str)>` | `mcp.<server>.<tool>` and back. |

## Tests

Everything runs offline against `tests/fixtures/mcp_server.py`, an MCP server in standard-library Python that
speaks 2026-07-28, the legacy revisions, or both (`--era`), records what it receives (`--record DIR`), and offers
one tool per behaviour: every content type, large content, errors, slow and progress-reporting calls, garbage on
its standard output, crashes, requests to the client, late responses, children of its own. The tests need
`python3`; with `REINS_SKIP_PYTHON_TESTS=1` they are skipped, otherwise a missing interpreter fails them.

| File | What it covers |
|---|---|
| `src/*.rs` | Configuration rules, JSON-RPC classification, program lookup and environment, text cutting and base64. |
| `tests/client.rs` | The modern exchange (the `_meta` of every request, no `initialize`), the legacy fallback (probe error, silent probe, a server exiting on the probe, every legacy version, a modern server without this revision), pagination and its faults, content conversion, artifacts (and a store that refuses them), tool errors, cancellation, deadlines, progress, requests and notifications from the server, batches (2025-03-26 only), garbage on standard output, crashes (idempotent and not), servers that cannot start or start too slowly, concurrent calls, a stopped server, the argument vector and environment, process-group termination with SIGTERM and SIGKILL, dropping a server. |
| `tests/engine.rs` | The tools inside a real `Engine`: an unclassified tool needs every grant and an explicit policy rule, configured effects are what policy decides on, errors and artifacts reach the controller and the host (`Engine::artifact`), invalid arguments are refused by the engine before the server sees them. |

## Limits and decisions

* **Stdio only.** The Streamable HTTP transport, authorization, resources, prompts, completion, subscriptions
  and caching hints are not implemented: this crate is about tools.
* **No client capabilities.** Sampling, elicitation and roots are refused (-32601), and `input_required` results
  fail the call. A server that needs them cannot be used through this crate.
* **Tool list changes** are seen only when a process starts.
* **`ping` is not sent** by the client: a server that hangs is caught by the deadlines of calls.
* **Annotations never widen anything**, and an unclassified tool declares every effect class, so registering a
  server is safe by default and useful only once its tools are classified.
* **The store is passed in.** A `reins_core` tool has no operation to store an artifact through the engine, so
  the server takes the store at construction (`artifacts`) and writes the artifacts of the call's run itself;
  the runtime passes its own store. The output schema of an MCP tool describes a member of the value, not the
  value, so it is checked here and not declared in the `ToolSpec`. Both are entries S4 and S5 of
  [`docs/missing-primitives.md`](../../docs/missing-primitives.md).
