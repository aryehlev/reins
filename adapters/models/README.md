# reins-models

Live model adapters for the Reins runtime. Each adapter implements
`reins_core::model::ModelProvider` for the canonical chat request of the protocol
(`protocol/README.md` section 7.7, `protocol/schema/model.schema.json`): it validates the call's
`args` as a `ChatRequest`, streams the provider's response, forwards `ChatDelta`s while it runs, and
returns a `ChatOutput` whose `raw.<provider>` member keeps everything the canonical form cannot
carry.

| Module | What it is |
|---|---|
| `anthropic` | `AnthropicProvider`: the Anthropic Messages API (provider name `anthropic`). |
| `openai` | `OpenAiProvider`: OpenAI-compatible chat completions (provider name `openai`). |
| `router` | `Router`, `Binding`, `Target`: bind roles to providers with fallbacks, install them into an `AgentConfig` or `EngineBuilder`. |
| `record` | `RecordingProvider`, `ReplayProvider`: record any provider's calls to JSON Lines, replay them without network access. |
| `chat` | `parse_request`, `assistant_message` (turn an output into the next assistant message), `provider_input_schema`, `ToolNames`; the chat features both adapters declare (`FEATURES`), `media` and `Media` (the bytes of an image or document block), `structured_schema`, `unwrap_structured` and `WRAPPED_MEMBER` (the schema a provider answers a structured request with). |
| `price` | `Price`, the built-in Anthropic price table, `cost`. |
| `env` | `Env` (where credentials are read), `Secret` (redaction). |
| `retry` | `RetryPolicy`, `Sleeper`. |
| `sse` | `SseParser`, an incremental server-sent events parser. |
| (root) | `client_builder()`: the HTTP client builder adapters use by default (no redirects); start custom clients from it. |

```rust
use std::sync::Arc;
use reins_core::agent::{Agent, AgentConfig, Task};
use reins_models::{Binding, Router, Target};
use serde_json::json;

let router = Router::builtin().bind(
    "coder",
    Binding::new("anthropic")
        .model("claude-opus-5-5")
        .option("output_config", json!({"effort": "high"}))
        .fallback(Target::new("openai").model("local-model")
            .option("base_url", json!("http://127.0.0.1:8000/v1"))),
);
let mut config = AgentConfig { controller: Arc::new(my_controller), ..AgentConfig::default() };
router.apply_to(&mut config)?;            // providers + bindings
let agent = Agent::new(config)?;
```

With an `EngineBuilder`, call `router.register(builder)` and put `router.models()?` into the run
configuration's `models`.

## Conventions both adapters follow

**Requests are validated first.** `args` must be a canonical `ChatRequest`; anything else fails
with `validation_failed`, `data.stage` `input` and `data.path` at the offending member, before any
network traffic. Configuration problems (a bad `base_url`, a missing model for `openai`) are
`validation_failed` with `data.stage` `config`.

**Options come in three layers**, later layers winning: the provider's construction defaults
(`.option(..)`, `.base_url(..)`, ...), the binding's options (`config.models.<role>.options`,
handed to the adapter as `ModelCall::options`, flat), and the request's
`args.options.<namespace>` (namespace `anthropic` or `openai`, configurable with `.namespace(..)`;
other namespaces are ignored). Objects merge member by member; anything else replaces.

* *Owned* members configure the adapter and are never sent: `base_url`, `api_key_env`,
  `max_retries` (0 to 10), `prices`, and for Anthropic `betas`.
* *Host settings* — `base_url`, `api_key_env`, `prices` — are accepted from the provider and the
  binding only. A request that sets one is refused (`validation_failed`, stage `input`): a
  controller could otherwise send the runtime's credential to a server of its choice, or price its
  calls at zero.
* *Reserved* members are written by the adapter from the canonical request and cannot be set
  through options: Anthropic `model`, `messages`, `system`, `tools`, `max_tokens`, `stream`,
  `stop_sequences`; OpenAI `model`, `messages`, `stream`, `tools`.
* Everything else is merged into the request body verbatim.

**Credentials come from the runtime's environment only** — never from configuration values or
arguments. Options name *variables* (`api_key_env`), never values. A missing credential fails
with `model_failed`, `retryable: false`, `data.reason` `credentials` and `data.variable` naming
the variable; no request is sent. The credential header is marked sensitive, and every error
message, error `data`, delta and output is scrubbed of the credential's value (replaced by
`[redacted]`) before it leaves the adapter. `Debug` output of providers and `Env` never contains
values. Tests use `Env::from_pairs`, so they never touch the process environment.

