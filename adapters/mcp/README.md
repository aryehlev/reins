# reins-mcp

The tools of [Model Context Protocol](https://modelcontextprotocol.io) servers as Reins tools. An `McpServer`
speaks JSON-RPC 2.0 with one MCP server: a child process over its standard input and output (the MCP stdio
transport, `command`), or an endpoint over Streamable HTTP (`url`, feature `http`, on by default). Each tool the
server lists becomes an `McpTool`, an ordinary `reins_core::tool::Tool` named `mcp.<server>.<tool>`, which an
engine registers like any other tool. What a tool may do (its effect classes, whether it is idempotent) comes from
the configuration, never from the server. A server whose tools may ask for input (elicitation, sampling) also has a
companion tool `mcp.<server>` that continues such a call with the answers ([Input requests](#input-requests)).

Minimum Rust version: **1.88** (`rust-version`), with or without the feature `http`: the feature links
reins-models, whose reqwest needs 1.88 in the versions of the lock file, and Cargo's `rust-version` is per package.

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
let server = McpServer::new("tracker", config, McpOptions::default())?;
server.start().await?; // process, version probe, handshake, tools/list
let mut builder = Engine::builder().store(store);
for tool in server.tools() {
    builder = builder.tool(tool); // mcp.tracker.search, mcp.tracker.create_issue, ...
}
let engine = builder.build()?;
// ... runs list "mcp.tracker.search" in config.tools ...
server.stop().await;
```

A server reached over Streamable HTTP, whose tools may ask the run's host for input and the run's controller for
a completion:

```rust
let config: ServerConfig = serde_json::from_value(serde_json::json!({
    "url": "https://mcp.example.com/mcp",
    "token": {"env": "TRACKER_MCP_TOKEN"},
    "effects": ["net"],
    "elicitation": true,
    "sampling": {"role": "helper", "max_tokens": 2048}
}))?;
let server = McpServer::new("tracker", config, McpOptions::default())?;
server.start().await?;
for tool in server.tools() {
    builder = builder.tool(tool);
}
if let Some(companion) = server.companion() {
    builder = builder.tool(companion); // mcp.tracker
}
```

## Protocol revision

The client implements **MCP revision 2026-07-28** (`PROTOCOL_VERSION`), the current revision when this crate was
written. It was read at <https://modelcontextprotocol.io/specification/2026-07-28> (in particular
`basic/versioning`, `basic/transports/stdio`, `server/discover`, `server/tools`, `basic/patterns/cancellation`,
`basic/patterns/progress`, `server/utilities/pagination`, `server/utilities/logging` and the changelog) and in its
schema, `schema/2026-07-28/schema.ts` of the specification repository
(<https://github.com/modelcontextprotocol/modelcontextprotocol>). For the fallback, the 2025-11-25 pages on the
lifecycle, the stdio transport, cancellation, progress and tools were read as well.

Revision checked against the specification index on 2026-12-16; `draft` is not targeted until it is released.

* **Modern servers (2026-07-28).** The protocol is stateless: there is no `initialize`. Every request carries
  `_meta` with `io.modelcontextprotocol/protocolVersion` (`2026-07-28`), `io.modelcontextprotocol/clientCapabilities`
  and `io.modelcontextprotocol/clientInfo` (`{"name": "reins", "version": <crate version>}`). The capabilities
  follow the configuration: `roots: {}` with `roots`, `sampling: {}` with `sampling`, `elicitation: {"form": {},
  "url": {}}` with `elicitation`; `{}` without any. The client first sends `server/discover`; the server's
  `supportedVersions` must include 2026-07-28.
* **Legacy servers.** As the stdio transport's backward-compatibility section says, a server that answers the
  probe with a `DiscoverResult`, or with one of the modern errors (-32022, -32021, -32020), is modern and is never
  sent `initialize`; any other error, or no answer within `McpOptions::probe_ms`, makes it legacy (a server that
  exits on the probe is started again). The client then sends `initialize` asking for 2025-11-25 and accepts any
  of `LEGACY_VERSIONS` (2025-11-25, 2025-06-18, 2025-03-26, 2024-11-05) in the answer, then
  `notifications/initialized`. Another version fails the start. `initialize` declares `{"roots": {}}` when
  `roots` is set and `{}` otherwise: sampling and elicitation are never declared to a legacy server (its requests
  must be answered inside the open call, where neither a host nor a controller can be waited for).
* **Listing.** `tools/list` is read page by page (`nextCursor`, at most 1000 pages; a cursor that repeats fails
  the start), and only when the server declares the `tools` capability. A listing of more than 1024 tools, or of
  tools that take more than 16 MiB serialized over all its pages, fails the start. Defining the tools (checking
  and compiling their schemas) yields after every tool, so `init_ms` and `McpServer::stop` bound it too. The
  listing is taken at every start of a process; `notifications/tools/list_changed` is ignored.
* **Calls.** `tools/call` with `name`, `arguments` and `_meta.progressToken` (the request ID). Cancellation and
  deadlines send `notifications/cancelled` with `requestId` and a `reason`; `notifications/progress` for the call
  goes to the tool's progress sink as `{"progress", "total"?, "message"?}` (the engine's `tool.progress`).
  `resultType` `complete` (or absent) is a result; `input_required` (multi round-trip requests) is handled as
  [Input requests](#input-requests) describes.
* **What the server sends unasked.** In a legacy session, `ping` is answered with `{}`, `roots/list` with the roots
  of the calls in flight when `roots` is set; other requests (sampling, elicitation, and roots without `roots`)
  are answered with -32601 (method not found) and reported as a diagnostic. In a modern
  session, and before the era is known, requests are not answered at all: on stdio a 2026-07-28 server MUST NOT
  write requests and the client MUST NOT write responses. They are dropped as they arrive; the first eight are
  reported as diagnostics, the rest silently. `notifications/message` becomes a
  diagnostic line (`log <level> <logger>: <data>`). A response with an unknown ID (for example a late answer to a
  cancelled call) is dropped and reported. JSON-RPC batches are accepted only from a server that negotiated
  2025-03-26, the one revision that had them.
* **Faults.** A line on the server's standard output that is not a JSON-RPC message is a fault: the process (and
  its group) is killed, calls in flight fail as below, and the next call starts a new process.

## Transports

* **stdio** (`command`): one process per server, one JSON-RPC message per line ([Processes](#processes)).
* **Streamable HTTP** (`url`, feature `http`), as the 2026-07-28 transport page defines it:
  * Every message is a POST to the URL with `Content-Type: application/json` and `Accept: application/json,
    text/event-stream`, one fresh JSON-RPC id per POST. A modern request carries `MCP-Protocol-Version`,
    `Mcp-Method`, `Mcp-Name` (the tool's name for `tools/call`, `params.name` of `prompts/get`, `params.uri` of
    `resources/read`) and an `Mcp-Param-<Name>` header for every parameter the tool's input schema annotates with
    `x-mcp-header`, so that the headers mirror the body. A value that is not visible ASCII, has leading or trailing
    white space, or looks like the encoding itself (starts with `=?base64?` and ends with `?=`) is sent as
    `=?base64?<base64 of its UTF-8>?=` (`encode_header_value`). An absent or null parameter sends no header; an
    integer must be within ±(2^53−1), and a value that cannot be mirrored fails the call with
    `validation_failed` before anything is sent.
  * `x-mcp-header` is checked when the tools are listed: a non-empty token (`tchar`), unique without regard to
    case, on an `integer`, `string` or `boolean` property reached through `properties` only (never through
    `items`, compositions, conditionals or `$ref`). A tool that breaks these rules is not offered
    (`McpServer::skipped` says why). Stdio servers ignore the annotation, as the page allows.
  * The answer is one JSON body, or an SSE stream (parsed by the bounded parser of reins-models) of
    notifications that ends with the response. `notifications/progress` and `notifications/message` are handled
    as on stdio. A request on a modern stream is a protocol fault: it is ignored and the first eight are reported.
    A stream that ends without the response is a server that dropped the call (resent once when the tool is
    idempotent, `unknown_outcome` otherwise).
  * Giving up on a call (cancellation, deadline) drops its response, which closes the connection: for a modern
    server that *is* the cancellation.
  * The bearer token (`token`) is sent as `Authorization: Bearer <token>` on every request to the URL and nowhere
    else: **redirects are never followed** (a 3xx fails the call with `data.reason` `http_status`). The token never
    appears in an error, a diagnostic or `Debug` output.
  * A loopback URL is reached without a proxy; any other through the system proxy, as reins-models does.
* **Probe over HTTP.** `server/discover` is posted with the modern headers. A `DiscoverResult`, or a recognized
  modern error, makes the server modern (a 404 whose body is the JSON-RPC error -32601 is a modern server without
  `server/discover`, taken as 2026-07-28). A 400, 404 or 405 without a modern error body, another error, or no
  answer within `probe_ms` makes it legacy.
* **Legacy Streamable HTTP** (2025-03-26 to 2025-11-25): `initialize` and `notifications/initialized` are posted;
  the `Mcp-Session-Id` the server sets (1 to 256 visible ASCII characters, else the start fails) and
  `MCP-Protocol-Version: <negotiated>` go on every later request. Requests of the server on a response stream
  (`ping`, `roots/list`, ...) are answered by POSTing the response, as on stdio; the stream posts its answers one
  at a time before it is read further, so a server that sends many requests waits for them. No GET stream is
  opened. A
  session lives as long as the link: a 404 to a request that carried the session ID means the server ended it
  and did not process the request, so a new session is opened and the call is sent there (twice at most, then
  it is handled as a server that exited during the call); `McpServer::stop` ends the session with `DELETE` (best
  effort, within `stop_ms`). A new process or link always starts a new session.
* **The HTTP+SSE transport of 2024-11-05 is not supported.** A server that answers `initialize` over HTTP with
  2024-11-05 fails the start with "the HTTP+SSE transport of 2024-11-05 is not supported; use stdio or Streamable
  HTTP". 2024-11-05 over stdio keeps working.

Every HTTP bound, set in `McpOptions::http` (`HttpOptions`, clamped into its bounds; the runtime refuses a value
outside them):

| Member | Default | Bounds | Meaning |
|---|---|---|---|
| `max_response_bytes` | 16 777 216 | 1024 ..= 268 435 456 | The largest JSON body, and the largest SSE event, of a response. Beyond it the call fails with `tool_failed`, `data.reason` `response_too_large`, `data.limit` and `data.bound` `mcp.http.max_response_bytes`; a body is refused by its `Content-Length` before it is read, and a body without one is cut off where it crosses the bound. |
| `max_notifications` | 10 000 | 0 ..= 1 000 000 | Notifications on one response stream; beyond it they are dropped and counted in one diagnostic. |
| `max_concurrent` | 16 | 1 ..= 256 | Requests in flight on one server link; the others wait, within the call's deadline. The messages without a response (notifications, `notifications/cancelled`, answers to a legacy server's requests) have as many turns of their own; one that gets no turn within `connect_ms` is not sent and is reported as a diagnostic. |
| `connect_ms` | 10 000 | 100 ..= 120 000 | How long connecting may take; also bounds the posting of a message without a response (waiting for its turn included). The call's deadline bounds the rest. |

`init_ms`, `probe_ms` and `stop_ms` keep their meaning: the start, the probe, and the legacy `DELETE`.

## Configuration

`ServerConfig` (serde, unknown members refused):

| Member | Type | Default | Meaning |
|---|---|---|---|
| `command` | non-empty array of strings | (one of `command` and `url`) | The argument vector, never run through a shell. The first item is looked up on the caller's `PATH` unless it holds a path separator. No item may hold a NUL character. |
| `url` | string | (one of `command` and `url`) | The MCP endpoint of a server reached over Streamable HTTP: an absolute `https` URL, or `http` to a loopback host (`127.0.0.0/8`, `::1`, `localhost`); no user information, no fragment, at most 2048 bytes (`MAX_URL_BYTES`). Needs the feature `http`. |
| `token` | `{"file": PATH}` or `{"env": NAME}` | none | With `url` only: the bearer token, read when the `McpServer` is made, trimmed, 1 to 8192 (`MAX_TOKEN_BYTES`) visible ASCII characters. An error names the file or the variable, never the content. |
| `env` | object: variable → string or `{"from": NAME}` | `{}` | With `command` only. Added to the baseline below: a literal, or a copy of a variable of the caller's environment (`McpOptions::environment`), which must be set. |
| `effects` | array of effect classes | every class | The effects of every tool that `tools` does not classify. |
| `idempotent` | bool | `false` | Whether tools are idempotent unless `tools` says otherwise. |
| `tools` | object: MCP tool name → `ToolConfig` | `{}` | `effects` and `idempotent` of single tools, each falling back to the server's. A name the server does not list is reported as a diagnostic. |
| `elicitation` | bool | `false` | Declare form and URL elicitation to modern servers; a tool may then ask the run's host for input ([Input requests](#input-requests)). |
| `sampling` | `{"role": Name, "max_tokens": int}` | absent | Declare sampling to modern servers; a tool may then ask for a completion, which the run's controller makes with the model role `role`. `max_tokens` (1 ..= 1 000 000, default 4096) caps the server's `maxTokens`. |
| `roots` | bool | `false` | Declare roots, and answer roots requests with the root of the call's workspace as a `file://` URI. Off by default: it discloses an absolute local path to the server. |
| `input_rounds` | integer | 8 | 1 ..= 64. Rounds of input requests the adapter answers by itself within one call (roots, and the requests it declines). |

A server name is 1 to 64 characters of `A-Z a-z 0-9 _ -`, not starting with `-`; a tool name 1 to 128 of
`A-Z a-z 0-9 _ - .`, and `mcp.<server>.<tool>` at most 128. `McpServer::new` checks the configuration, looks the
program up, resolves `env` and reads the token at once, so a bad configuration fails before anything starts
(`ConfigError`, with the JSON Pointer of the member, such as `/command/0`, `/env/KEY`, `/url`, `/token` or
`/input_rounds`).

`McpOptions`:

| Member | Default | Meaning |
|---|---|---|
| `init_ms` | `DEFAULT_INIT_MS` (10000) | How long a start may take: the process, the probe, the handshake and the listing. |
| `probe_ms` | `DEFAULT_PROBE_MS` (3000) | How long `server/discover` waits for an answer before the server is taken to be legacy. |
| `stop_ms` | `DEFAULT_STOP_MS` (2000) | How long a server has to exit after its input was closed, and again after SIGTERM. |
| `max_inline_bytes` | `DEFAULT_MAX_INLINE_BYTES` (32768) | How many bytes of content a value holds inline. |
| `artifacts` | none | Deprecated. A store large content goes to when a call has no artifacts handle (`ToolCall::artifacts`, which the engine gives every call). Leave it unset: the handle writes to the run's store within the run's artifact limits. |
| `launcher` | none | A program servers are started through: `<program> <args>... <server program> <server args>...`. The runtime passes its resident launcher ([Processes](#processes)). |
| `diagnostics` | none | Where diagnostic lines go (`[the MCP server <name>] ...`): the server's standard error (`stderr: <line>`, cut at 8 KiB, never blocking the server) and what the client notices. Without one they are dropped. |
| `environment` | this process's environment | The caller's environment: the source of the baseline, of `{"from"}`, of `{"env"}` tokens and of the `PATH` programs are looked up on. |
| `http` | `HttpOptions::default()` | The bounds of Streamable HTTP ([Transports](#transports)). |
| `continuations` | `DEFAULT_CONTINUATIONS` (1024) | 1 ..= 65 536. Continuations a server holds; the oldest are evicted first. |
| `continuation_ms` | `DEFAULT_CONTINUATION_MS` (86 400 000) | 1000 ..= 604 800 000. How long a continuation can be used. |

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
  `outputSchema` (the same rules, any object schema) is checked by the adapter against `structuredContent`. A
  tool that fails these checks, has a name that cannot be part of `mcp.<server>.<tool>`, or is listed twice is not
  offered; `McpServer::skipped` says why.
* **The output schema describes the whole value.** For a tool with an `outputSchema`, the `ToolSpec` declares
  `{"type": "object", "properties": {"content": {"type": "array"}, "more_content": {"type": "object"},
  "structured": {"$ref": "#/$defs/mcp_output"}, "structured_artifact": {"type": "object"}}, "required":
  ["content"], "additionalProperties": false, "$defs": {"mcp_output": <the server's schema>}}`, so a controller
  sees the shape of the value and the engine checks it after the call. The server's schema becomes part of this
  document: its root `$id` is dropped, its `$schema` moves to the root, and every `$ref` and `$dynamicRef` that
  points into it by JSON Pointer (`#`, `#/...`) is rewritten to point to the same place under
  `#/$defs/mcp_output`; anchors (`#name`) and values (`const`, `enum`, `default`, `examples`) are left as they are.
  (Embedding it as a resource of its own, with an `$id`, would keep its references unchanged, but the cost check
  below cannot follow a subschema with an `$id`.) When the result does not compile offline or does not pass the
  cost check, or the server's schema uses `$recursiveRef`, the `ToolSpec` declares no output schema, a diagnostic
  names the tool, and the adapter still checks the structured content. A tool without an `outputSchema` declares
  none.
* **Schemas that make checking expensive are refused.** Deciding whether a value is valid is cheap, but reporting
  why it is not (which the engine does for every invalid call) collects the errors of every `anyOf`/`oneOf`
  branch, so a schema whose branches lead to the same subschemas again at every level makes that report
  exponential: a 1.5 KB schema of 22 such levels kept a thread busy for 70 s with one wrong argument. Before a
  schema is used, both input and output schemas are walked as the validator walks them (local `$ref`,
  `$dynamicRef` and `$recursiveRef` resolved), and the number of subschema applications along one path into a
  value is bounded by 4096. Ordinary recursive schemas (a tree of nodes, any JSON value) stay far below it. A
  schema over the bound, one that refers to itself without descending into the value, one with an `$id` of its
  own below the root, or one with a reference that is not `#`, `#/<pointer>` or `#<anchor>`, is not offered. The
  walk is `reins_protocol::schema::check_cost`; the engine's `CompiledSchema` runs the same check for the schemas of
  host- and worker-served tools, and accepts those schemas but reports a value that fails one without the detail of
  where.
* **Description.** The server's `description`, else its `title`, else `annotations.title`, else a generated one;
  cut at 8 KiB (with ` ...`) and reported as a diagnostic.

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

**Large content.** The inline budget (`max_inline_bytes`) counts serialized bytes, members and annotations
included, and is spent on `structuredContent` first, then on the blocks in order. What does not fit is stored as
an artifact of the run through the call's artifacts handle (`ToolCall::artifacts`; the deprecated
`McpOptions::artifacts` store when the call has none), and the value holds its reference (an `ArtifactRef`:
`{"ref", "kind", "bytes", "media_type", "digest"}`, as for the large outputs of other tools):

* text: the first 1024 bytes (or what is left of the budget) as `text`, with `"truncated": true`, `"bytes"` and
  `"artifact"` (kind `text`);
* image, audio, resource blobs: `"bytes"` (decoded) and `"artifact"` (kind `binary`, the block's media type);
* another block: `{"type", "artifact"}` (kind `json`);
* `structuredContent`: `"structured_artifact"` in place of `"structured"` (kind `json`).

At most 16 blocks get an artifact of their own. The blocks after those (a server can return a hundred thousand
empty ones) are stored, converted, as one JSON artifact, and the value says so with `"more_content": {"blocks":
<how many>, "artifact": <ArtifactRef>}`; the value stays within about the budget plus 16 references, whatever the
server returns. An artifact that cannot be stored (the handle's limits, `artifacts.*` in the runtime, or a store
that refuses it) leaves the content inline, says so as a diagnostic, and spends the rest of the budget. A call
without a handle or a store keeps everything inline.

## Input requests

A modern tool may answer `tools/call` with `resultType` `input_required` (the multi round-trip requests of
2026-07-28): `inputRequests` by key, and an opaque `requestState`. The call is then made again, with a new
JSON-RPC id, carrying `inputResponses` and the exact `requestState`. Who answers:

| Request | Who answers | How |
|---|---|---|
| `roots/list` | the adapter | `{"roots": [{"uri": "file:///<workspace root, percent-encoded>", "name": "workspace"}]}` (an empty list when the call has no workspace) |
| `elicitation/create`, form | the run's host | an `input` action whose schema is the `ElicitResult` envelope over the server's `requestedSchema` |
| `elicitation/create`, URL | the run's host | an `input` action whose prompt shows the URL and its host; the schema allows `{"action"}` only |
| `sampling/createMessage` | the run's controller | a `model` action on the role of `sampling.role`, with the request mapped to a canonical chat request |

Each round is sorted out in this order:

1. **Bounds.** At most 16 requests, keys of at most 256 bytes, a `requestState` (a string) of at most 1 MiB;
   otherwise `tool_failed`, `data.reason` `input_requests_too_large`.
2. **Undeclared kinds.** A request the client did not declare (roots without `roots`, elicitation without
   `elicitation`, sampling without `sampling`, or a method that is not one of the three) breaks the
   specification's rule that a server asks only for what the client declared: `tool_failed`, `data.reason`
   `undeclared_input`. Legacy servers never get here: their sampling and elicitation requests stay -32601.
3. **What the adapter declines itself**, with a diagnostic: a form elicitation whose `requestedSchema` is not the
   flat object of string, number, integer, boolean and enum properties the specification allows, is larger than
   64 KiB or has more than 64 properties; a URL elicitation whose URL is not `https` (or `http` to a loopback
   host), holds user information, or is longer than 2048 bytes. The answer is `{"action": "decline"}`.
4. **Sampling that cannot be carried**: `tools` or `toolChoice`; a message with audio, tool use or tool result
   content; an image in an assistant message, or one whose `mimeType` is not `image/png`, `image/jpeg`,
   `image/gif` or `image/webp`; more than 16 stop sequences: `tool_failed`, `data.reason` `sampling_unsupported`.
   An image of a user message becomes an image block of the canonical request, `{"type": "image", "source":
   {"type": "base64", "media_type": <mimeType>, "data": <data>}}`, in its place among the text blocks (data that
   is not base64 is a malformed request); the model action then needs a role whose provider declares the chat
   feature `image`.
5. **Nothing for the controller** (roots and declines only, or a `requestState` alone): the adapter calls again by
   itself, at most `input_rounds` times in one call; then `tool_failed`, `data.reason` `input_rounds_exceeded`,
   `data.limit`, `data.bound` `mcp.servers.<server>.input_rounds`.
6. **Otherwise** the call fails with `tool_failed`, `data.reason` `input_required`, in the shape of the
   specification's section 6.8.8, which a script's `mcp_call` loop (`reins_core::script::Ctx::mcp_call` and the
   bindings' helpers) answers with `input` and `model` actions before it calls the companion tool:

   ```json
   {"code": "tool_failed",
    "message": "the MCP tool create_issue of the server tracker needs input before it can complete",
    "data": {"server": "tracker", "tool": "create_issue", "reason": "input_required",
             "continuation": "mc_<32 hexadecimal digits>", "expires_in_ms": 86400000,
             "input_requests": {
               "project": {"kind": "elicitation", "mode": "form",
                           "prompt": "The MCP server tracker asks: Which project?",
                           "schema": {"oneOf": [<accept with content>, <decline or cancel>]}},
               "login":   {"kind": "elicitation", "mode": "url", "url": "https://...", "host": "...",
                           "prompt": "The MCP server tracker asks you to open https://... (host ...): <message>",
                           "schema": {"type": "object", "required": ["action"], "additionalProperties": false,
                                      "properties": {"action": {"enum": ["accept", "decline", "cancel"]}}}},
               "draft":   {"kind": "sampling", "role": "helper", "request": <canonical chat request>}}}}
   ```

   `schema/input-required.schema.json` is the JSON Schema of `data`. `mode`, `url` and `host` are additions the
   loop does not read. A prompt names the server by its settings name, never by what the server says about itself,
   and holds at most 8 KiB of the server's message. The answers the adapter gave in this round (roots, declines)
   are kept with the continuation and sent with the controller's.

**The companion tool `mcp.<server>`** (`McpCompanion`, `McpServer::companion`), offered when `elicitation` or
`sampling` is set. Its name has two components, so it cannot collide with `mcp.<server>.<tool>`;
`companion_name` and `companion_server` map between the two. Input schema `{"continuation": "^mc_[0-9a-f]{32}$",
"responses": object of at most 16 members}`, both required and nothing else; its effects are those of every tool
of the server together; it is not idempotent; its description is "Continue a call of a tool of the MCP server
<server> that needed input.".

* A response is checked against what was asked: an elicitation response against its `schema` (it becomes the
  `ElicitResult`), a sampling response is the value of the `model` action (an object with a string `text`, an
  optional `stop`, and no tool calls). A key that was not asked for, or a response that fails, is
  `validation_failed` at `/responses/<key>...`, and the continuation stays usable. A key without a response is left
  out, and the server asks again for what it still needs.
* A continuation (`mc_` and 128 random bits from the operating system) is used once, by the run it was issued to,
  within `continuation_ms`. At most `continuations` are held per server, the oldest evicted first. They are held in
  memory only. An unknown, used, expired, evicted or foreign continuation (and every continuation after a restart)
  fails with `tool_failed`, `data.reason` `continuation_unknown`, not retryable.
* The continued call's value or error is the companion's; it can need input again, with a new continuation.

**Sampling mapping.**

| `CreateMessageRequest` | Canonical chat request |
|---|---|
| `systemPrompt` | `system` |
| `messages` (text content only) | `messages` |
| `maxTokens` | `max_tokens`, lowered to `sampling.max_tokens` |
| `temperature` | `temperature` |
| `stopSequences` (at most 16) | `stop` |
| `metadata`, `modelPreferences`, `includeContext` | dropped (advisory; the operator chooses the role) |

The answer is `{"role": "assistant", "content": {"type": "text", "text": <text>}, "model": "reins:<role>",
"stopReason": ...}`: the role, never a provider's model identifier; `end` → `endTurn`, `max_tokens` → `maxTokens`,
`stop_sequence` → `stopSequence`, `refusal` → `refusal`.

## Errors

The adapter restricts its errors itself (`Tool::restricts_errors` is true), so the codes below reach the
controller as they are. Every one has `data.server` and `data.tool`.

| What happened | Error |
|---|---|
| The result has `isError: true` | `tool_failed`; the message holds the server's text (its text blocks and embedded text resources, at most 2 KiB) so that a model can correct its call; `data.content` and `data.structured` hold the converted result. |
| The server answers JSON-RPC -32602 (invalid parameters, also MCP's answer to an unknown tool) | `validation_failed`, `data.stage` `input`, `data.rpc_error` |
| Another JSON-RPC error | `tool_failed`, `data.rpc_error` (`code`, `message`, `data`) |
| The response or result is malformed (not an object, `isError` not a bool, a block without its members, data that is not base64, an unknown `resultType`) | `tool_failed` with `data.cause` `invalid_message` (and its `data.path`) |
| `resultType` `input_required`, with requests the controller answers | `tool_failed`, `data.reason` `input_required`, `data.continuation`, `data.expires_in_ms`, `data.input_requests` ([Input requests](#input-requests)) |
| An input request of a kind that was not declared / sampling that cannot be carried | `tool_failed`, `data.reason` `undeclared_input` / `sampling_unsupported` |
| More rounds the adapter answers itself than `input_rounds` | `tool_failed`, `data.reason` `input_rounds_exceeded`, `data.limit`, `data.bound` |
| More input requests than the bounds allow | `tool_failed`, `data.reason` `input_requests_too_large` |
| A continuation that is unknown, used, expired, evicted or of another run (companion tool) | `tool_failed`, `data.reason` `continuation_unknown`, not retryable |
| A response that was not asked for or does not fit (companion tool); a parameter that cannot be mirrored into an `Mcp-Param-*` header (HTTP) | `validation_failed`, `data.stage` `input`, `data.path` |
| HTTP 401 or 403 | `tool_failed`, `data.reason` `unauthorized`, `data.status`; the message never holds the token |
| Another HTTP status, a redirect (never followed) | `tool_failed`, `data.reason` `http_status`, `data.status`; retryable for a 5xx when the tool is idempotent |
| A body or SSE event over `mcp.http.max_response_bytes` | `tool_failed`, `data.reason` `response_too_large`, `data.limit`, `data.bound` |
| A content type other than JSON or SSE, a body that is not JSON | `tool_failed` with `data.cause` `invalid_message` |
| `structuredContent` missing or not satisfying the tool's `outputSchema` | `validation_failed`, `data.stage` `output`, `data.path` |
| The deadline passed / the call was cancelled | `deadline_exceeded` / `cancelled`, after `notifications/cancelled` was sent |
| The server exited during the call, idempotent tool | the call is sent once more to a new process; if that one exits too, `tool_failed`, `data.reason` `server_exited`, retryable |
| The server exited during the call, other tool | `unknown_outcome` |
| The server cannot be started or reached (HTTP: connecting failed, so nothing was sent) | `tool_failed`, `data.reason` `server_unavailable`, retryable |
| The server was stopped (`McpServer::stop`) | `internal` |

For both JSON-RPC errors, the message of the server's error is cut at 2 KiB, and its `data` stays inline only
within the inline budget; beyond it, it is stored as a JSON artifact named by `data.rpc_error.data_artifact`.

## Processes

* **No shell**, and the arguments are passed verbatim.
* **Environment.** Nothing is inherited but the baseline of protocol section 9 (`ENV_BASELINE`: `PATH`, `HOME`,
  `LANG`, `LC_ALL`, `TZ`, `TMPDIR`; on Windows also `SystemRoot`, `PATHEXT`, `TEMP`, `TMP`, `USERPROFILE`), where
  the caller has them, plus `env`. Credentials reach a server only through `env`.
* **Process group.** On Unix a server leads a process group of its own. Stopping closes its standard input, waits
  `stop_ms`, sends SIGTERM to the group, waits `stop_ms` again, then sends SIGKILL; after a server exits on its
  own, what is left of its group is killed the same way. Dropping the last reference to an `McpServer` kills it.
* **Contained through the launcher.** With `McpOptions::launcher`, a server is started as `<launcher program>
  <launcher args>... <server program> <server args>...`. The runtime passes its resident launcher
  (`reins_tools::launch`, contract section 3.8): `program` is the runtime's executable and `args` is
  `Launch::new(limits).args()` (`--launch <runtime pid> <limits> --`). The launcher applies the resource limits
  (address space, CPU seconds, open files, file size; each as soft and hard limit), stays resident, kills the
  server's group when the runtime is gone however it ended (it polls its parent every 100 ms), and ends the way
  the server ended. Stopping the server signals the launcher's group, which is the server's. A program that is
  not executable is refused before the launcher is started, as a direct start would refuse it.
* **Windows.** Without a launcher, each server is put in a kill-on-close job object of its own right after it
  started (`reins-sys` over win32job, safe code only), and the job is kept until the process has been reaped:
  stopping or dropping the server ends its whole tree. A process the server starts in the moment between its
  start and the assignment escapes the job; the launcher, which has a job of its own and is ended by
  `Child::kill`, has no such window. When a job cannot be made, the server runs without one and only the process
  itself is ended with it. Resource
  limits on Windows stay refused by the runtime (`workers.limits`, `tools.limits`).
* **HTTP servers** have no process: [Transports](#transports) describes their link, which a stop ends.
* **Restarts.** A server that exited, or was killed for a fault, is started again (probe, handshake, listing) at
  the next call. There is no limit on restarts; each start is bounded by `init_ms` and by the call's deadline.
  `McpServer::stop` gives up a start in progress at once and kills its process; it never waits for the start (the
  start notices at its next step, between two tools of the listing at the latest).
* **Concurrency.** Calls run concurrently on one process, matched by request ID.
* **A server that misbehaves is stopped**, and the calls in flight end (`unknown_outcome`, or a resend for an
  idempotent tool): when it exits, even while a process it started still holds its standard output open; when it
  stops reading its input (it closed it, or the pipe broke); when it writes a line that is not JSON-RPC, longer
  than 16 MiB or nested deeper than 128 levels; when it sends requests, in a legacy session, while more than
  1 MiB of answers to its earlier requests wait to be written (a server that never reads would otherwise grow the client's memory
  without bound). Answers with an id no request is waiting for (a repeated answer, an id of another type) are
  dropped and reported. Method names, log fields and progress messages the server sends are cut (256 bytes,
  1 KiB) before they are passed on.

## Public API

| Item | What it is |
|---|---|
| `McpServer::new(name, ServerConfig, McpOptions) -> Result<Arc<McpServer>, ConfigError>` | A server; nothing starts yet. |
| `McpServer::{start, tools, tool, skipped, info, starts, pid, stop, name, config, transport, companion}` | Start (unless running), the offered tools (`Vec<Arc<McpTool>>`), one by MCP name, the tools not offered (`SkippedTool { name, reason }`), what the handshake established (`ServerInfo { era, protocol_version, server, instructions }`), the number of starts, the running process's ID (`None` over HTTP), stop for good, the name, the configuration, `Transport::{Stdio, StreamableHttp}`, and the companion tool (`Option<Arc<McpCompanion>>`, `Some` when `elicitation` or `sampling` is set). |
| `McpTool` | A `reins_core::tool::Tool`; also `server()`, `mcp_name()`, `annotations()`, `definition()` (the listing entry as the server sent it). |
| `McpCompanion` | The companion tool `mcp.<server>`, a `reins_core::tool::Tool`; also `server()`. |
| `ServerConfig { command, url, token, env, effects, idempotent, tools, elicitation, sampling, roots, input_rounds }` (`Default`), `ToolConfig { effects, idempotent }`, `TokenSource::{File(PathBuf), Env(String)}`, `SamplingConfig { role, max_tokens }` | The configuration; `ServerConfig::{effects_of, idempotent_of, check, input_rounds_or_default, has_companion, companion_effects}`, `TokenSource::read`, `SamplingConfig::new(role)`. |
| `McpOptions { init_ms, probe_ms, stop_ms, max_inline_bytes, artifacts, launcher, diagnostics, environment, http, continuations, continuation_ms }`, `HttpOptions { max_response_bytes, max_notifications, max_concurrent, connect_ms }` | Options; `with_launcher`, `with_diagnostics`, `with_environment`, `with_http`; `HttpOptions::clamped`. `artifacts` and `with_artifacts` are deprecated: the call's `ToolCall::artifacts` handle replaces them. |
| `Launcher { program, args }`, `Diagnostics`, `EnvironmentSource` | The launcher, the diagnostics sink, the environment source. |
| `Era::{Modern, Legacy}`, `Transport`, `ServerInfo`, `SkippedTool`, `StartError { message }`, `ConfigError { path, message }` | |
| `PROTOCOL_VERSION`, `LEGACY_VERSIONS`, `TOOL_PREFIX`, `ENV_BASELINE`, `DEFAULT_INIT_MS`, `DEFAULT_PROBE_MS`, `DEFAULT_STOP_MS`, `DEFAULT_MAX_INLINE_BYTES`, `MAX_URL_BYTES`, `MAX_TOKEN_BYTES`, `DEFAULT_HTTP_*` and `HTTP_*` (each HTTP bound and its range), `DEFAULT_INPUT_ROUNDS`/`INPUT_ROUNDS`, `DEFAULT_SAMPLING_MAX_TOKENS`/`SAMPLING_MAX_TOKENS`, `DEFAULT_CONTINUATIONS`/`CONTINUATIONS`, `DEFAULT_CONTINUATION_MS`/`CONTINUATION_MS` | Constants: defaults, and the bounds as `RangeInclusive`. |
| `tool_name(server, tool) -> Option<Name>`, `split_tool_name(name) -> Option<(&str, &str)>` | `mcp.<server>.<tool>` and back. |
| `companion_name(server) -> Option<Name>`, `companion_server(name) -> Option<&str>` | `mcp.<server>` and back. |
| `encode_header_value(&str) -> Cow<str>` | The header value encoding of Streamable HTTP. |

## Tests

Everything runs offline against `tests/fixtures/mcp_server.py`, an MCP server in standard-library Python that
speaks 2026-07-28, the legacy revisions, or both (`--era`), records what it receives (`--record DIR`), and offers
one tool per behaviour: every content type, large content, errors, slow and progress-reporting calls, garbage on
its standard output, crashes, requests to the client, late responses, children of its own, and with `--input` the
tools that ask for input. `tests/fixtures/http_server.py` is a Streamable HTTP server in standard-library Python
on 127.0.0.1 with port 0 (`--port-file`), which the tests start and stop by PID: modern, legacy or 2024-11-05
(`--mode`); it checks every header against the body and answers -32020 on a mismatch; it checks a token
(`--token-file`), records bodies and headers with `Authorization` as `present`/`absent` (`--record`), and runs a
second listener that records any request a redirect sends it (`--trap-port-file`). The tests need `python3`; with
`REINS_SKIP_PYTHON_TESTS=1` they are skipped, otherwise a missing interpreter fails them.

| File | What it covers |
|---|---|
| `src/*.rs` | Configuration rules, JSON-RPC classification, program lookup and environment, text cutting and base64; the declared output schema (references retargeted, values left alone, `$recursiveRef`, an uncompilable or costly schema not declared). |
| `tests/client.rs` | The modern exchange (the `_meta` of every request, no `initialize`), the legacy fallback (probe error, silent probe, a server exiting on the probe, every legacy version, a modern server without this revision), pagination and its faults, content conversion, artifacts through the call's handle (and its limits) and through the deprecated store (and a store that refuses them), the declared output schema of a server schema with definitions, an anchor and a reference to its root (real values pass, broken ones fail), tool errors, cancellation, deadlines, progress, requests and notifications from the server, batches (2025-03-26 only), garbage on standard output, crashes (idempotent and not), servers that cannot start or start too slowly, concurrent calls, a stopped server, the argument vector and environment, process-group termination with SIGTERM and SIGKILL, dropping a server. |
| `tests/engine.rs` | The tools inside a real `Engine`: an unclassified tool needs every grant and an explicit policy rule, configured effects are what policy decides on, errors and artifacts reach the controller and the host (`Engine::artifact`), invalid arguments are refused by the engine before the server sees them. |
| `tests/http.rs` | Streamable HTTP: JSON and SSE answers (input requests too); headers that mirror the body; `x-mcp-header` parameters and the encoding of unsafe values (non-ASCII, leading space, the sentinel, ±(2^53−1)); tools with invalid annotations skipped; progress on SSE; cancellation and deadlines close the stream (the fixture sees the disconnect); an endless stream; a redirect that is not followed and a token that never reaches the second listener; bodies and events over the bound (with and without `Content-Length`); a request on a modern stream; 401 and 500; the legacy session (ping on SSE, `DELETE`), its expiry (404, reopened), session IDs that are not visible ASCII; the 2024-11-05 transport refused; a modern server without `server/discover`; a wrong content type; `max_concurrent`, for requests and for the answers to a legacy server's pings (posted before the stream is read further); a server that cannot be reached. |
| `tests/input.rs` | Input requests: the capabilities follow the settings (modern `_meta` and legacy `initialize`); roots answered inside the call; undeclared kinds; the `input_required` data against `schema/input-required.schema.json`; the companion retry with the exact `requestState` and a new id; continuations single use, bound to the run, validated, expiring and evicted oldest first; sampling mapped both ways, user images as image blocks, and what it cannot carry (tools, audio, assistant images, other media types, data that is not base64); schemas and URLs declined by the adapter; the request bounds; the rounds the adapter answers; a `requestState` alone; mixed requests; legacy sampling and elicitation stay -32601; the companion's specification. |
| `tests/launcher.rs` | (Own harness: the test binary is its own launcher, `reins_tools::launch::dispatch`.) A server started through the resident launcher gets its limits (`open_files`) and is a process of its own; a server started through the launcher of a parent process ends when that parent is killed with SIGKILL, even when it ignores SIGTERM and its standard input stays open. Linux only. |
| `tests/adversarial.rs` | Against `tests/fixtures/hostile_server.py`, a server that misbehaves on purpose (its listing can change between processes, `--tools FILE`): crashes at the probe, `initialize`, `tools/list` and in later starts; repeated answers and answers with a string, null or fractional id; requests and notifications nobody asked for, in a legacy session (answered) and a modern one (not answered: a method of a megabyte, sampling, elicitation, roots, ping, a `tools/call` from the server); a flood of requests from a legacy server that never reads the answers, and from a modern one (dropped, eight reported); listings of 1024 and 1025 tools, on one page or many, and of more than 16 MiB in pages of one tool; a listing whose definition outlasts `init_ms`; `stop` while a start holds on and is not driven; lines too long, too deep or not UTF-8, half a line then an exit; a hundred thousand content blocks, links and annotations against the inline budget; JSON-RPC errors and progress messages of megabytes, ten thousand progress notifications; cancellation and deadlines ignored by the server, a start cancelled or stopped half-way; a server that exits while its child holds its pipes, one that closes its input; a listing that changes; hostile schemas (exponential, self-referencing, external, too deep, too large) next to legitimately recursive ones; 64 MiB of standard error with and without line feeds; twenty calls in flight when the server crashes; tool names with dots, cases and lengths at the limits across two servers. |

## Limits and decisions

* **Tools only.** MCP authorization (OAuth 2.1 discovery, dynamic client registration: it needs consent in a
  browser, and Reins is headless; a static bearer token covers service accounts), custom headers, client
  certificates, `subscriptions/listen`, a GET stream, resources, prompts, completion and caching hints are not
  implemented.
* **Input requests from modern servers only.** A legacy server's sampling and elicitation requests stay -32601:
  they must be answered inside the open call, where neither a host nor a controller can be waited for. Sampling
  carries text and the images of user messages (audio has no canonical content type), and declares no tools.
* **Continuations are held in memory.** A restart of the process that holds them makes every one
  `continuation_unknown`; the script loop then fails, and calling the tool again starts over. Nothing is written
  to a store or to the workspace.
* **Tool list changes** are seen only when a process starts.
* **`ping` is not sent** by the client: a server that hangs is caught by the deadlines of calls.
* **Annotations never widen anything**, and an unclassified tool declares every effect class, so registering a
  server is safe by default and useful only once its tools are classified.
* **Artifacts go through the call.** Large content is stored through the call's `ToolCall::artifacts` handle, so
  the artifacts belong to the call's run and count against its limits; the store taken at construction
  (`McpOptions::artifacts`) is deprecated and used only for a call without a handle. The declared output schema
  wraps the server's (see [What a tool may do](#what-a-tool-may-do)). These were entries S4 and S5 of
  [`docs/missing-primitives.md`](../../docs/missing-primitives.md).

## Platforms

Linux: everything above is built and tested. Windows: built and linked (x86_64-pc-windows-gnu) plus clippy, no
test run (Wine does not start); macOS: cargo check plus clippy only (`ci/cross-check.sh`). The launcher tests run
on Linux only; the Windows job object is built but not run.
