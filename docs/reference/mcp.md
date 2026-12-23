# MCP servers: reference

This page covers `reins-mcp`: every setting of an MCP server, how the client talks to it, how values are converted, and
every error. The [README](../../adapters/mcp/README.md) shows how to use it. The runtime has the same settings under
`mcp`: see [its reference](runtime.md#mcp-servers).

## Contents

- [Configuration](#configuration): [names](#names), [server settings](#server-settings), [client
  options](#client-options), [HTTP bounds](#http-bounds)
- [Effects and permissions](#effects-and-permissions)
- [Which tools are offered](#which-tools-are-offered): [schemas](#schemas), [output schemas](#output-schemas), [costly
  schemas](#costly-schemas), [descriptions](#descriptions)
- [Values](#values): [content blocks](#content-blocks), [large content](#large-content)
- [Input requests](#input-requests): [how a round is handled](#how-a-round-is-handled), [the input_required
  error](#the-input_required-error), [the companion tool](#the-companion-tool), [sampling](#sampling)
- [Errors](#errors)
- [Server processes](#server-processes): [environment](#environment), [stopping](#stopping), [launcher](#launcher),
  [Windows](#windows), [restarts](#restarts), [servers that misbehave](#servers-that-misbehave)
- [Servers over HTTP](#servers-over-http): [requests](#requests), [answers](#answers), [token](#token), [older HTTP
  servers](#older-http-servers)
- [Protocol versions](#protocol-versions): [current servers](#current-servers), [older servers](#older-servers), [how
  the version is found](#how-the-version-is-found), [listing](#listing), [calls](#calls), [messages nobody asked
  for](#messages-nobody-asked-for)
- [Rust API](#rust-api)
- [Tests](#tests)
- [Limits](#limits)
- [Platforms](#platforms)

## Configuration

A server is configured by a `ServerConfig`, which is read from JSON. A server that runs as a process:

```json
{
  "command": ["python3", "-m", "tracker_mcp"],
  "env": {"TRACKER_URL": "http://127.0.0.1:9000", "TRACKER_TOKEN": {"from": "TRACKER_TOKEN"}},
  "effects": ["net"],
  "tools": {"search": {"effects": [], "idempotent": true}}
}
```

A server over HTTP that may ask the person and the model for input:

```json
{
  "url": "https://mcp.example.com/mcp",
  "token": {"env": "TRACKER_MCP_TOKEN"},
  "effects": ["net"],
  "elicitation": true,
  "sampling": {"role": "helper", "max_tokens": 2048}
}
```

`McpServer::new` checks the configuration, looks the program up, reads the variables of `env` and reads the token. A bad
configuration therefore fails before anything starts, as a `ConfigError` with the JSON Pointer of the member, such as
`/command/0`, `/env/KEY`, `/url`, `/token` or `/input_rounds`. Unknown members are refused.

### Names

| Name | Rule |
|---|---|
| Server | 1 to 64 characters of `A-Z a-z 0-9 _ -`, not starting with `-` |
| Tool, as the server lists it | 1 to 128 characters of `A-Z a-z 0-9 _ - .` |
| Tool in Reins | `mcp.<server>.<tool>`, at most 128 characters |
| [Companion tool](#the-companion-tool) | `mcp.<server>` |

### Server settings

One of `command` and `url` is required, and they exclude each other.

| Member | Type | Default | Meaning |
|---|---|---|---|
| `command` | non-empty array of strings | | The program and its arguments. Never run through a shell. |
| `url` | string | | The endpoint of a server over Streamable HTTP. Needs the feature `http`, which is on by default. |
| `token` | `{"file": PATH}` or `{"env": NAME}` | none | The bearer token. Only with `url`. |
| `env` | object: variable → string or `{"from": NAME}` | `{}` | Added to the [environment](#environment). Only with `command`. |
| `effects` | array of effect classes | all | What the tools do, unless `tools` says it. See [effects](#effects-and-permissions). |
| `idempotent` | bool | `false` | Whether a call may be sent again after its answer was lost, unless `tools` says it. |
| `tools` | object: MCP tool name → `{"effects", "idempotent"}` | `{}` | The same for single tools. Each member is optional. |
| `elicitation` | bool | `false` | Let tools ask a person: a form, or a URL to open. See [input requests](#input-requests). |
| `sampling` | `{"role", "max_tokens"}` | none | Let tools ask for a model call on the role `role`. |
| `roots` | bool | `false` | Tell the server the path of the call's workspace. |
| `input_rounds` | 1 to 64 | 8 | Rounds of questions the client answers by itself within one call. |

- **`command`**: the first item is looked up on the caller's `PATH` unless it has a path separator. On Windows, `.exe`
  is tried too. No item may contain a NUL character.
- **`url`**: an absolute `https` URL, or `http` to a loopback host (`127.0.0.0/8`, `::1`, `localhost`). No user
  information, no fragment, at most 2048 bytes (`MAX_URL_BYTES`).
- **`token`**: read once, when the `McpServer` is made. It is trimmed and must be 1 to 8192 (`MAX_TOKEN_BYTES`) visible
  ASCII characters. An error names the file or the variable, never the content.
- **`env`**: `{"from": NAME}` copies a variable of the caller, which must be set.
- **`tools`**: a name that the server does not list is reported as a diagnostic.
- **`sampling.max_tokens`**: 1 to 1 000 000, default 4096. A server that asks for more tokens gets this many.
- **`roots`**: off by default because it gives the server an absolute path of this machine.

The runtime adds one member, `scope`: see [its MCP settings](runtime.md#mcp).

### Client options

`McpOptions` holds what the program decides, not the person who configures a server. In the runtime, the settings of the
same name set the numbers.

| Member | Default | Meaning |
|---|---|---|
| `init_ms` | 10 000 | How long a start may take: process, version probe, handshake and list of tools. |
| `probe_ms` | 3000 | How long the [version probe](#how-the-version-is-found) waits before the server counts as an older one. |
| `stop_ms` | 2000 | How long a server may take to exit after its input was closed, and again after SIGTERM. See [launcher](#launcher) for macOS. |
| `max_inline_bytes` | 32 768 | How much content a value holds itself. See [large content](#large-content). |
| `launcher` | none | A program that servers are started through. See [launcher](#launcher). |
| `diagnostics` | none | A function that gets the diagnostic lines. Without it they are dropped. |
| `environment` | the process's | Where the variables, the tokens of `{"env"}` and `PATH` are read. |
| `http` | [HTTP bounds](#http-bounds) | The bounds of servers over HTTP. |
| `continuations` | 1024 | 1 to 65 536. Calls waiting for input that are kept per server. The oldest go first. |
| `continuation_ms` | 86 400 000 | 1000 to 604 800 000. How long such a call can be continued. |
| `artifacts` | none | Deprecated. A store for large content of calls that have no artifacts handle. |

A diagnostic line starts with `[the MCP server <name>]`. The lines are what the client notices, the log messages of the
server, and its standard error as `stderr: <line>`, cut at 8 KiB. A slow reader never blocks the server.

Leave `artifacts` unset. The engine gives every call a handle (`ToolCall::artifacts`) that writes to the run's store
within the run's limits.

### HTTP bounds

`McpOptions::http` is an `HttpOptions`. In Rust, a value outside its range is moved into it. The runtime refuses it.

| Member | Default | Range | Meaning |
|---|---|---|---|
| `max_response_bytes` | 16 777 216 | 1024 to 268 435 456 | The largest JSON body, and the largest event of a stream. |
| `max_notifications` | 10 000 | 0 to 1 000 000 | Notifications taken from one answer. More are dropped, and one diagnostic counts them. |
| `max_concurrent` | 16 | 1 to 256 | Requests in flight to one server. Others wait, within their call's deadline. |
| `connect_ms` | 10 000 | 100 to 120 000 | How long connecting may take. The call's deadline bounds the rest. |

- A body over `max_response_bytes` is refused by its `Content-Length` before it is read. Without that header it is cut
  off where it crosses the bound.
- Messages that have no answer (notifications, cancellations, answers to an older server's requests) have
  `max_concurrent` turns of their own. Waiting for a turn and sending are bounded by `connect_ms`. A message that gets
  no turn is not sent, and a diagnostic says so.
- `init_ms`, `probe_ms` and `stop_ms` apply to HTTP too: to the start, the probe, and the end of an older session.

## Effects and permissions

What a tool may do comes from the configuration, never from the server. The effect classes are `fs.read`, `fs.write`,
`exec`, `net` and `model`.

| Configured | What a run needs to call the tool |
|---|---|
| no `effects` | Every class in its `grants`; a workspace that grants `fs.read`, `fs.write` and `exec`; a policy that allows every class, or the tool by name |
| `["net"]` | `net` in its `grants`; a policy that allows `net`, or the tool by name |
| `[]` | A policy that allows the tool |

- A rule that names tools looks like `{"tool": "mcp.tracker.*", "decision": "allow"}`. It does not cover the companion
  tool `mcp.tracker`.
- Classify the tools you know: `[]` for a pure lookup, `["net"]` for a remote service.
- **Hints change nothing.** `readOnlyHint`, `destructiveHint`, `idempotentHint` and the rest are kept
  (`McpTool::annotations`, `McpTool::definition`), and never change the effects or whether a tool is idempotent.
- **Repeating a call.** When a server exits during a call of an idempotent tool, the call is sent once more. For any
  other tool the call ends with `unknown_outcome`.

## Which tools are offered

A listed tool is left out when its name breaks the [rules](#names), it is listed more than once, or one of its schemas
cannot be used. Over HTTP it is also left out when its [header parameters](#requests) are invalid. `McpServer::skipped`
lists these tools with the reason.

### Schemas

The input schema of the tool is the server's `inputSchema`. The engine checks every call against it before the server
sees the call. It must

- be an object schema (`"type": "object"`),
- compile without the network,
- stay under 256 KiB and 64 levels of nesting,
- pass the [cost check](#costly-schemas).

An `outputSchema` follows the same rules, but may be any object that is a schema. The client checks `structuredContent`
against it.

### Output schemas

For a tool with an `outputSchema`, the tool's declared `output_schema` describes the whole [value](#values). The
server's schema is in it, under `$defs`. For the schema `{"type": "object", "properties": {"id": {"type": "integer"}}}`:

```json
{
  "type": "object",
  "properties": {
    "content": {"type": "array"},
    "more_content": {"type": "object"},
    "structured": {"$ref": "#/$defs/mcp_output"},
    "structured_artifact": {"type": "object"}
  },
  "required": ["content"],
  "additionalProperties": false,
  "$defs": {"mcp_output": {"type": "object", "properties": {"id": {"type": "integer"}}}}
}
```

- A controller sees the shape of the value, and the engine checks the value after the call.
- The server's root `$id` is dropped, and its `$schema` moves to the root of the new document.
- Every `$ref` and `$dynamicRef` that is a JSON Pointer (`#`, `#/...`) is changed to point to the same place under
  `#/$defs/mcp_output`. Anchors (`#name`) and the values in `const`, `enum`, `default` and `examples` stay as they are.
- No output schema is declared when the new document does not compile or is too costly, or when the server's schema uses
  `$recursiveRef`. A diagnostic names the tool. The tool is still offered, and the client still checks the structured
  content.
- A tool without an `outputSchema` declares none.

### Costly schemas

Some schemas are cheap to check but make it very slow to say why a value fails: the error report follows every branch of
every `anyOf` and `oneOf`. A schema of 1.5 KB whose 22 levels each branch into the same schemas kept a thread busy for
70 seconds with one wrong argument. So the input and output schemas are checked before they are used
(`reins_protocol::schema::check_cost`). A schema is refused when

- more than 4096 subschemas would be applied along one path into a value,
- it refers to itself without going deeper into the value,
- it has an `$id` below its root,
- it has a reference that is not `#`, `#/<pointer>` or `#<anchor>`.

Ordinary recursive schemas, such as a tree or any JSON value, stay far below the bound. The engine runs the same check
on the schemas of tools that hosts and workers serve. It accepts those, but reports a value that fails without saying
where.

### Descriptions

The tool's description is the server's `description`, else its `title`, else `annotations.title`, else "The tool <name>
of the MCP server <server>.". It is cut at 8 KiB, ends in ` ...` then, and a diagnostic says so.

## Values

A tool's value is an object: `content` is the list of converted blocks, and `structured` is the result's
`structuredContent`, if it has one.

### Content blocks

| MCP block | In the value |
|---|---|
| `text` | `{"type": "text", "text"}` |
| `image`, `audio` | `{"type", "media_type", "data"}`, in base64 as the server sent it. It must decode. |
| `resource_link` | `{"type": "resource_link", "uri", "name", "title"?, "description"?, "media_type"?, "size"?}` |
| `resource` (embedded) | `{"type": "resource", "uri", "media_type"?, "text"}`, or `"data"` in base64 instead of `"text"` |
| any other | the block as the server sent it |

The `annotations` of a block become `{"audience"?, "priority"?, "last_modified"?}`.

### Large content

A value holds about `max_inline_bytes` of content. The budget counts serialized bytes, with member names and
annotations. It goes to `structuredContent` first, then to the blocks in order. What does not fit is stored as an
artifact of the run, and the value holds a reference to it: `{"ref", "kind", "bytes", "media_type", "digest"}`.

| Content that does not fit | In the value | Kind |
|---|---|---|
| text | the first 1024 bytes (or what is left of the budget) as `text`, `"truncated": true`, `"bytes"`, `"artifact"` | `text` |
| image, audio, binary resource | `"bytes"` (decoded) and `"artifact"`, with the block's media type | `binary` |
| another block | `{"type", "artifact"}` | `json` |
| `structuredContent` | `"structured_artifact"` instead of `"structured"` | `json` |

- At most 16 blocks get an artifact of their own. The blocks after those are stored together as one JSON artifact, and
  the value has `"more_content": {"blocks": <how many>, "artifact": <reference>}`.
- The value therefore stays within about the budget plus 16 references, whatever the server returns.
- When an artifact cannot be stored, the content stays in the value, a diagnostic says so, and the rest of the budget is
  spent. The run's artifact limits (`artifacts.*` in the runtime) can cause that.
- A call without an artifacts handle and without the deprecated store keeps everything in the value.

## Input requests

A server of the current protocol version can answer a call with questions, which MCP calls input requests. The call is
then made again with the answers. Who answers depends on the question:

| MCP request | Needs | Who answers |
|---|---|---|
| `roots/list` | `roots` | The client: the workspace as a `file://` URI named `workspace`, or an empty list when the call has none |
| `elicitation/create`, form | `elicitation` | The host, through an `input` action whose schema wraps the server's form |
| `elicitation/create`, URL | `elicitation` | The host, through an `input` action that shows the URL and its host |
| `sampling/createMessage` | `sampling` | The controller, with a `model` action on the configured role |

An older server can ask only for `roots`. Its sampling and elicitation requests would have to be answered inside the
open call, where neither a host nor a controller can be waited for. It gets "method not found" (-32601).

`ctx.mcp_call` of a script controller, in Rust and in the bindings, does everything below for you: it answers each
question with an `input` or `model` action and calls the companion tool. How it works is in the [protocol, section
6.8.8](../../protocol/README.md#688-the-reference-script-journal-echo-and-the-fixtures).

### How a round is handled

Each answer with questions is handled in this order:

1. **Size.** At most 16 questions, keys of at most 256 bytes, and a `requestState` (a string) of at most 1 MiB.
   Otherwise the call fails with the reason `input_requests_too_large`.
2. **Not declared.** A question that the configuration does not allow, or of another kind, fails the call with
   `undeclared_input`. A server must ask only for what the client declared.
3. **Declined by the client**, with `{"action": "decline"}` and a diagnostic:
   - a form whose `requestedSchema` is not a flat object of string, number, integer, boolean and enum properties (a list
     of enum values is accepted too), is larger than 64 KiB, or has more than 64 properties;
   - a URL that is not `https` (or `http` to a loopback host), has user information, or is longer than 2048 bytes;
   - a `mode` that is neither `form` nor `url`.
4. **Sampling that cannot be passed on** fails the call with `sampling_unsupported`: see [sampling](#sampling).
5. **Nothing left for the controller.** The client calls again by itself, at most `input_rounds` times in one call.
   After that the call fails with `input_rounds_exceeded`, `data.limit`, and `data.bound`
   `mcp.servers.<server>.input_rounds`. A `requestState` without questions is such a round, too.
6. **Otherwise** the call fails with `input_required`, and the controller goes on.

Every new call has a new JSON-RPC ID and carries `inputResponses` and the exact `requestState`. The answers the client
gave itself are kept and sent with the controller's.

### The input_required error

```json
{
  "code": "tool_failed",
  "message": "the MCP tool create_issue of the server tracker needs input before it can complete",
  "retryable": false,
  "data": {
    "server": "tracker",
    "tool": "create_issue",
    "reason": "input_required",
    "continuation": "mc_0123456789abcdef0123456789abcdef",
    "expires_in_ms": 86400000,
    "input_requests": {
      "project": {
        "kind": "elicitation",
        "mode": "form",
        "prompt": "The MCP server tracker asks: Which project?",
        "schema": {
          "oneOf": [
            {
              "type": "object",
              "required": ["action", "content"],
              "additionalProperties": false,
              "properties": {
                "action": {"const": "accept"},
                "content": {
                  "type": "object",
                  "properties": {"project": {"type": "string"}},
                  "required": ["project"]
                }
              }
            },
            {
              "type": "object",
              "required": ["action"],
              "additionalProperties": false,
              "properties": {"action": {"enum": ["decline", "cancel"]}}
            }
          ]
        }
      },
      "login": {
        "kind": "elicitation",
        "mode": "url",
        "url": "https://t.example.com/in",
        "host": "t.example.com",
        "prompt": "The MCP server tracker asks you to open https://t.example.com/in (host t.example.com): Sign in.",
        "schema": {
          "type": "object",
          "required": ["action"],
          "additionalProperties": false,
          "properties": {"action": {"enum": ["accept", "decline", "cancel"]}}
        }
      },
      "draft": {
        "kind": "sampling",
        "role": "helper",
        "request": {
          "messages": [{"role": "user", "content": [{"type": "text", "text": "Write a title."}]}],
          "max_tokens": 200
        }
      }
    }
  }
}
```

- The JSON Schema of `data` is [`input-required.schema.json`](../../adapters/mcp/schema/input-required.schema.json).
- `mode`, `url` and `host` are for your program. `mcp_call` does not read them.
- The prompt names the server as you named it, never as it calls itself. It holds at most 8 KiB of the server's message.

### The companion tool

`mcp.<server>` continues a call that needed input. It exists when `elicitation` or `sampling` is set
(`McpServer::companion`). A run that uses such tools must list it and allow it, too.

| Property | Value |
|---|---|
| Arguments | `{"continuation": <string>, "responses": {<key>: <response>}}`, both required, at most 16 responses |
| `continuation` | `mc_` and 32 hexadecimal digits: 128 random bits from the operating system |
| Effects | those of all tools of the server together |
| Idempotent | no |
| Description | "Continue a call of a tool of the MCP server <server> that needed input." |

- **An elicitation response** is checked against the question's `schema` and becomes the server's answer:
  `{"action": "accept", "content": ...}`, or the action `decline` or `cancel` alone.
- **A sampling response** is the value of the `model` action: an object with a string `text`, an optional `stop`, and no
  tool calls.
- **A wrong response**, or one for a key that was not asked, fails with `validation_failed` at `/responses/<key>...`.
  The continuation can still be used.
- **A missing response** is left out. The server asks again for what it still needs.
- **A continuation** works once, for the run it was given to, within `continuation_ms`. It is held in memory only. An
  unknown, used, expired, dropped or foreign one fails with `continuation_unknown`, and so does every one after a
  restart. The controller then makes the call again.
- The value or error of the continued call is the companion's. It can need input again, with a new continuation.

### Sampling

| `CreateMessageRequest` of MCP | Chat request of the `model` action |
|---|---|
| `systemPrompt` | `system` |
| `messages`: text, and images in user messages | `messages` |
| `maxTokens` (required) | `max_tokens`, at most `sampling.max_tokens` |
| `temperature` | `temperature` |
| `stopSequences` (at most 16) | `stop` |
| `metadata`, `modelPreferences`, `includeContext` | dropped: they are advice, and you choose the model |

- An image becomes `{"type": "image", "source": {"type": "base64", "media_type", "data"}}`, in its place among the text.
  The role then needs a provider that declares the chat feature `image`.
- These fail the call with `sampling_unsupported`: `tools` or `toolChoice`; audio, tool use or tool results; an image in
  an assistant message, or of another type than PNG, JPEG, GIF or WebP; more than 16 stop sequences.
- Image data that is not base64 is a malformed request.

The server gets this answer, which names the role and never the model:

| Member | Value |
|---|---|
| `role` | `assistant` |
| `content` | `{"type": "text", "text": ...}` |
| `model` | `reins:<role>` |
| `stopReason` | `endTurn` for `end`, `maxTokens` for `max_tokens`, `stopSequence` for `stop_sequence`, `refusal` for `refusal` |

## Errors

The codes below reach the controller as they are. `reason` is `data.reason`. An error of a server's tool has
`data.server` and `data.tool`, with four exceptions: `continuation_unknown` has only `data.server`; `cancelled`,
`deadline_exceeded` and `internal` have neither. The checks of the companion tool's own arguments have neither, too.

**The server answered:**

| What happened | Error |
|---|---|
| The result has `isError: true` | `tool_failed`, `data.content`, `data.structured`. The message holds the server's text, at most 2 KiB. |
| JSON-RPC error -32602 (bad arguments or unknown tool) | `validation_failed`, `data.stage` `input`, `data.rpc_error` |
| Another JSON-RPC error | `tool_failed`, `data.rpc_error` with `code`, `message` and `data` |
| A malformed answer | `tool_failed`, `data.cause` with the code `invalid_message` |
| `structuredContent` missing, or not what `outputSchema` says | `validation_failed`, `data.stage` `output`, `data.path` |

- An answer is malformed when, for example, it is not an object, `isError` is not a bool, a block misses a member, data
  is not base64, or `resultType` is unknown.
- The message of a JSON-RPC error is cut at 2 KiB. Its `data` is kept within `max_inline_bytes`. If it is larger, it is
  stored as a JSON artifact, named by `data.rpc_error.data_artifact`.

**Input requests:**

| What happened | Error |
|---|---|
| The controller has to answer | `tool_failed`, reason `input_required`, `data.continuation`, `data.expires_in_ms`, `data.input_requests` |
| A question that was not declared | `tool_failed`, reason `undeclared_input` |
| Sampling that cannot be passed on | `tool_failed`, reason `sampling_unsupported` |
| Too many rounds answered by the client | `tool_failed`, reason `input_rounds_exceeded`, `data.limit`, `data.bound` |
| Too many or too large questions | `tool_failed`, reason `input_requests_too_large` |
| A continuation that cannot be used | `tool_failed`, reason `continuation_unknown`, not retryable |
| A response that was not asked for or does not fit | `validation_failed`, `data.stage` `input`, `data.path` |

**The server did not answer:**

| What happened | Error |
|---|---|
| The deadline passed | `deadline_exceeded` |
| The call was cancelled | `cancelled` |
| The server exited, and the tool is not idempotent | `unknown_outcome` |
| The server exited twice, and the tool is idempotent | `tool_failed`, reason `server_exited`, retryable |
| The server cannot be started or reached; nothing was sent | `tool_failed`, reason `server_unavailable`, retryable |
| The server was stopped (`McpServer::stop`) | `internal` |

**HTTP only:**

| What happened | Error |
|---|---|
| Status 401 or 403 | `tool_failed`, reason `unauthorized`, `data.status`. The message never holds the token. |
| Another status, or a redirect | `tool_failed`, reason `http_status`, `data.status`. Retryable for a 5xx when the tool is idempotent. |
| An answer over `max_response_bytes` | `tool_failed`, reason `response_too_large`, `data.limit`, `data.bound` `mcp.http.max_response_bytes` |
| Another content type than JSON or an event stream, or a body that is not JSON | `tool_failed`, `data.cause` with the code `invalid_message` |
| An argument that cannot be sent as a [header](#requests); nothing was sent | `validation_failed`, `data.stage` `input`, `data.path` |

A failed `McpServer::start` returns a `StartError` with a message. For a server that exits while it starts, as with a
wrong path of a script in `command`, it says the exit status or the signal that ended it:

```text
the MCP server docs exited during initialize (exit status: 2); its standard error went to the diagnostics
```

The message never quotes the standard error, which may hold secrets. Read it in the diagnostic lines: they go to
`McpOptions::diagnostics`, and the runtime writes them with `--log`. When nothing takes them, the message says that the
standard error was discarded.

## Server processes

A server with `command` is one process, shared by all calls. Client and server exchange one JSON-RPC message per line
over its standard input and output. Calls run at the same time and are matched by their request ID. The arguments are
passed as they are, without a shell.

A server with `url` has no process: see [servers over HTTP](#servers-over-http).

### Environment

A server gets the variables of this list that the caller has (`ENV_BASELINE`), and what `env` adds. Nothing else is
passed on, so a credential reaches a server only through `env`.

- Everywhere: `PATH`, `HOME`, `LANG`, `LC_ALL`, `TZ`, `TMPDIR`
- On Windows also: `SystemRoot`, `PATHEXT`, `TEMP`, `TMP`, `USERPROFILE`

### Stopping

On Unix, a server leads a process group of its own. `McpServer::stop` closes its standard input, waits `stop_ms`, sends
SIGTERM to the group, waits `stop_ms` again, then sends SIGKILL. A server that exits by itself, or closes its output,
has what is left of its group ended in the same way. Dropping the last reference to an `McpServer` kills the server at
once.

### Launcher

With `McpOptions::launcher`, the command line is
`<launcher program> <launcher args>... <server program> <server args>...`. The runtime passes the [launcher of
`reins-tools`](tools.md#running-commands), `reins_tools::launch`. It

- applies the resource limits: address space, CPU seconds, open files and file size, each as soft and hard limit;
- stays, and kills the server's group when the runtime is gone, however it ended. It looks for its parent every 100 ms;
- ends the way the server ended.

A program that is not executable is refused before the launcher starts, as it would be without one. `McpServer::pid` is
the launcher's process ID then.

Such a launcher leads the server's group and has no handler for SIGTERM. The adapter needs two functions to stop what
it started, and calls both with the launcher's process ID:

- `terminate` sends SIGTERM to the group, but not to the launcher (`reins_tools::launch::terminate_program`). So the
  server has its `stop_ms` after SIGTERM. Without it, the launcher ends at once and the server is killed.
- `end_descendants` is called before the group is killed (`reins_tools::launch::end_descendants`). It ends what the
  server started in a session or group of its own. Without it, those processes stay.

With the runtime's launcher, this is so on Linux. On macOS the launcher gets the SIGTERM too, so the server is killed
right after it, and a process that left the group can stay.

### Windows

- **Without a launcher**, each server is put into a job object right after it started, and stopping or dropping the
  server ends its whole process tree. A process that the server starts before it is in the job escapes. If no job can be
  made, only the server itself is ended.
- **With the launcher**, there is no such gap: the launcher has a job of its own.
- The runtime refuses resource limits (`workers.limits`, `tools.limits`) on Windows.

### Restarts

A server that exited or was killed is started again at the next call, with a new probe, handshake and list of tools. The
number of restarts is not limited. Each start is bounded by `init_ms` and by the call's deadline. A call that was not
sent yet when the link ended is tried again, at most twice.

`McpServer::stop` ends a start in progress at once. The server cannot be started again after it.

### Servers that misbehave

A server is killed, and its calls end as if it had exited, when it

- exits, even while a process it started still holds its output open;
- stops reading its input;
- writes a line that is not a JSON-RPC message, is longer than 16 MiB, or is nested deeper than 128 levels (empty lines
  are ignored);
- keeps sending requests, in an older session, while more than 1 MiB of answers wait for it to read.

An answer that no call waits for, such as a repeated one, is dropped and reported. Method names and log fields that the
server sends are cut at 256 bytes, progress messages at 1 KiB.

## Servers over HTTP

A server with `url` speaks Streamable HTTP as MCP 2026-07-28 defines it. The older transport "HTTP+SSE" of 2024-11-05 is
not supported: such a server fails to start, and the message says to use stdio or Streamable HTTP.

### Requests

Every message is a POST to the URL, every request has a fresh JSON-RPC ID, and these are the headers. The last three
go to current servers only:

| Header | Value |
|---|---|
| `Content-Type` | `application/json` |
| `Accept` | `application/json, text/event-stream` |
| `User-Agent` | `reins-mcp/<version>` |
| `Authorization` | `Bearer <token>`, when `token` is set |
| `MCP-Protocol-Version` | the protocol version |
| `Mcp-Method` | the method of the request |
| `Mcp-Name` | the name of the tool, for a call |
| `Mcp-Param-<Name>` | the value of a parameter that the tool's input schema marks with `x-mcp-header` |

- **Encoding.** A value that is not visible ASCII, starts or ends with white space, or looks encoded already is sent as
  `=?base64?<base64 of its UTF-8>?=` (`encode_header_value`).
- **Parameters.** An absent or null parameter sends no header. An integer must be within ±(2^53−1). A value that cannot
  be sent fails the call with `validation_failed` before anything is sent.
- **`x-mcp-header`** must be a non-empty token, unique without regard to case, on an `integer`, `string` or `boolean`
  property that is reached through `properties` only: not through `items`, a composition, a conditional or `$ref`. A
  tool that breaks these rules is not offered. Servers over stdio may have the mark; it is ignored there.
- **Proxy.** A loopback URL is reached without a proxy, any other through the system's proxy.

### Answers

- An answer is one JSON body, or an event stream of notifications that ends with the response.
- An answer that ends without the response, or status 202, counts as a server that exited during the call.
- Giving up on a call (cancellation, deadline) closes the connection. For a server of the current version, that is the
  cancellation.
- A request of a current server on such a stream breaks the protocol. It is ignored, and the first eight are reported.
- A failed request's body is read, up to 64 KiB, for a JSON-RPC error to report.

### Token

The token goes to the URL and nowhere else. Redirects are never followed: a 3xx fails the call with `http_status`. The
token never appears in an error, a diagnostic or `Debug` output.

There is no OAuth sign-in. It needs a person in a browser, and Reins runs without one. A token of a service account
works.

### Older HTTP servers

Servers of 2025-03-26 to 2025-11-25 keep a session:

- The `Mcp-Session-Id` that the server sets goes on every later request. It must be 1 to 256 visible ASCII characters,
  otherwise the start fails. `MCP-Protocol-Version` carries the version both agreed on.
- Requests of the server on a stream (`ping`, `roots/list`) are answered with a POST, one at a time, before the stream
  is read further.
- A 404 to a request with the session ID means that the server ended the session and did not process the request. A new
  session is opened and the call is sent there, at most twice. After that it counts as a server that exited during the
  call.
- `McpServer::stop` ends the session with `DELETE`, within `stop_ms`, and does not insist.
- No GET stream is opened.

## Protocol versions

| Version | Constant | Transports |
|---|---|---|
| 2026-07-28 ("current") | `PROTOCOL_VERSION` | stdio, Streamable HTTP |
| 2025-11-25, 2025-06-18, 2025-03-26 ("older") | `LEGACY_VERSIONS` | stdio, Streamable HTTP |
| 2024-11-05 ("older") | `LEGACY_VERSIONS` | stdio |

The current version was read at <https://modelcontextprotocol.io/specification/2026-07-28> and in the schema of the
[specification repository](https://github.com/modelcontextprotocol/modelcontextprotocol), `schema/2026-07-28/schema.ts`.
For the older ones, the pages of 2025-11-25 were read. The version was last checked against the index of the
specification on 2026-12-16. Drafts are not implemented before they are released.

### Current servers

There is no `initialize`. The client sends `server/discover` first, and the server's `supportedVersions` must include
2026-07-28. Every request carries in `_meta`:

| Member of `_meta` | Value |
|---|---|
| `io.modelcontextprotocol/protocolVersion` | `2026-07-28` |
| `io.modelcontextprotocol/clientInfo` | `{"name": "reins", "version": <version of the crate>}` |
| `io.modelcontextprotocol/clientCapabilities` | `roots: {}`, `sampling: {}` and `elicitation: {"form": {}, "url": {}}`, each when it is configured |

### Older servers

The client sends `initialize`, asks for 2025-11-25, accepts any older version in the answer, and sends
`notifications/initialized`. Another version fails the start. It declares `{"roots": {}}` when `roots` is set and
nothing else: sampling and elicitation are never declared to an older server.

### How the version is found

The client sends `server/discover` and looks at the answer:

| Answer | What the client does |
|---|---|
| A result, or one of the errors -32020, -32021, -32022 | It is a current server. `initialize` is never sent. The start fails after such an error, without 2026-07-28 in `supportedVersions`, or without `capabilities`. |
| Another JSON-RPC error, a malformed response, or none within `probe_ms` | It is an older server: `initialize`. |
| stdio: the server exits | It is an older server, and it is started again. |
| HTTP: status 404 with the JSON-RPC error -32601 | It is a current server without `server/discover`. |
| HTTP: status 400, 404 or 405 without an error of a current server | It is an older server: `initialize`. |
| HTTP: a stream that ends without a response | It is an older server: `initialize`. |
| HTTP: any other status, such as 401, 403, a redirect or 5xx, or another content type | The start fails. |

### Listing

- `tools/list` is read page by page, when the server declares the `tools` capability.
- The start fails after 1000 pages, or when a cursor repeats.
- It also fails for more than 1024 tools, or tools that take more than 16 MiB over all pages.
- `init_ms` and `McpServer::stop` also bound the checking of the schemas.
- The list is read at every start of the process or link. `notifications/tools/list_changed` is ignored.

### Calls

- A call is `tools/call` with `name`, `arguments` and `_meta.progressToken`, which is the request ID.
- `notifications/progress` becomes the engine's `tool.progress`, as `{"progress", "total"?, "message"?}`.
- A cancelled or late call sends `notifications/cancelled` with `requestId` and `reason`. Over HTTP to a current server,
  closing the connection says the same.
- A result has the `resultType` `complete` or none. With `input_required` it is an [input request](#input-requests).

### Messages nobody asked for

| Message | Older server | Current server |
|---|---|---|
| `ping` | answered with `{}` | not answered |
| `roots/list` | answered when `roots` is set, with the workspaces of the calls in flight | not answered |
| another request | "method not found" (-32601), and a diagnostic | not answered |
| `notifications/message` | a diagnostic: `log <level> <logger>: <data>` | the same |
| an answer with an unknown ID | dropped, and a diagnostic | the same |
| a JSON-RPC batch | accepted only from a server of 2025-03-26 | a fault |

A current server over stdio must not send requests, and the client must not answer them. They are dropped as they
arrive, also before the version is known. The first eight are reported.

## Rust API

The crate needs Rust 1.88, with or without the feature `http`. The crate `reins` has it as `reins::mcp`, behind the
feature `mcp`.

| Item | What it is |
|---|---|
| `McpServer::new(name, config, options)` | A server. Nothing starts yet. Fails with `ConfigError { path, message }`. |
| `McpServer::start`, `stop` | Start it, unless it runs. End it for good. |
| `McpServer::tools`, `tool`, `companion` | The offered tools, one by its MCP name, and the companion tool, if there is one. |
| `McpServer::skipped` | The tools that are not offered: `SkippedTool { name, reason }`. |
| `McpServer::info` | What the handshake said: `ServerInfo { era, protocol_version, server, instructions }`. `era` is `Era::Modern` for a current server and `Era::Legacy` for an older one. |
| `McpServer::starts`, `pid` | How many times it was started, and its process ID (`None` over HTTP). |
| `McpServer::name`, `config`, `transport` | What it was made with. `Transport::Stdio` or `Transport::StreamableHttp`. |
| `McpTool` | A `reins_core::tool::Tool`, with `server()`, `mcp_name()`, `annotations()` and `definition()`: the entry as the server listed it. |
| `McpCompanion` | The companion tool, with `server()`. |
| `ServerConfig`, `ToolConfig`, `TokenSource`, `SamplingConfig` | The [server settings](#server-settings). `ServerConfig::check`, `effects_of`, `idempotent_of`, `input_rounds_or_default`, `has_companion`, `companion_effects`; `TokenSource::read`; `SamplingConfig::new(role)`. |
| `McpOptions`, `HttpOptions` | The [client options](#client-options): `with_launcher`, `with_diagnostics`, `with_environment`, `with_http`; `HttpOptions::clamped`. |
| `Launcher { program, args, terminate, end_descendants }`, `Diagnostics`, `EnvironmentSource` | The types of three options. |
| `StartError { message }` | Why a start failed. |
| `tool_name`, `split_tool_name` | `mcp.<server>.<tool>` from its parts, and back. |
| `companion_name`, `companion_server` | `mcp.<server>` from the server's name, and back. |
| `encode_header_value` | The encoding of [header values](#requests). |

Constants: `PROTOCOL_VERSION`, `LEGACY_VERSIONS`, `TOOL_PREFIX`, `ENV_BASELINE`, `MAX_URL_BYTES`, `MAX_TOKEN_BYTES`.
Each number of the settings and options has a `DEFAULT_` constant (`DEFAULT_INIT_MS`, `DEFAULT_CONTINUATIONS`, ...), and
each one with a range has the range under the same name without `DEFAULT_` (`CONTINUATIONS`, `HTTP_CONNECT_MS`, ...).

## Tests

```sh
cargo test -p reins-mcp
```

No MCP server from outside this repository is part of the tests. Everything runs offline against servers written in
Python, without other packages, in `adapters/mcp/tests/fixtures/`. The tests need `python3` and fail without it. With
`REINS_SKIP_PYTHON_TESTS=1` they are skipped instead. The first comment of each test file says what it covers.

## Limits

- **Tools only.** Resources, prompts, completion, `subscriptions/listen` and caching hints are not implemented.
- **HTTP.** OAuth, dynamic client registration, custom headers, client certificates and a GET stream are not
  implemented.
- **Input requests** work with servers of the current version only. Sampling passes on text and the images of user
  messages. Audio has no place in a chat request of Reins, and no tools are declared.
- **Continuations are in memory.** After a restart the script fails with `continuation_unknown`, and the tool must be
  called again.
- **Changes of the tool list** are seen when the server starts, not before.
- **No `ping` is sent.** A server that hangs is caught by the deadlines of its calls.

## Platforms

The tests run on Linux, Windows and macOS. The tests of the launcher need `/proc` and run on Linux only.