**Redirects are never followed.** A redirected request carries its headers along, and
`x-api-key` (the Anthropic credential header) is not among the headers `reqwest` drops when a
redirect leads to another host. The default client is built from `reins_models::client_builder()`,
which refuses redirects; a 3xx response fails the call with `model_failed`, `retryable: false`,
`data.reason` `redirect`, `data.status` and `data.location_host` (the host only: the location's
path and query are not reported). A custom client given with `.client(..)` should be built from
`client_builder()` too (add proxies, timeouts or certificates to it), or at least with
`redirect(reqwest::redirect::Policy::none())`: a client that follows redirects can hand the
credential to a server the configuration never named.

**Tool names.** Protocol tool names may contain `.` (`workspace.read`) and have up to 128
characters; both APIs accept only `A-Z a-z 0-9 _ -`, at most 64. A name the APIs accept is sent as
it is; otherwise each `.` becomes `_` (`workspace_read`), and when that is longer than 64 characters
or collides with another name of the request it becomes `<first 55 characters>_<8 hex digits of
its SHA-256>`. The table is built from the request's `tools` and the `tool_use` blocks of its
messages, so a conversation maps the same way on every turn. Tool calls and tool-call deltas carry
the protocol names again; `raw` keeps the provider's names (it is the provider's content).

**Streaming and deltas.** Both adapters always stream. Deltas are `ChatDelta`s: `{"text": …}` for
text, `{"tool_call": {"index", "id", "name"}}` when a tool call starts and
`{"tool_call": {"index", "args_delta"}}` for each fragment of its JSON arguments; `index` is the
call's position in the output's `tool_calls`, counted from 0. Two Anthropic cases: a server-side
refusal fallback supersedes the calls streamed before it (they are not in the output), so the
calls after the `fallback` block are numbered from 0 again and a host shows the last announcement
of each index; a `tool_use` block without an `id` cannot be answered, so it is neither streamed
nor in `tool_calls` (it stays in `raw.anthropic.content`). Reasoning text is never emitted as a
delta (it is kept in `raw`).

**Chat features** (protocol section 7.7). Both adapters declare `structured`, `image` and
`document` (`chat::FEATURES`, from `ModelProvider::chat_features`); the engine sends a request
that uses a feature only to a provider that declares it.

* *Structured output.* `ChatRequest.structured` (`name`, `description`, `schema`) asks for a JSON
  answer of that schema. Both APIs need an object as the answer: a schema whose root declares
  `"type": "object"` is sent as it is; any other schema `S` is wrapped as
  `{"type": "object", "properties": {"value": S}, "required": ["value"],
  "additionalProperties": false}` (with `S`'s `$defs`, `definitions` and `$schema` moved to the
  wrapper's root) and the answer is taken out of `value` (`chat::structured_schema`,
  `unwrap_structured`). The answer is parsed from the response's text; the output then carries it
  in `structured`, with `text` `""`. Its text is never streamed: a structured call emits no text
  deltas. An answer that is not JSON, or a wrapped answer without `value`, fails the call with
  `model_failed`, `data.reason` `no_structured_output`, `retryable: false` (a fallback binding is
  still tried), `data.stop` and `data.provider_stop` (what ended the answer: a refusal, the token
  limit) and `data.usage`. The adapters do not validate the answer against the schema: the engine
  does (section 7.7), against the whole canonical schema.
* *Images and documents.* `image` blocks (PNG, JPEG, GIF, WebP) and `document` blocks (PDF as
  base64, plain text as a `text` source or base64 of UTF-8 text) in `user` messages and inside
  `tool_result` content are sent in the API's form (below). Refused with `validation_failed`,
  stage `input`, before sending: such a block in an `assistant` message, an `artifact` source (the
  runtime replaces it with a `base64` source before the call; an adapter called directly cannot
  read artifacts), a source the block does not accept, and a plain-text document whose base64 is
  not UTF-8 (`chat::media`).

**Tool arguments that are not valid JSON.** The fragments of a tool call are parsed when the call
is complete. If they are not a JSON object (a truncated stream, a model error), the tool call is
still returned, with `args: {}`, and `raw.<provider>.invalid_tool_inputs` lists
`{index, id, name, error, partial_json | arguments}` (the text cut to 2000 characters). The call is
kept so that the conversation stays consistent (every `tool_use` gets its `tool_result`); a
controller should check `invalid_tool_inputs` (or validate the arguments against the tool's schema,
which the engine does) before running it.

