# reins-models reference

This page covers the options, mappings, errors and recordings of the crate `reins-models`. Start with its
[README](../../adapters/models/README.md) if you only want to call a model.

- [What the crate contains](#what-the-crate-contains)
- [Roles, bindings and fallbacks](#roles-bindings-and-fallbacks)
- [Options](#options)
- [Keys and endpoints](#keys-and-endpoints)
- [Requests](#requests): [validation](#validation), [tool names](#tool-names), [structured
  answers](#structured-answers), [images and documents](#images-and-documents), [continuing a
  conversation](#continuing-a-conversation)
- [Streaming](#streaming)
- [Errors](#errors)
- [Retries, deadlines and cancellation](#retries-deadlines-and-cancellation)
- [Anthropic](#anthropic): [request](#anthropic-request), [answer](#anthropic-answer), [refusal
  fallbacks](#refusal-fallbacks), [usage and prices](#anthropic-usage-and-prices), [errors](#anthropic-errors)
- [OpenAI-compatible](#openai-compatible): [servers](#servers), [request](#openai-request), [answer](#openai-answer),
  [usage and prices](#openai-usage-and-prices), [errors](#openai-errors)
- [Recording and replay](#recording-and-replay)
- [Adding a provider](#adding-a-provider)
- [Tests](#tests): [wire recordings](#wire-recordings), [live tests](#live-tests)
- [Limits](#limits)

## What the crate contains

| Module | What it is |
|---|---|
| `anthropic` | `AnthropicProvider`: the Anthropic Messages API. Provider name `anthropic`. |
| `openai` | `OpenAiProvider`: OpenAI-compatible chat completions. Provider name `openai`. |
| `router` | `Router`, `Binding`, `Target`: bind roles to providers, with fallbacks. |
| `record` | `RecordingProvider`, `ReplayProvider`: record calls to JSON Lines and replay them. |
| `chat` | Helpers for the chat request: `parse_request`, `assistant_message`, `provider_input_schema`, `ToolNames`. |
| `chat` (features) | `FEATURES`, `media`, `Media`, `structured_schema`, `unwrap_structured`, `WRAPPED_MEMBER`. |
| `price` | `Price`, `cost`, and the built-in Anthropic price table (`anthropic_price`). |
| `env` | `Env` (where keys are read) and `Secret` (redaction). |
| `retry` | `RetryPolicy` and `Sleeper`. |
| `sse` | `SseParser`, an incremental parser for server-sent events. |
| (root) | `client_builder()`: the HTTP client builder the providers use. |

Both providers implement `reins_core::model::ModelProvider` for the [chat request of the
protocol](../../protocol/README.md#77-models-and-the-canonical-chat-shapes). They take a `ChatRequest`, stream the
answer, and return a `ChatOutput`. Whatever the common form cannot carry is kept in the output's `raw.anthropic` or
`raw.openai`.

## Roles, bindings and fallbacks

A *role* is the name by which a loop asks for a model. A *binding* says which provider, model and options answer it.

| Call | What it does |
|---|---|
| `Router::new()` | An empty router. |
| `Router::builtin()` | A router with the providers `anthropic` and `openai`, with their defaults. |
| `.provider(name, provider)` | Registers a provider under a name. |
| `.bind(role, Binding)` | Binds a role. `Binding::fallback(Target)` adds the next target to try. |
| `.validate()` | Checks the names, and that the provider of every target is registered. |
| `.models()` | The bindings in the shape of the run configuration's `models`. |
| `.apply_to(&mut AgentConfig)` | Adds the providers and the bindings to an agent. |
| `.register(EngineBuilder)` | Adds the providers to an engine. Put `.models()` into the run configuration yourself. |

Names have 1 to 128 characters of `A-Z a-z 0-9 _ . -`.

Install the bindings into the agent or the engine. Then each attempt is a call of its own, with its own events and its
own deadline. The next target is tried when one fails with `model_failed` or `deadline_exceeded`.

A `Router` is also a provider itself, for code that calls providers directly. It picks the binding by the call's role
and tries the targets in order, by the same rule, but not after a cancellation. If one target was tried, its error is
returned unchanged. If several failed, the error says how many and has the last one as `data.cause`. A router declares
the chat features that all its providers declare.

## Options

Options come from three places. Later ones win:

1. the provider, in code: `.option(member, value)`, `.base_url(..)`, `.model(..)` and so on;
2. the binding: `models.<role>.options` in the run configuration, or `Binding::option`;
3. the request: `options.anthropic` or `options.openai`. `.namespace(..)` changes that name for one provider.

Objects are merged member by member. Any other value replaces the earlier one. Options for another provider are ignored.

These members configure the provider and are never sent:

| Option | May be set by | Meaning |
|---|---|---|
| `base_url` | provider, binding | The endpoint: `http` or `https`, with a host, without user name or password. A trailing `/` is removed. |
| `api_key_env` | provider, binding | The name of the variable that holds the key. |
| `prices` | provider, binding | Prices by model, in US dollars per million tokens. See [prices](#anthropic-usage-and-prices). |
| `max_retries` | provider, binding, request | 0 to 10. Default 2. |
| `betas` | provider, binding, request | Anthropic only: beta names. The lists of all three places are joined. |

A request that sets `base_url`, `api_key_env` or `prices` is refused with `validation_failed`, stage `input`. The loop
that writes the request could otherwise send your key to its own server, or make its calls look free.

These members are written from the chat request, and options that set them are refused:

| Provider | Members |
|---|---|
| Anthropic | `model`, `messages`, `system`, `tools`, `max_tokens`, `stream`, `stop_sequences` |
| OpenAI-compatible | `model`, `messages`, `stream`, `tools` |

Every other member is copied into the request body as it is. For example, a run configuration can bind the role `coder`
like this:

```json
{
  "models": {
    "coder": {
      "provider": "anthropic",
      "model": "MODEL",
      "options": {"api_key_env": "TEAM_KEY", "max_retries": 4, "output_config": {"effort": "high"}},
      "fallback": [
        {"provider": "openai", "model": "MODEL", "options": {"base_url": "http://127.0.0.1:8000/v1"}}
      ]
    }
  }
}
```

A binding decides where the key goes. If you accept run configurations from people you trust less, check `base_url`,
`api_key_env` and `prices` in every binding before you start the run: the providers cannot tell one binding from
another. The runtime process checks `base_url` and `api_key_env` against its own settings, but not `prices`: [model
endpoints and keys](runtime.md#model-endpoints-and-keys).

## Keys and endpoints

| | Anthropic | OpenAI-compatible |
|---|---|---|
| Endpoint | `POST {base_url}/v1/messages` | `POST {base_url}/chat/completions` |
| Base URL | option, else `ANTHROPIC_BASE_URL`, else `https://api.anthropic.com` | option, required |
| Key with `api_key_env` | `x-api-key` from that variable | `authorization: Bearer` from that variable |
| Key without it | `x-api-key` from `ANTHROPIC_API_KEY`, else `authorization: Bearer` from `ANTHROPIC_AUTH_TOKEN` | none is sent |
| Model | binding, else `.model(..)`, else `claude-opus-5-5` | binding, else `.model(..)`, else refused |

- **Where keys are read.** Only from the environment of the process that makes the call, never from a configuration
  value or an argument. An empty variable counts as unset. `Env::from_pairs` replaces the environment in tests.
- **A missing key** fails the call with `model_failed`, `data.reason` `credentials` and `data.variable`. Nothing is
  sent.
- **Redaction.** The key is replaced by `[redacted]` in every error, delta and output. `Debug` output never shows
  values.
- **Redirects are not followed.** A redirected request keeps its headers, and `x-api-key` is not one that the HTTP
  client (`reqwest`) drops for another host. A 3xx answer fails the call with `data.reason` `redirect`, `data.status`
  and, for an absolute location, `data.location_host`. The path and query are not reported.

A client you pass with `.client(..)` should start from `reins_models::client_builder()`, to which you can add proxies,
timeouts and certificates. If you build one another way, set `redirect(reqwest::redirect::Policy::none())`. A client
that follows redirects can hand the key to a server you never named.

`client_builder()` allows 30 s to connect and has no overall timeout: a call lasts until its deadline. It uses the
system's certificates and the proxy variables `HTTPS_PROXY`, `HTTP_PROXY` and `NO_PROXY`.

## Requests

### Validation

The arguments of a call must be a valid `ChatRequest`. Anything else fails with `validation_failed` before any network
traffic: `data.stage` is `input` and `data.path` points at the wrong member. A problem with the configuration, such as a
bad `base_url` or a missing model, has the stage `config`.

A tool whose `input_schema` is `false` is refused at `/tools/<index>/input_schema`, because no call of it could be
valid. A schema of `true` is sent as `{"type": "object"}`.

Only the chat request is accepted. The example loops `one-pass` and `repair` of `reins-core` send `{"task": ...}`, so
these providers refuse them; use a scripted model there. The engine's default context builder keeps a chat request
valid: it adds the selected files to `system`.

### Tool names

Tool names may contain `.` and have up to 128 characters. Both APIs accept only `A-Z a-z 0-9 _ -`, at most 64.

- A name the API accepts is sent as it is.
- Otherwise each `.` becomes `_`: `workspace.read` is sent as `workspace_read`.
- If that is too long, or equal to another name in the request, the name becomes its first 55 characters, `_`, and 8
  hexadecimal digits of its SHA-256.

The names are taken from the request's `tools` and from the tool calls in its messages, so they map the same way on
every turn. Answers and deltas have the original names again. `raw` keeps the names the API used.

### Structured answers

`structured` (`name`, `description`, `schema`) asks for JSON that follows a schema. Both APIs need an object at the
root:

- A schema whose root says `"type": "object"` is used as it is.
- Any other schema `S` is wrapped as an object with one required member, `value`, of schema `S`. The `$defs`,
  `definitions` and `$schema` of `S` move to the root. The answer is unwrapped again.

The output has the answer in `structured`, and its `text` is empty. No text is streamed for such a call.

An answer that is not JSON, or lacks `value`, fails with `model_failed` and `data.reason` `no_structured_output`. The
error has `data.stop`, `data.provider_stop` and `data.usage`. It is not retried, but a fallback is tried.

The providers do not check the answer against the schema. The engine does, against your original schema.

### Images and documents

| Block | Accepted content |
|---|---|
| `image` | PNG, JPEG, GIF or WebP, as base64 |
| `document` | PDF as base64; plain text as a `text` source, or as base64 of UTF-8 text |

They may be in `user` messages, and images also inside a tool's result. These are refused with `validation_failed`,
stage `input`, before anything is sent:

- an image or document in an `assistant` message;
- a source the block does not accept, or a plain-text document that is not UTF-8;
- a source of type `artifact`. The engine replaces it with the bytes before the call, but a provider called directly
  cannot read artifacts.

Audio and other content are not part of the chat request. Send them in the provider's own form through `raw`.

Both providers declare the features `structured`, `image` and `document`. The engine sends a request that uses one only
to a provider that declares it.

### Continuing a conversation

Append `reins_models::chat::assistant_message(&output)` to the messages. Its `content` is the common form, and its `raw`
is the provider's own form. The same provider sends `raw` back in place of `content`, which keeps signed thinking blocks
and server-side content. Other providers ignore it.

A tool call whose arguments are not a JSON object, because the answer was cut or the model made a mistake, is still
returned, with `args: {}`. `raw.<provider>.invalid_tool_inputs` lists it as `index`, `id`, `name`, `error` and the text
(`partial_json` for Anthropic, `arguments` for OpenAI), cut to 2000 characters. `index` counts the content blocks of the
answer for Anthropic, and the tool calls for OpenAI. The call is kept so that it can get a result like any other. Check
that list, or validate the arguments as the engine does, before you run the tool.

## Streaming

Every request is streamed. The deltas are:

| Delta | When |
|---|---|
| `{"text": ...}` | A piece of text. Not for structured answers. |
| `{"tool_call": {"index", "id", "name"}}` | A tool call starts. |
| `{"tool_call": {"index", "args_delta"}}` | A piece of the JSON arguments of a tool call. |

`index` is the position of the call in the output's `tool_calls`, from 0. Reasoning is never streamed; it is kept in
`raw`.

Two cases for Anthropic:

- After a [refusal fallback](#refusal-fallbacks), the tool calls streamed before it are not in the output, and the calls
  after it are numbered from 0 again. Show the last announcement for each index.
- A tool call without an `id` cannot be answered. It is neither streamed nor in `tool_calls`; it stays in
  `raw.anthropic.content`.

## Errors

A failed call is `model_failed` with `data.provider` and `data.reason`. Where they are known it also has `data.status`,
`data.type` (the provider's error type), `data.error_code`, `data.request_id`, `data.retry_after_ms` and, once a request
was made, `data.attempts`.

| `data.reason` | When | `retryable` |
|---|---|---|
| `http_status` | The API answered with an error status. | true for 408, 409, 429 and 5xx, with the exceptions below |
| `redirect` | The API answered with a redirect. | false |
| `connection` | The request could not be sent, or the stream broke off. | true |
| `stream_error` | The API reported an error inside the stream. | true, unless its type is a permanent one |
| `malformed_stream` | An event is not JSON or is out of place. | true |
| `incomplete_stream` | The stream ended before the answer was complete. | true |
| `unexpected_response` | A successful answer that is not an event stream. | false |
| `no_structured_output` | The answer is not the JSON that was asked for. | false |
| `deadline` | The deadline passed. `data.cause` is a `deadline_exceeded` error with `deadline_ms`. | true |
| `credentials` | The key's variable is not set, or its value cannot be sent as a header. | false |
| `client` | The HTTP client could not be built. | false |
| `request`, `internal` | The request could not be put together, or the output could not be written as JSON. | false |

The exceptions and the permanent types are listed under [Anthropic errors](#anthropic-errors) and [OpenAI
errors](#openai-errors). A cancelled call fails with `cancelled`, a bad request or configuration with
`validation_failed`. At most 64 KiB of an error answer is read.

## Retries, deadlines and cancellation

A failed attempt is made again when all of these hold:

- the failure is retryable, or the answer has the header `x-should-retry: true`; `x-should-retry: false` prevents it;
- **no delta has been sent yet**, so output is never duplicated;
- fewer than `max_retries` retries were made (default 2);
- the pause ends before the deadline, and the server did not ask for more than 60 s.

The pause is what `retry-after-ms` or `retry-after` (in seconds; a date is ignored) asks for. Without them it is 500 ms,
doubled each time up to 8 s, less a random part of up to 25 %.

If any of this does not hold, the failure is returned, still marked `retryable`, and the engine or your loop decides.
`.retry(RetryPolicy { .. })` changes the numbers. `.sleeper(..)` and `.clock(..)` replace the timers in tests.

The deadline of a call covers all its attempts and pauses. When it passes, or when the call is cancelled, the connection
is closed and no more deltas are sent.

## Anthropic

`AnthropicProvider` has the provider name `anthropic` and speaks API version `2026-10-21`. Besides the key it sends
`content-type`, `accept: text/event-stream`, `anthropic-version` and, when there are betas, `anthropic-beta`.

### Anthropic request

| Chat request | Sent |
|---|---|
| model of the binding | `model`, exactly as given |
| `max_tokens` | `max_tokens`, else 64000 |
| `system` | `system`, unless it is blank |
| text | `{"type": "text", "text"}`, or a plain string |
| tool call | `{"type": "tool_use", "id", "name", "input"}` |
| tool result | `{"type": "tool_result", "tool_use_id", "content"?, "is_error"?}`, with its images inside `content` |
| image | `{"type": "image", "source": {"type": "base64", "media_type", "data"}}` |
| PDF | `{"type": "document", "source": {"type": "base64", ...}, "title"?}` |
| plain-text document | `{"type": "document", "source": {"type": "text", "media_type": "text/plain", "data"}, "title"?}` |
| `messages[i].raw.anthropic.content` | these blocks, in place of `content` |
| `tools[]` | `{"name", "description", "input_schema"}` |
| `stop` | `stop_sequences` |
| `structured` | `output_config.format`: `{"type": "json_schema", "schema"}` |
| (always) | `stream: true` |

**What is left out.** This API version refuses sampling parameters and forced tool use. The provider therefore drops
`temperature`, `top_p`, `top_k`, and a `tool_choice` of type `any` or `tool`. It lists what it dropped in
`raw.anthropic.omitted`.

**Thinking** is not requested unless your options set `thinking`. The depth of reasoning is the option
`{"output_config": {"effort": "high"}}`.

**Structured answers.** The format is added to the `output_config` of your options, so `effort` stays. A `format` of
your own is replaced and listed in `omitted` as `output_config.format`. An `output_config` that is not an object is
replaced and listed as `output_config`. The request's `description` becomes the root `description` of a schema that has
none.

The schema and the schemas inside it are adapted to what the API accepts (`anthropic::adapt_schema`):

- Every object gets `additionalProperties: false`.
- These keywords move into the `description` beside them, where the model can still read them: `minimum`, `maximum`,
  `exclusiveMinimum`, `exclusiveMaximum`, `multipleOf`, `minLength`, `maxLength`, `maxItems`, `minItems` above 1,
  `uniqueItems`, `contains`, `minContains`, `maxContains`, `minProperties`, `maxProperties`, and an
  `additionalProperties` other than `false`.
- A schema that refers to itself is sent as it is, and the API refuses it.

The model is thus held to a slightly different schema than yours. The engine checks the answer against yours. After a
[refusal fallback](#refusal-fallbacks), the answer is the text after the last `fallback` block.

**Blank text is never sent**, because the API refuses it:

- Text blocks that are empty or only white space are left out, also inside tool results and in `raw` content.
- A tool result with nothing left is sent without `content`.
- A message with nothing left is left out. The API joins consecutive turns of one role, so the conversation is the same.
  If an assistant turn is then last, the API reads it as a prefill, which some models refuse.
- A request with no message left fails with `validation_failed` at `/messages`.

### Anthropic answer

`text` is all text blocks joined. `tool_calls` are the `tool_use` blocks after the last `fallback` block.

| `stop_reason` | `stop` |
|---|---|
| `end_turn` | `end` |
| `tool_use` | `tool_calls` |
| `max_tokens` | `max_tokens` |
| `stop_sequence` | `stop_sequence` |
| `refusal` | `refusal`; the details are in `raw.anthropic.stop_details` |
| `pause_turn` | `end`; the API paused its own tool loop. Send the conversation again, with `raw`, to continue. |
| anything else | `end` |

`raw.anthropic` has `id`, `model`, `content`, `stop_reason`, `usage` and, when there is something to say,
`stop_sequence`, `stop_details`, `omitted`, `invalid_tool_inputs` and `unapplied_deltas`.

`content` holds every block as received, with its deltas applied: text, tool calls, thinking with its signature,
redacted thinking, fallbacks, server-side tools, and types the provider does not know.

How stream events are read:

| Event | Effect |
|---|---|
| `message_start` | ID, model, first usage |
| `content_block_start`, `content_block_stop` | A block of any type starts or ends. |
| `content_block_delta` | Extends the block: text, tool input, thinking, signature or citations. |
| (delta of an unknown type) | Its strings are appended to members of the same name, else kept in `unapplied_deltas`. |
| `message_delta` | Stop reason, stop sequence, stop details, usage so far |
| `message_stop` | The answer is complete. |
| `error` | The call fails. |
| `ping`, unknown events and members | ignored |

### Refusal fallbacks

A model's safety checks can refuse a request that another model would answer. For the models below, the provider asks
the API to try such a request again on a model that the API chooses, inside the same answer:

`claude-opus-5-5`, `claude-fable-5-2`, `claude-fable-5-1`, `claude-opus-5`, `claude-sonnet-5-5`

It sends `fallbacks: "default"` and the beta `server-side-fallback-2026-07-01`, unless your options already name a beta
that starts with `server-side-fallback-`.

- **Billing.** Each attempt is billed at the rate of its own model. `usage` and `cost_usd` are the sum, with the refused
  attempt.
- **Turn it off** with the option `fallbacks` set to `false` or `null`. Any other value, such as a list of models, is
  sent as it is, with the beta.

After a fallback, `raw.anthropic.content` holds the refused attempt's text, a `fallback` block that names both models,
and the second model's content. `text` joins the text of both.

When such content is sent back, the API's rule is applied. Before the last `fallback` block only text, `fallback`
blocks, and server-side tool calls that have their result are kept. Thinking, tool calls, server-side calls without a
result and unknown blocks are dropped.

### Anthropic usage and prices

| Usage | Comes from |
|---|---|
| `input_tokens` | `input_tokens` |
| `output_tokens` | `output_tokens` |
| `cache_read_tokens` | `cache_read_input_tokens` |
| `cache_write_tokens` | `cache_creation_input_tokens` |
| `reasoning_tokens` | `output_tokens_details.thinking_tokens` |

When the API reports `usage.iterations`, tokens and cost are the sum over them, each at the price of its own model.

The built-in prices, in US dollars per million tokens (Anthropic's own API, standard speed):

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
| `claude-haiku-5-5`, prompts up to 100,000 tokens | 0.10 | 0.50 | 0.01 |
| `claude-haiku-5-5`, longer prompts | 0.50 | 2.50 | 0.05 |
| `claude-haiku-4-5` | 1 | 5 | 0.10 |

- Without a price of their own, cache reads cost 0.1 × the input price, five-minute cache writes 1.25 ×, and one-hour
  cache writes 2 ×.
- Fast mode (`usage.speed` is `fast`) costs twice as much.
- A model without a price reports tokens but no `cost_usd`.

Set a price in code with `.price(model, Price::new(input, output).with_cache_read(..))`, or with the option `prices`. In
the option, `input` and `output` are required, `cache_read`, `cache_write`, `cache_write_1h` and `long_context` are
optional, and any other member is refused.

`long_context`, in code `Price::with_long_context`, is a second price for long prompts. It applies to the whole request
when the prompt, with the tokens read from and written to a cache, has more than `threshold_tokens` tokens. Its three
members are required. Cache tokens of such a request cost the adapter's multiple of the `input` in `long_context`,
whatever `cache_read` says.

```json
{
  "prices": {
    "MODEL": {
      "input": 3,
      "output": 15,
      "cache_read": 0.3,
      "long_context": {"threshold_tokens": 200000, "input": 6, "output": 22.5}
    }
  }
}
```

### Anthropic errors

| Answer | Retried |
|---|---|
| 400, 401, 402, 403, 404, 413 | no |
| 408, 409, 429, 5xx (also 529), no connection | yes |
| 429 with the error code `enforced_spend_limit_reached` | no: waiting does not lift a spending limit |
| `error` event in the stream | yes, unless its type is one of those below |

The permanent types are `invalid_request_error`, `authentication_error`, `billing_error`, `permission_error`,
`not_found_error` and `request_too_large`. `data.request_id` comes from the error body, else from the header
`request-id`.

## OpenAI-compatible

`OpenAiProvider` has the provider name `openai`. It speaks one format: the streamed Chat Completions API, with tools in
their `function` form.

### Servers

It is meant for:

- OpenAI's own API, `https://api.openai.com/v1`;
- local servers with that API under a `/v1` URL, such as vLLM, llama.cpp's `llama-server`, Ollama
  (`http://127.0.0.1:11434/v1`), LM Studio and SGLang. They need no key: leave `api_key_env` out;
- hosted gateways and providers with the same API and a bearer key.

It does not support OpenAI's Responses API or the old Completions API, Azure URLs that need an `api-version` parameter
or an `api-key` header, or a server's own API such as Ollama's `/api/chat`.

A server must accept the body below, including `stream_options`, and stream chunks. Tools also need a model and a server
that support them. The tests use a local mock of the format: none of the servers named here has been tried.

### OpenAI request

| Chat request | Sent |
|---|---|
| model of the binding | `model` |
| `system` | the first message, `{"role": "system", "content"}` |
| text | a string; several text blocks are joined with a blank line, and blank ones are left out |
| tool call | `tool_calls: [{"id", "type": "function", "function": {"name", "arguments"}}]`, with `arguments` as JSON text |
| tool result | `{"role": "tool", "tool_call_id", "content"}`, its texts joined with a line feed |
| image | `{"type": "image_url", "image_url": {"url": "data:<type>;base64,<data>"}}` |
| PDF | `{"type": "file", "file": {"filename", "file_data": "data:application/pdf;base64,<data>"}}` |
| plain-text document | a text part, after its title and a blank line |
| `messages[i].raw.openai.message` | that message, exactly |
| `tools[]` | `{"type": "function", "function": {"name", "description", "parameters"}}` |
| `max_tokens`, `temperature`, `stop` | the same names; they win over your options |
| `structured` | `response_format` of type `json_schema`, with `strict: false`; it replaces one in your options |
| (always) | `stream: true`, `stream_options: {"include_usage": true}`; options may add members to the second |

Details:

- **Content with images or documents** is an array of parts in the order of the blocks. Otherwise it is one string.
- **A message with no text** has the content `""`. An assistant message with only tool calls has `null`. A message with
  only tool results adds no user message.
- **Tool results come first**, before the text of the same message: the API wants them right after the assistant
  message. They carry text only. Images of a result go into the user message that follows, after a line that names the
  tool call. `is_error` has no counterpart and is not sent.
- **A PDF** is named by its title, else `document.pdf`.
- **`max_completion_tokens`.** For a server that wants it in place of `max_tokens`, leave `max_tokens` out of the
  request and set the other in your options. Options such as `seed` or `reasoning_effort` are copied into the body.
- **Structured answers** are asked for with the request's `name`, adapted like a [tool name](#tool-names), its
  `description` and its schema.
- **`strict` is `false`** because strict mode accepts only part of JSON Schema. The engine checks the answer against the
  whole schema. A server without this `response_format` ignores or refuses it.

### OpenAI answer

Only the first choice is read.

| In the stream | Effect |
|---|---|
| `delta.content` | text |
| `delta.tool_calls[]` | tool calls, put together by `index` |
| `delta.reasoning_content`, `delta.reasoning` | kept in `raw.openai.reasoning_content` |
| `delta.refusal` | kept in `raw.openai.refusal`, not streamed; `stop` is `refusal` when there is nothing else |
| `error` | The call fails. |
| `[DONE]` | The stream ends. |

A stream may end without `[DONE]` once it has sent a `finish_reason`. Without a `finish_reason` it is
`incomplete_stream`, even if `[DONE]` came: it cannot be told apart from an answer that was cut.

| `finish_reason` | `stop` |
|---|---|
| `stop` | `end` |
| `tool_calls`, `function_call` | `tool_calls` |
| `length` | `max_tokens` |
| `content_filter` | `refusal` |
| anything else | `end` |

`raw.openai` has `id`, `model`, `message`, `finish_reason`, `usage` and, when present, `system_fingerprint`,
`reasoning_content`, `refusal` and `invalid_tool_inputs`. `message` is the assistant message exactly as it must be sent
back.

### OpenAI usage and prices

| Usage | Comes from |
|---|---|
| `input_tokens` | `prompt_tokens` less the cached tokens |
| `cache_read_tokens` | `prompt_tokens_details.cached_tokens` |
| `output_tokens` | `completion_tokens` |
| `reasoning_tokens` | `completion_tokens_details.reasoning_tokens` |

A server that reports no usage gives zeros. There are no built-in prices: `cost_usd` is reported only for a model that
has a price from `.price(..)` or `prices`. Cached tokens cost the same as input unless you say otherwise.

### OpenAI errors

Statuses are retried as for Anthropic. An error whose `type` or `code` is one of these is never retried, whether it
comes with a 429 or inside the stream:

`invalid_request_error`, `authentication_error`, `permission_error`, `not_found_error`, `insufficient_quota`,
`invalid_api_key`, `context_length_exceeded`

`data.request_id` comes from the header `x-request-id`, else `request-id`.

## Recording and replay

`RecordingProvider` wraps any provider and records each finished call. `ReplayProvider` answers from a recording, with
the same deltas and the same result, without a network, a clock or a key.

| Call | What it does |
|---|---|
| `RecordingProvider::new(inner)` | Records in memory: `.recordings()`, `.to_jsonl()`. |
| `RecordingProvider::to_file(inner, path)` | Also appends one line per call to a file. A failed write does not fail the call. |
| `.replay()` | A replay of what was recorded so far, with the features of the inner provider. |
| `ReplayProvider::from_file(path)`, `from_jsonl(text)` | Reads a recording. Blank lines are skipped. |
| `.sequential()` | Ignores the requests and answers in the order of the file. |
| `.with_features(set)` | Declares chat features, for example `chat::FEATURES`. |
| `.unused()` | How many recordings no call has used. |

**Format.** One JSON object per line. This one is broken over several lines to be readable:

```json
{"v": 1, "key": "sha256:0f1886e68ebede98f965d69cfad8b32515e0e876f7c4e0dab1f856376991c718",
 "role": "coder", "provider": "anthropic", "model": "recorded-model",
 "args": {"messages": [{"role": "user", "content": "Say hello."}]}, "options": {"max_retries": 1},
 "deltas": [{"text": "Hello."}],
 "value": {"text": "Hello.", "tool_calls": [], "stop": "end", "usage": {"input_tokens": 9, "output_tokens": 3}},
 "usage": {"input_tokens": 9, "output_tokens": 3}}
```

A failed call has `error` in place of `value` and `usage`. Cancelled calls are not recorded. A line with another `v` is
refused with its line number.

**Matching.** `key` is the SHA-256 of the canonical JSON (RFC 8785) of the call's `args`, `model`, `options` and
`provider` (`record::call_key`).

- The order of members does not matter, and the role is not part of the key.
- The provider's name is. `AgentConfig::models` registers a provider under the role's name, so use the same role, or the
  same provider name, for the replay.
- No options and empty options are different.
- Calls with the same key are answered in the recorded order, then with the last answer again. A call that is repeated
  after a restart thus gets the same answer. With `.sequential()` nothing repeats.
- A call without a recording fails with `model_failed`, `data.reason` `replay_miss` and `data.key`.

**Features.** A `RecordingProvider` declares the chat features of the provider inside it. A replay declares none unless
you set them, and the engine then refuses structured answers, images and documents. `.replay()` sets them for you.

**Privacy.** Recordings never contain keys, but they contain prompts and answers. Treat them like transcripts.

The runtime can use a recording as a provider with its setting `models.replay`: [settings](runtime.md#settings).
`coding/tests/recorded.rs` is an example: it replays a recording through the coding loop, while the tools, the checks
and the diff are real.

## Adding a provider

A provider can also live outside this crate:

- **In Rust**, implement `ModelProvider` from `reins-core`.
- **In another language**, a host serves one on its connection to the runtime: `servedModel` in TypeScript,
  `reins.served_model` in Python, `reins.ServedModel` with `Options.Models` in Go. A worker can serve one too. A role is
  bound to it by name, like any other. The protocol describes the call: [controllers and adapters served by the
  host](../../protocol/README.md#812-controllers-and-adapters-served-by-the-host).

The loop does not change when its provider does. The tests `bindings/python/tests/test_exit.py` and
`bindings/typescript/test/exit.test.ts` run the coding loop with a replay and then with a provider served by the test,
and expect the same result.

## Tests

`cargo test -p reins-models` runs everything against a mock server on 127.0.0.1. It needs no network, key or terminal.

### Wire recordings

`adapters/models/tests/wire/<provider>/<case>/` holds what a provider sent and what came back:

| File | Content |
|---|---|
| `request.json` | The request body, as canonical JSON, indented. |
| `response.sse` or `response.json` | The answer, as received. |
| `meta.json` | `source` (`synthetic` or `live`), `recorded`, `chat_request`, `options`, `expected`. |

`expected` has the output's `text`, `tool_calls`, `stop`, `usage`, `structured` and the number of deltas. Both providers
have the cases `text`, `tool_call`, `max_tokens`, `stop_sequence`, `refusal`, `unknown_event`, `structured` and `image`.

The test `wire_recordings_replay` makes each call again. The provider must send exactly `request.json` and return
`expected`, so a change of a mapping shows up as a difference.

`WireRecorder` in `tests/support/wire.rs` writes the cases. It is a proxy on 127.0.0.1 that keeps the bodies and never a
header. Before a case is written:

- every model becomes `recorded-model`, and IDs become `rec_<n>`;
- timestamps, fingerprints and organisation or project members are removed;
- a case is refused if it still holds a key, a bearer token, a word that starts with `sk-`, an e-mail address, the name
  of the model that was called, a word shaped like a model's name, or a body over 8 MiB.

Files are written under a temporary name and renamed. The tests refuse a committed case that breaks one of these rules,
so an edit by hand cannot bring a secret back.

The committed cases are synthetic: their answers come from the mock server. After you change them, write them again.
This sets the date in every `meta.json`, even when nothing else changes:

```sh
REINS_WIRE_WRITE=1 cargo test -p reins-models --test anthropic --test openai \
  -- --ignored write_synthetic_wire_cases
```

### Live tests

The live tests are ignored by default, and do nothing without their settings. Set `ANTHROPIC_API_KEY` or
`OPENAI_API_KEY` first. The OpenAI tests have no default model.

```sh
REINS_LIVE_ANTHROPIC=1 cargo test -p reins-models --test anthropic live_ -- --ignored

REINS_LIVE_OPENAI_BASE_URL=https://api.openai.com/v1 REINS_LIVE_OPENAI_MODEL=MODEL \
  REINS_LIVE_OPENAI_API_KEY_ENV=OPENAI_API_KEY \
  cargo test -p reins-models --test openai live_ -- --ignored
```

| Variable | Meaning |
|---|---|
| `REINS_LIVE_ANTHROPIC_MODEL` | Another Anthropic model than the default. |
| `REINS_LIVE_OPENAI_BASE_URL` | Any OpenAI-compatible server. |
| `REINS_LIVE_RECORD_DIR` | Also record the calls as wire cases under this directory. |

With `REINS_LIVE_RECORD_DIR`, the smoke test records its call as `<provider>/live_text`, and `live_wire_cases` sends the
request of every synthetic case and records it as `live_<case>`. The Anthropic tests then turn refusal fallbacks off, so
that the replay sends the same body. Copy the directories into `tests/wire/<provider>/` to replay them with the others.

## Limits

- **Neither provider has been run against a live API yet.**
- `temperature` and other sampling parameters are never sent to Anthropic.
- Structured answers from Anthropic use `output_config.format`, not a forced tool call, which current models refuse.
- `max_tokens` is 64000 by default for Anthropic. That is safe because answers are streamed; set it lower where an
  answer must stay short.