**Errors.** Everything a provider reports becomes `model_failed` with `data.provider`,
`data.reason` and, where known, `data.status`, `data.type` (the provider's error type),
`data.error_code`, `data.request_id`, `data.retry_after_ms` and `data.attempts`.

| `data.reason` | When | `retryable` |
|---|---|---|
| `http_status` | the API answered with a status other than 2xx | 408, 409, 429, 5xx: true; others false (see below) |
| `redirect` | the API answered with a 3xx redirect, which is not followed (see above) | false |
| `connection` | the request could not be sent, or the stream broke off | true |
| `stream_error` | an error event inside a 200 stream | true, unless the error type is a permanent one |
| `malformed_stream` | an event is not JSON or breaks the event grammar | true |
| `incomplete_stream` | the body ended before the response was complete | true |
| `unexpected_response` | a 200 response that is not an event stream | false |
| `no_structured_output` | the request asked for `structured` and the answer is not JSON of the requested shape (see above) | false |
| `deadline` | the call's `deadline_ms` passed; `data.cause` is `deadline_exceeded` with `deadline_ms` | true |
| `credentials` | the credential variable is not set | false |
| `client` | the HTTP client could not be built | false |

A cancelled call returns `cancelled`. Invalid input is `validation_failed`: among others, a tool
whose `input_schema` is `false` (it accepts no arguments, so no call of it could be valid) is
refused with `data.path` `/tools/<index>/input_schema` in both adapters.

**Retries** (`RetryPolicy`, default `max_retries` 2): a failure is retried when it is retryable
— or when the response says `x-should-retry: true`, and never when it says `x-should-retry:
false` — **and no delta has been emitted yet**. Once a delta reached the host, the failure is
returned (`retryable: true` where it applies) so that the engine or the controller decides; the
adapter never duplicates output. The pause is `retry-after-ms`, else `retry-after` (seconds),
else exponential backoff from 500 ms (×2, at most 8 s) with up to 25 % jitter taken off. A
`retry-after` longer than 60 s, or a pause that would end past the deadline, ends the retries at
once. `.sleeper(..)` replaces the timer (the tests record the pauses instead of waiting).

**Deadline and cancellation.** The adapter enforces `ModelCall::deadline_ms` itself with the
provider's `Clock` (tests use `ManualClock`), across all attempts and pauses, and stops reading
when the `CancelToken` fires: the response body is dropped, which closes the connection, and no
further delta is sent.

## Anthropic (`AnthropicProvider`, provider `anthropic`)

**Endpoint.** `POST {base_url}/v1/messages`. `base_url` comes from the options (provider or
binding), else the variable `ANTHROPIC_BASE_URL`, else `https://api.anthropic.com`. It must be
`http` or `https`, have a host and no user info; a trailing `/` is removed.

**Headers.** `content-type: application/json`, `accept: text/event-stream`,
`anthropic-version: 2026-10-21`, and `anthropic-beta` with the betas of all layers (deduplicated,
comma-separated) plus the fallback beta when it applies.

**Credential.** `x-api-key` from the variable the options name with `api_key_env`; without
`api_key_env`, `x-api-key` from `ANTHROPIC_API_KEY`, else `authorization: Bearer` from
`ANTHROPIC_AUTH_TOKEN`.

**Body.**

| Canonical | Sent |
|---|---|
| binding `model` (else the provider's `.model(..)`, else `claude-opus-5-5`) | `model`, exactly as given (no date suffix is ever added) |
| `max_tokens` (else 64000) | `max_tokens` |
| — | `stream: true` |
| `system` | `system` (a string; left out when empty or white space only) |
| `messages[].content` string | `content` string |
| `text` block | `{"type": "text", "text"}` |
| `tool_use` block | `{"type": "tool_use", "id", "name", "input"}` |
| `tool_result` block | `{"type": "tool_result", "tool_use_id", "content"?, "is_error"?}`; its image blocks go into `content` as image blocks |
| `image` block | `{"type": "image", "source": {"type": "base64", "media_type", "data"}}` |
| `document` block | `{"type": "document", "source", "title"?}`; `source` is `{"type": "base64", "media_type": "application/pdf", "data"}` for a PDF, `{"type": "text", "media_type": "text/plain", "data"}` for plain text (base64 text is decoded) |
| `messages[i].raw.anthropic.content` | sent *instead of* `content` (see below) |
| `tools[]` | `{"name", "description", "input_schema"}` (a `true` schema becomes `{"type": "object"}`; a `false` schema is refused, see below) |
| `stop` | `stop_sequences` |
| `structured` | `output_config.format`: `{"type": "json_schema", "schema"}` (see below) |
| `temperature` | **never sent** |

API version `2026-10-21` rejects sampling parameters on every model, so `temperature` (canonical or
from options), `top_p` and `top_k` are dropped, and a `tool_choice` of type `any` or `tool` (which
current models reject) is dropped too; `auto` and `none` pass. Every dropped member is listed in
`raw.anthropic.omitted`. `thinking` is not sent unless the options set it; reasoning depth is
`output_config.effort`, passed through like any other option, for example
`{"output_config": {"effort": "high"}}`.

**Structured output** uses the API's structured outputs (`output_config.format`), merged into an
`output_config` of the options (`effort` stays; a `format` of the options is replaced and listed
in `raw.anthropic.omitted`). The schema is first wrapped where its root is not an object (see
Chat features), the request's `description` goes into its root `description` when it has none,
and then it is adapted to what the API accepts (`anthropic::adapt_schema`): every object schema
gets `additionalProperties: false`, and keywords the API does not support (`minimum`,
`maximum`, `exclusiveMinimum`, `exclusiveMaximum`, `multipleOf`, `minLength`, `maxLength`,
`maxItems`, `minItems` above 1, `uniqueItems`, `contains`, `minContains`, `maxContains`,
`minProperties`, `maxProperties`) move into the subschema's `description`, so the model still
reads them. The answer thus satisfies a narrower schema; the engine checks it against the
canonical one. The answer is the response's text after the last `fallback` block.

**Empty text is never sent.** The API refuses a text block whose text is empty (its `text` has a
minimum length of 1) and, as text of white space only, counts it as empty; an empty turn (an
assistant turn built from an output with no text and no tool call, a blank user string) would fail
the whole request. So the adapter leaves out every text block that is empty or white space only —
in canonical content, in the text parts of a tool result and in raw content echoed back — and a
string `content` that is. A tool result with no text left is sent without `content`, which the API
makes optional. A message with nothing left is left out: the API combines consecutive turns of one
role into one turn, so the conversation it sees is the same. (When that leaves an assistant turn
last, the API reads it as a prefill, which models without prefill refuse; the request was not
valid before either.) A request with no message left fails before sending with `validation_failed`
(`data.stage` `input`, `data.path` `/messages`).

**Refusal fallbacks.** For `claude-opus-5-5`, `claude-fable-5-2`, `claude-fable-5-1`,
`claude-opus-5` and `claude-sonnet-5-5` the adapter sends `fallbacks: "default"` and the beta
`server-side-fallback-2026-07-01`: when the model's safety classifiers decline, the API retries the
request on a fallback model it chooses by refusal category, inside the same response. Any value of
`fallbacks` in any layer of options turns the default off: `null` or `false` sends nothing, a list
such as `[{"model": "claude-opus-4-8"}]` is sent as it is (with the beta). **Billing:** the attempts
are billed separately, each at its own model's rates (`usage.iterations`); the adapter sums them,
so `usage` and `cost_usd` include the declined attempt.

After a fallback the content holds the declined attempt's text, a `fallback` block
(`{"type": "fallback", "from": {"model"}, "to": {"model"}}`) and the fallback model's content.
`text` concatenates all text blocks; `tool_calls` come only from `tool_use` blocks after the last
`fallback` block (earlier ones belong to the declined attempt).

**Raw and the round trip.** `ChatOutput.raw.anthropic` is
`{"id", "model", "content", "stop_reason", "stop_sequence"?, "stop_details"?, "usage",
"omitted"?, "invalid_tool_inputs"?, "unapplied_deltas"?}`; `content` has every block as received
(text, tool_use, thinking with its signature, redacted_thinking, fallback, server-tool blocks and
types the adapter does not know), with deltas applied. To continue a conversation, append
`reins_models::chat::assistant_message(&output)`: its `content` is the canonical form, its `raw`
the output's `raw`. When the adapter sends a message with `raw.anthropic.content`, it sends those
blocks instead of `content` — signed thinking blocks survive the round trip — leaving out empty
text blocks (see above) and applying the API's rule for fallbacks: before the last `fallback` block only `text`, `fallback` and server-tool
blocks that have their result are kept (`thinking`, `redacted_thinking`, `tool_use`, unpaired
server-tool blocks and unknown blocks are dropped). Other providers ignore `raw.anthropic`, and
this adapter ignores other providers' members.

**Stream decoding.** `message_start` (id, model, usage), `content_block_start` (blocks of every
type are kept), `content_block_delta` (`text_delta`, `input_json_delta`, `thinking_delta`,
`signature_delta`, `citations_delta`; a delta of an unknown type appends each string member to the
block's member of the same name when the block has one, otherwise it is kept in
`raw.anthropic.unapplied_deltas`), `content_block_stop`, `message_delta` (stop reason, stop
sequence, stop details, cumulative usage), `message_stop`, `ping`, and `error` (the call fails).
Unknown event types and members are ignored.

**Stop reasons.**

| `stop_reason` | `stop` |
|---|---|
| `end_turn` | `end` |
| `tool_use` | `tool_calls` |
| `max_tokens` | `max_tokens` |
| `stop_sequence` | `stop_sequence` |
| `refusal` | `refusal` (`stop_details` in `raw`) |
| `pause_turn` | `end` — a server-side tool loop paused; send the conversation (with `raw`) again to continue |
| anything else | `end` |

The original is always in `raw.anthropic.stop_reason`.

**Usage and cost.** `input_tokens` ← `input_tokens`, `output_tokens` ← `output_tokens`,
`cache_read_tokens` ← `cache_read_input_tokens`, `cache_write_tokens` ←
`cache_creation_input_tokens`, `reasoning_tokens` ← `output_tokens_details.thinking_tokens`. With
`usage.iterations`, counts and cost are summed over the iterations, each priced at its own model.
Prices in US dollars per million tokens (first-party API, standard speed):

| Model | Input | Output | Cache read |
|---|---|---|---|
| `claude-fable-5-2`, `claude-mythos-5-2` | 8 | 40 | 0.20 |
| `claude-fable-5-1`, `claude-mythos-5-1` | 10 | 50 | 0.25 |
| `claude-fable-5`, `claude-mythos-5` | 10 | 50 | 1.00 |
| `claude-opus-5-5` | 4 | 20 | 0.20 |
| `claude-opus-5`, `claude-opus-4-8`, `claude-opus-4-7`, `claude-opus-4-6` | 5 | 25 | 0.50 |
| `claude-sonnet-5-5` | 2 | 10 | 0.10 |
| `claude-sonnet-5` | 2 | 10 | 0.20 |
| `claude-sonnet-4-6` | 3 | 15 | 0.30 |
| `claude-haiku-5-5` (prompts up to 100K tokens; 0.50 / 2.50 beyond) | 0.10 | 0.50 | 0.01 |
| `claude-haiku-4-5` | 1 | 5 | 0.10 |

Cache reads default to 10 % of the input price, 5-minute cache writes to 1.25× and 1-hour cache
writes (`cache_creation.ephemeral_1h_input_tokens`) to 2× the input price. Fast mode
(`usage.speed: "fast"`) is priced at twice the standard rates. Override or add prices with
`.price(model, Price::new(input, output).with_cache_read(..))` or the option
`"prices": {"<model>": {"input": 3, "output": 15, "cache_read": 0.3}}`. A model without a price
reports no `cost_usd`.

**Errors.** `{"type": "error", "error": {"type", "message", "details"?}, "request_id"}` bodies are
read: 400 `invalid_request_error`, 401, 402, 403, 404, 413 are permanent; 408, 409, 429, 500, 504,
529 and connection failures are retried, except a 429 with `error.details.error_code`
`enforced_spend_limit_reached` (a spend cap: waiting does not help). The request ID comes from
the body or the `request-id` header. A stream `error` event is retryable unless its type is
`invalid_request_error`, `authentication_error`, `billing_error`, `permission_error`,
`not_found_error` or `request_too_large`.

## OpenAI-compatible (`OpenAiProvider`, provider `openai`)

**Endpoint.** `POST {base_url}/chat/completions`; `base_url` is required (provider or binding),
for example `https://api.openai.com/v1` or `http://127.0.0.1:8000/v1`. The model is required too
(binding, else `.model(..)`).

**Servers it targets.** One wire format: the OpenAI **Chat Completions** API, streamed (`POST
/chat/completions` with `stream: true`, server-sent `chat.completion.chunk` events), with tools in its
`function` form. That covers:

* OpenAI's own API (`https://api.openai.com/v1`);
* local inference servers that expose that endpoint under a `/v1` base URL, such as vLLM's
  OpenAI-compatible server, llama.cpp's `llama-server`, Ollama (`http://127.0.0.1:11434/v1`), LM Studio
  and SGLang (no credential: leave `api_key_env` out);
* hosted gateways and providers that offer the same endpoint with a bearer key.

It does not target OpenAI's Responses API or the legacy Completions API, Azure OpenAI deployment URLs
that need an `api-version` query parameter or an `api-key` header, or any server's native API (for
example Ollama's `/api/chat`). A server is usable when it accepts the body below (including
`stream_options`, which the adapter always sends) and streams chunks as described under
**Response**; tool calling also needs the served model and the server to support `tools`. The tests
run against a local mock that follows the OpenAI format (see Tests); no named server is exercised in
CI, and the opt-in live smoke test takes any `base_url`.

**Credential.** Optional: when `api_key_env` names a variable, `authorization: Bearer <value>`;
without `api_key_env` no credential is sent (local servers).

**Body.**

| Canonical | Sent |
|---|---|
| `system` | the first message, `{"role": "system", "content"}` |
| user / assistant string content | `{"role", "content"}` |
| user `text` blocks | one user message, the texts joined with a blank line; text blocks that are empty or white space only are left out first (in assistant messages too), so they add no blank separators and no empty user message after tool results. Without image and document blocks the adapter sends `content` as a string: a message with no text left keeps the string content `""` the chat API accepts for its role, an assistant message with tool calls only gets `content` `null` |
| user `image` and `document` blocks | `content` becomes an array of parts in block order: `{"type": "text", "text"}`, `{"type": "image_url", "image_url": {"url": "data:<media type>;base64,<data>"}}` for an image, `{"type": "file", "file": {"filename", "file_data": "data:application/pdf;base64,…"}}` for a PDF (`filename` the title, else `document.pdf`), and a `text` part for a plain-text document (its title and a blank line first, when it has one) |
| `tool_result` blocks | one `{"role": "tool", "tool_call_id", "content"}` message each, **before** the rest of the user message's text (the API wants tool messages right after the assistant message); text blocks of a result are joined with `\n`; `is_error` has no equivalent and is not sent. Tool messages carry text only: the images of a result go into the user message that follows the tool messages, after a `text` part naming the result's `tool_call_id` |
| assistant `tool_use` blocks | `tool_calls: [{"id", "type": "function", "function": {"name", "arguments": "<JSON text>"}}]`, `content` `null` when there is no text |
| `messages[i].raw.openai.message` | sent as that message, verbatim |
| `tools[]` | `{"type": "function", "function": {"name", "description", "parameters"}}` (a `true` schema becomes `{"type": "object"}`; a `false` schema is refused) |
| `max_tokens`, `temperature`, `stop` | the same names |
| `structured` | `response_format: {"type": "json_schema", "json_schema": {"name", "description"?, "schema", "strict": false}}` (`name` mapped like a tool name; the schema wrapped where its root is not an object, see Chat features); it replaces a `response_format` of the options |
| — | `stream: true`, `stream_options: {"include_usage": true}` (options may add members) |

Servers that want `max_completion_tokens` instead: leave `max_tokens` out of the request and put
`max_completion_tokens` in the options. Other options (`seed`, `reasoning_effort`, ...) are merged
into the body.

`strict` is `false` because strict mode accepts only a subset of JSON Schema (every property
required, no `additionalProperties` other than `false`); the engine checks the answer against the
whole schema instead.

**Response.** Only choice 0 is read. `delta.content` → text deltas; `delta.tool_calls[]` (by
`index`; `id` and `function.name` usually in the first fragment, `function.arguments` in pieces) →
tool-call deltas; `delta.reasoning_content` / `delta.reasoning` → `raw.openai.reasoning_content`;
`delta.refusal` → `raw.openai.refusal` (and `stop: refusal` when there is nothing else; the
refusal text is not streamed as a delta); a chunk
with an `error` member fails the call. The stream ends at `data: [DONE]`; a body that ends after a
`finish_reason` without `[DONE]` is accepted. A stream without a `finish_reason` is
`incomplete_stream` (retryable) whether it simply ends or sends `[DONE]`: a `[DONE]` with no chunk
before it, or after chunks but before any `finish_reason`, cannot be told apart from a cut answer.

| `finish_reason` | `stop` |
|---|---|
| `stop` | `end` |
| `tool_calls`, `function_call` | `tool_calls` |
| `length` | `max_tokens` |
| `content_filter` | `refusal` |
| anything else | `end` (original in `raw.openai.finish_reason`) |

`raw.openai` is `{"id", "model", "message", "finish_reason", "usage", "system_fingerprint"?,
"reasoning_content"?, "refusal"?, "invalid_tool_inputs"?}`, where `message` is the assistant message
exactly as it must be sent back (arguments as the text received).

**Usage** follows the protocol's convention, the same as Anthropic's: `input_tokens` =
`prompt_tokens` − `prompt_tokens_details.cached_tokens`, `cache_read_tokens` = the cached tokens,
`output_tokens` = `completion_tokens`, `reasoning_tokens` =
`completion_tokens_details.reasoning_tokens`. A server that sends no usage chunk yields zeros.
There is no built-in price table: `cost_usd` is reported only for models given a price (cache reads
default to the input price).

**Errors.** `{"error": {"message", "type", "code"}}` bodies; the same status classes as Anthropic,
except that a 429 whose type or code is `insufficient_quota` is not retried. Request ID from
`x-request-id`.

## Router

`Router::new()` (or `Router::builtin()`, which registers `anthropic` and `openai` with their
defaults), `.provider(name, Arc<dyn ModelProvider>)`, `.bind(role, Binding)`. `validate()` checks
that names are valid and every target's provider is registered. `models()` returns the bindings in
the protocol's shape (`BTreeMap<Name, ModelBinding>`), `apply_to(&mut AgentConfig)` adds providers
and bindings to an agent, `register(EngineBuilder)` adds the providers to an engine. Used as a
provider itself, a router declares the chat features its providers all declare
(`ChatFeatureSet::common`).

Prefer installing the bindings into the engine: each attempt (primary, then each fallback) is then
a call of its own with its own events and deadline. The router also implements `ModelProvider` for
direct calls: it picks the binding by `ModelCall::role`, calls the targets in order with their
provider, model, options and `attempt` number, and moves on when an attempt fails with
`model_failed` or `deadline_exceeded`. With several failed targets the error names how many failed
and carries the last one as `data.cause`.

## Recording and replay

`RecordingProvider::new(inner)` (in memory) or `RecordingProvider::to_file(inner, path)` (appends
one line per finished call) records every call of any provider; `ReplayProvider::from_file(path)`,
`from_jsonl(text)` or `recorder.replay()` answers calls from a recording with the same deltas and
the same outcome, without network access, timers or credentials. Each line:

```json
{"v": 1, "key": "sha256:…", "role": "coder", "provider": "anthropic", "model": "recorded-model",
 "args": {…}, "options": {…}, "deltas": [{"text": "…"}], "value": {…}, "usage": {…}}
```

A failed call has `"error": {…}` instead of `value` and `usage`. Calls that end `cancelled` are not
recorded. `key` is the SHA-256 of the canonical JSON (RFC 8785) of `{"args", "model", "options",
"provider"}` (`record::call_key`), so member order does not matter and the role does not take part.
A replay answers a call with the recordings of its key in recorded order, then the last one again
(a re-executed call gets the same answer); `.sequential()` ignores keys and answers in file order. A
call without a recording fails with `model_failed`, `data.reason` `replay_miss` and `data.key`.
Recordings never contain credentials (adapters redact them), but they do contain prompts and
outputs: treat them like transcripts.

A replay declares no chat features unless it is told the recorded provider's:
`recorder.replay()` declares those of the provider it wraps, `ReplayProvider::with_features(set)`
sets them (for example `chat::FEATURES`), so that the engine sends it structured and media
requests. `RecordingProvider` declares its inner provider's features.

`coding/tests/recorded.rs` replays such a recording (`coding/tests/fixtures/repair.jsonl`, model
`recorded-model`, temporary paths replaced by `<temporary>`) through the coding loop: the tools,
checks and verified diff run for real, only the model calls come from the file.

### Wire recordings

`tests/wire/<provider>/<case>/` holds what an adapter sent and what came back, one directory per
case:

* `request.json` — the request body the adapter sent, canonical JSON (members sorted, indented);
* `response.sse` (or `response.json`) — the response body as received;
* `meta.json` — `{"source": "synthetic" | "live", "recorded": "<date>", "chat_request",
  "options"?, "expected"}`, where `expected` holds the output's `text`, `tool_calls`, `stop`,
  `usage`, `structured` (when there is one) and the number of deltas.

Each provider has the cases `text`, `tool_call`, `max_tokens`, `stop_sequence`, `refusal`,
`unknown_event` (event types, blocks, deltas and chunk members the adapter does not know, SSE
comments), `structured` and `image`. `wire_recordings_replay` (in `tests/anthropic.rs` and
`tests/openai.rs`) calls the adapter with each case's `chat_request` and the model
`recorded-model` against a mock server answering with the recorded body, and asserts that the
adapter sent exactly `request.json` and produced `expected`: a change of the request mapping or of
the stream decoding shows up as a diff against a recording.

The recordings are written by `tests/support/wire.rs`: `WireRecorder` is a local proxy
(127.0.0.1) put between an adapter and a server that keeps both bodies and never a header;
`write_case` scrubs them (every `model` becomes `recorded-model`, response and message
identifiers become `rec_<n>`, timestamps, system fingerprints and organisation or project
members are removed) and refuses to write a case that holds an API key it was given, a bearer
token, a key-shaped string (`sk-` at the start of a word), an e-mail address, the model the
call was made with anywhere outside a scrubbed `model` member (in a text, another member or a
`data:` line that is not JSON), a word shaped like a provider's model identifier, or a body
over 8 MiB; files are written to a temporary name and renamed. `load_case` refuses a committed
case that holds any of these or that scrubbing would change, so a hand-edited recording cannot
bring one back (`wire_recordings_are_scrubbed`).

The committed cases are synthetic: the mock server's responses, written through the recorder.
After changing them, write them again with

```sh
REINS_WIRE_WRITE=1 cargo test -p reins-models --test anthropic --test openai \
  -- --ignored write_synthetic_wire_cases
```

Live cases come from the opt-in live tests: with `REINS_LIVE_RECORD_DIR=<dir>` set,
`live_smoke_test` records its call as `<dir>/<provider>/live_text`, and `live_wire_cases` sends
each synthetic case's `chat_request` to the live API and records it as `live_<case>` (the
Anthropic tests then turn refusal fallbacks off, so that the replay with `recorded-model` sends
the same body). Copied into `tests/wire/<provider>/`, they are replayed like the others.

## Providers served by a host

A provider need not live in this crate. A host serves one on its connection (protocol section 8.12:
`invoke` of `model:<name>`) with its binding: `servedModel` (TypeScript), `reins.served_model`
(Python) or `reins.ServedModel` and `Options.Models` (Go); a worker can serve one too. A run binds a
role to it by name like any built-in provider, so a loop does not change when its provider does:
the exit tests of the Python and TypeScript bindings (`bindings/python/tests/test_exit.py`,
`bindings/typescript/test/exit.test.ts`) run `coding.repair` with this crate's replay provider and
then, with nothing else changed, with a provider served by the test, and assert the same outcome.
This is the way to add a provider this crate does not have without a network test.

## Tests

`cargo test -p reins-models` runs everything against a local mock HTTP server
(`tests/support/mod.rs`, 127.0.0.1 only): request-body goldens, the stream split at every byte and
in random pieces, every stop and finish reason, usage and cost, every HTTP error class, retries and
backoff with `retry-after`, error events mid-stream, cancellation (the server sees the connection
close), deadlines with a manual clock, malformed streams, missing credentials, redaction, refused
redirects (the second host receives nothing), tool-call indexes around a fallback, the raw
round trip, empty and white-space-only text left out of every request (no empty text block or
content array is ever sent), structured requests (object and wrapped schemas, schema adaptation,
`no_structured_output`), image and document blocks (in tool results too), the chat features of
the adapters, the router and the recording providers, recording and replay, the wire recordings (replay, scrub,
the recorder), the router and an agent run through it. No test needs network access, a key or a
terminal.

Live tests are ignored by default, and do nothing without their settings:

```sh
REINS_LIVE_ANTHROPIC=1 ANTHROPIC_API_KEY=… \
  cargo test -p reins-models --test anthropic live_ -- --ignored
REINS_LIVE_OPENAI_BASE_URL=https://api.openai.com/v1 REINS_LIVE_OPENAI_MODEL=… \
  REINS_LIVE_OPENAI_API_KEY_ENV=OPENAI_API_KEY \
  cargo test -p reins-models --test openai live_ -- --ignored
```

`REINS_LIVE_ANTHROPIC_MODEL` picks another Anthropic model (default: the adapter's default
model). The OpenAI tests have no default model: without `REINS_LIVE_OPENAI_MODEL` they are
skipped. Add `REINS_LIVE_RECORD_DIR=<dir>` to record wire cases (see Wire recordings).

## Limits and decisions

* Only the canonical chat request is accepted. Arguments of another shape (for example the
  `{"task": …}` of the reference controllers `one-pass` and `repair`, whose arguments are pinned
  by the recorded exchanges of specification section 6.7) are refused with `validation_failed`;
  use a scripted provider for those, or a controller that builds chat requests. The engine's
  default context builder (`reins_core::context::WorkspaceFiles`) keeps a chat request canonical:
  it appends the selected files to `system`.
* Whoever writes a binding's options can point `base_url` at any server and name any variable in
  `api_key_env`. Bindings are host configuration; a host that accepts run configurations from
  less trusted parties must check `base_url`, `api_key_env` and `prices` in every binding before
  it calls `start` (the adapters cannot tell a trusted binding from another); requests can never
  set them. `reins-runtime` checks `base_url` and `api_key_env` for its hosts, in every binding of
  `anthropic` or `openai` (primary or fallback), and fails `start` with `denied` and `data.path`
  at the option otherwise (see [runtime/README.md](../../runtime/README.md)). A `base_url` must be
  listed in the runtime's `models.allow_endpoints` (empty by default; `data.reason`
  `endpoint_not_allowed`), and only the variables its entry lists may be sent there. Without
  `base_url`, `api_key_env` may name only the provider's own variable (`ANTHROPIC_API_KEY`,
  `OPENAI_API_KEY`) or one `models.allow_key_env` lists, so a configuration cannot send one
  provider's key to another (`data.reason` `key_env_not_allowed`). `base_url` is the only
  endpoint-changing option of both adapters; `prices` is not checked by the runtime.
* Images and documents go in the canonical `image` and `document` blocks (Chat features);
  other non-text content (audio, server-tool blocks) is not part of the canonical request: send it
  through `raw` (Anthropic) or as a verbatim `raw.openai.message`.
* Anthropic structured output uses the API's `output_config.format`, not a forced tool call
  (current models refuse a forced `tool_choice`); the schema is adapted (see Anthropic), so the
  model is held to a narrower schema than the canonical one, and the engine checks the answer
  against the canonical one. OpenAI-compatible servers get `strict: false`: a server that does
  not support `response_format` of type `json_schema` ignores or refuses it.
* `max_tokens` defaults to 64000 for Anthropic because calls always stream; lower it per request
  where output must stay short.
