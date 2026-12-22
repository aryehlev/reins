//! OpenAI-compatible chat completions (provider name `openai`).
//!
//! [`OpenAiProvider`] speaks the streaming `POST {base_url}/chat/completions` protocol that
//! OpenAI and many compatible servers (vLLM, llama.cpp, Ollama, LiteLLM, gateways) implement.
//! `docs/reference/models.md` documents every mapping; the summary:
//!
//! * **Endpoint and credentials.** `base_url` is required (provider or binding; never from a
//!   request). The credential is optional: when `api_key_env` names a variable, its value is
//!   sent as `authorization: Bearer`; a named variable that is not set fails the call.
//! * **Request.** `system` becomes the first `system` message; assistant `tool_use` blocks become
//!   `tool_calls` with JSON-encoded `arguments`; `tool_result` blocks become `tool` messages
//!   (sent before the rest of the user message's text); `tools` become `function` tools;
//!   `max_tokens`, `temperature` and `stop` pass through; `stream: true` with
//!   `stream_options.include_usage`. A message whose `raw.openai.message` is present is sent as
//!   exactly that message. Options under `args.options.openai` and the binding's options are merged
//!   into the body.
//! * **Response.** Text and tool-call fragments become deltas; `finish_reason` `stop` → `end`,
//!   `tool_calls` → `tool_calls`, `length` → `max_tokens`, `content_filter` → `refusal`, anything
//!   else → `end` (the original is kept in `raw.openai.finish_reason`). Usage is normalized to the
//!   protocol's convention: `input_tokens` excludes cached prompt tokens, which are reported as
//!   `cache_read_tokens`. A cost is reported only for models with a price.

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use reins_core::call::{CancelToken, DeltaSink};
use reins_core::model::{ModelCall, ModelOutput, ModelProvider};
use reins_core::time::{Clock, SystemClock};
use reins_protocol::common::{ChatFeature, ChatFeatureSet, ModelUsage};
use reins_protocol::model::{
    ChatOutput, ChatRequest, ContentBlock, Message, Role, StopReason, TextOr, ToolCall,
    ToolResultPart,
};
use reins_protocol::ErrorObject;
use reqwest::header::{HeaderMap, AUTHORIZATION};
use serde_json::{json, Map, Value};

use crate::chat::{
    self, media, parse_request, provider_input_schema, structured_schema, unwrap_structured, Media,
    ToolNames,
};
use crate::env::{Env, Secret};
use crate::options::{merge_member, Layer, Resolved, Rules};
use crate::price::{self, Price, Tokens, PLAIN_CACHE};
use crate::retry::{RetryPolicy, Sleeper, TokioSleeper};
use crate::sse::SseEvent;
use crate::transport::{self, excerpt, invalid, Decoder, Dialect, Emitter, Exchange, Failure};

/// The provider name, and the default namespace of options and `raw`.
pub const PROVIDER: &str = "openai";

const RULES: Rules = Rules {
    owned: &["base_url", "api_key_env", "max_retries", "prices"],
    host_only: &["base_url", "api_key_env", "prices"],
    reserved: &["model", "messages", "stream", "tools"],
};

/// Error types and codes of compatible servers that a retry cannot fix.
const PERMANENT_ERRORS: &[&str] = &[
    "invalid_request_error",
    "authentication_error",
    "permission_error",
    "not_found_error",
    "insufficient_quota",
    "invalid_api_key",
    "context_length_exceeded",
];

/// The model adapter for OpenAI-compatible chat completions.
#[derive(Clone)]
pub struct OpenAiProvider {
    namespace: String,
    model: Option<String>,
    defaults: Map<String, Value>,
    client: Result<reqwest::Client, String>,
    clock: Arc<dyn Clock>,
    sleeper: Arc<dyn Sleeper>,
    env: Env,
    retry: RetryPolicy,
}

impl std::fmt::Debug for OpenAiProvider {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("OpenAiProvider")
            .field("namespace", &self.namespace)
            .field("model", &self.model)
            .field("defaults", &self.defaults)
            .field("env", &self.env)
            .field("retry", &self.retry)
            .finish_non_exhaustive()
    }
}

impl Default for OpenAiProvider {
    fn default() -> Self {
        Self::new()
    }
}

/// A request ready to send: everything but the credential.
#[derive(Clone, Debug, PartialEq)]
pub struct Prepared {
    /// `{base_url}/chat/completions`.
    pub url: String,
    /// The headers, without the credential.
    pub headers: Vec<(String, String)>,
    /// The JSON body.
    pub body: Value,
    /// The model the request names.
    pub model: String,
    /// The variable named by `api_key_env`, when one is.
    pub api_key_env: Option<String>,
    /// `max_retries` from the options.
    pub max_retries: Option<u32>,
    /// Prices from the options, by model.
    pub prices: BTreeMap<String, Price>,
    /// The tool names of the request and the names sent for them.
    pub tool_names: ToolNames,
    /// `Some` when the request has `structured`: whether its schema was wrapped
    /// ([`chat::structured_schema`]), so that the answer is taken out of the wrapper.
    pub structured: Option<bool>,
}

impl OpenAiProvider {
    /// An adapter with the defaults: no endpoint (set one with [`base_url`](Self::base_url) or
    /// the binding's `base_url`), the process environment, the system clock, two retries.
    pub fn new() -> Self {
        Self {
            namespace: PROVIDER.to_owned(),
            model: None,
            defaults: Map::new(),
            client: crate::default_client(),
            clock: Arc::new(SystemClock),
            sleeper: Arc::new(TokioSleeper),
            env: Env::process(),
            retry: RetryPolicy::default(),
        }
    }

    /// Read options from `args.options.<namespace>` and put output under `raw.<namespace>`
    /// (default `openai`).
    #[must_use]
    pub fn namespace(mut self, namespace: impl Into<String>) -> Self {
        self.namespace = namespace.into();
        self
    }

    /// The model for bindings that name none. Without one, a binding must name the model.
    #[must_use]
    pub fn model(mut self, model: impl Into<String>) -> Self {
        self.model = Some(model.into());
        self
    }

    /// The endpoint, for example `https://api.openai.com/v1` or `http://localhost:8000/v1`;
    /// overridden by a binding's `base_url`.
    #[must_use]
    pub fn base_url(self, url: impl Into<String>) -> Self {
        self.option("base_url", Value::String(url.into()))
    }

    /// The variable to read the bearer token from, overridden by a binding's `api_key_env`.
    #[must_use]
    pub fn api_key_env(self, name: impl Into<String>) -> Self {
        self.option("api_key_env", Value::String(name.into()))
    }

    /// The price of a model; calls of models without a price report no cost.
    #[must_use]
    pub fn price(mut self, model: impl Into<String>, price: Price) -> Self {
        let prices = self
            .defaults
            .entry("prices")
            .or_insert_with(|| Value::Object(Map::new()));
        if let Value::Object(prices) = prices {
            prices.insert(model.into(), price.to_json());
        }
        self
    }

    /// A default option: an owned setting (`base_url`, `api_key_env`, `max_retries`, `prices`) or
    /// a member of the request body (for example `seed` or `reasoning_effort`).
    #[must_use]
    pub fn option(mut self, member: impl Into<String>, value: Value) -> Self {
        self.defaults.insert(member.into(), value);
        self
    }

    /// The HTTP client (for example one with a different proxy or timeout configuration). Build it
    /// from [`crate::client_builder`], or at least without following redirects: a client that
    /// follows them can carry the credential header to another server.
    #[must_use]
    pub fn client(mut self, client: reqwest::Client) -> Self {
        self.client = Ok(client);
        self
    }

    /// The clock that measures the call's deadline.
    #[must_use]
    pub fn clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }

    /// What waits between retries.
    #[must_use]
    pub fn sleeper(mut self, sleeper: Arc<dyn Sleeper>) -> Self {
        self.sleeper = sleeper;
        self
    }

    /// Where the credential is read.
    #[must_use]
    pub fn env(mut self, env: Env) -> Self {
        self.env = env;
        self
    }

    /// The retry policy; a binding's `max_retries` overrides its `max_retries`.
    #[must_use]
    pub fn retry(mut self, retry: RetryPolicy) -> Self {
        self.retry = retry;
        self
    }

    /// Build the request for `call` without sending it.
    pub fn prepare(&self, call: &ModelCall) -> Result<Prepared, ErrorObject> {
        let request = parse_request(&call.args)?;
        let mut resolved = Resolved::default();
        resolved.apply(Layer::Provider, &self.defaults, &RULES)?;
        if let Some(binding) = &call.options {
            resolved.apply(Layer::Binding, binding, &RULES)?;
        }
        if let Some(Value::Object(own)) = request
            .options
            .as_ref()
            .and_then(|options| options.get(&self.namespace))
        {
            resolved.apply(Layer::Request(&self.namespace), own, &RULES)?;
        }
        let base_url = resolved.base_url.take().ok_or_else(|| {
            invalid(
                "config",
                "/options/base_url",
                "the openai adapter needs an endpoint: set base_url on the provider or in the binding's options",
            )
        })?;
        let model = call
            .model
            .clone()
            .or_else(|| self.model.clone())
            .ok_or_else(|| {
                invalid(
                    "config",
                    "/model",
                    "the openai adapter needs a model: name it in the binding",
                )
            })?;

        let mut body = std::mem::take(&mut resolved.body);
        let mut stream_options = json!({"include_usage": true});
        if let Some(Value::Object(own)) = body.remove("stream_options") {
            for (member, value) in &own {
                if let Value::Object(target) = &mut stream_options {
                    merge_member(target, member, value);
                }
            }
        }
        let names = ToolNames::for_request(&request);
        body.insert("model".into(), Value::from(model.clone()));
        body.insert(
            "messages".into(),
            Value::Array(messages(&request, &self.namespace, &names)?),
        );
        body.insert("stream".into(), Value::Bool(true));
        body.insert("stream_options".into(), stream_options);
        if let Some(tools) = request.tools.as_ref().filter(|tools| !tools.is_empty()) {
            let tools = tools
                .iter()
                .enumerate()
                .map(|(index, tool)| {
                    Ok(json!({"type": "function", "function": {
                        "name": names.api(tool.name.as_str()),
                        "description": tool.description,
                        "parameters": provider_input_schema(index, &tool.input_schema)?,
                    }}))
                })
                .collect::<Result<Vec<Value>, ErrorObject>>()?;
            body.insert("tools".into(), Value::Array(tools));
        }
        if let Some(max_tokens) = request.max_tokens {
            body.insert("max_tokens".into(), Value::from(max_tokens));
        }
        if let Some(temperature) = request.temperature {
            body.insert("temperature".into(), Value::from(temperature));
        }
        if let Some(stop) = request.stop.as_ref().filter(|stop| !stop.is_empty()) {
            body.insert("stop".into(), json!(stop));
        }
        // `structured` replaces a `response_format` of the options.
        let structured = request.structured.as_ref().map(|structured| {
            let (schema, wrapped) = structured_schema(&structured.schema);
            let mut format = json!({
                "name": names.api(structured.name.as_str()),
                "schema": schema,
                "strict": false,
            });
            if let Some(description) = &structured.description {
                format["description"] = Value::from(description.clone());
            }
            body.insert(
                "response_format".into(),
                json!({"type": "json_schema", "json_schema": format}),
            );
            wrapped
        });
        Ok(Prepared {
            url: format!("{base_url}/chat/completions"),
            headers: vec![
                ("content-type".to_owned(), "application/json".to_owned()),
                ("accept".to_owned(), "text/event-stream".to_owned()),
            ],
            body: Value::Object(body),
            model,
            api_key_env: resolved.api_key_env,
            max_retries: resolved.max_retries,
            prices: resolved.prices,
            tool_names: names,
            structured,
        })
    }

    fn credential(&self, api_key_env: Option<&str>) -> Result<Option<Secret>, Failure> {
        let Some(name) = api_key_env else {
            return Ok(None);
        };
        match self.env.var(name) {
            Some(key) => Ok(Some(Secret::new(key, name))),
            None => {
                let mut failure = Failure::new(
                    "credentials",
                    format!("the environment variable {name}, named by api_key_env, is not set in the runtime's environment"),
                );
                failure.data.insert("variable".into(), Value::from(name));
                Err(failure)
            }
        }
    }
}

#[async_trait]
impl ModelProvider for OpenAiProvider {
    async fn call(
        &self,
        call: ModelCall,
        deltas: DeltaSink,
        cancel: CancelToken,
    ) -> Result<ModelOutput, ErrorObject> {
        let prepared = self.prepare(&call)?;
        let client = self.client.as_ref().map_err(|reason| {
            Failure::new(
                "client",
                format!("the HTTP client could not be built: {reason}"),
            )
            .into_error(PROVIDER, 0, None)
        })?;
        let secret = self
            .credential(prepared.api_key_env.as_deref())
            .map_err(|failure| failure.into_error(PROVIDER, 0, None))?;
        let headers = transport::headers(
            &prepared.headers,
            secret.as_ref().map(|secret| (AUTHORIZATION, secret)),
        )
        .map_err(|failure| failure.into_error(PROVIDER, 0, secret.as_ref()))?;
        let body = serde_json::to_vec(&prepared.body).map_err(|error| {
            Failure::new(
                "request",
                format!("the request could not be serialized: {error}"),
            )
            .into_error(PROVIDER, 0, secret.as_ref())
        })?;
        let dialect = OpenAiDialect {
            context: Arc::new(DecodeContext {
                namespace: self.namespace.clone(),
                requested_model: prepared.model.clone(),
                prices: prepared.prices.clone(),
                names: prepared.tool_names.clone(),
                structured: prepared.structured,
            }),
        };
        let retry = RetryPolicy {
            max_retries: prepared.max_retries.unwrap_or(self.retry.max_retries),
            ..self.retry
        };
        let url = prepared.url.clone();
        transport::run(
            Exchange {
                provider: PROVIDER,
                clock: self.clock.as_ref(),
                sleeper: self.sleeper.as_ref(),
                retry,
                secret: secret.as_ref(),
                deltas: &deltas,
                cancel: &cancel,
                deadline_ms: call.deadline_ms,
            },
            &dialect,
            || {
                client
                    .post(&url)
                    .headers(headers.clone())
                    .body(body.clone())
            },
        )
        .await
    }

    /// `structured`, `image` and `document` ([`chat::FEATURES`]).
    fn chat_features(&self) -> ChatFeatureSet {
        chat::FEATURES
    }
}

fn messages(
    request: &ChatRequest,
    namespace: &str,
    names: &ToolNames,
) -> Result<Vec<Value>, ErrorObject> {
    let mut out = Vec::new();
    if let Some(system) = &request.system {
        out.push(json!({"role": "system", "content": system}));
    }
    for (index, message) in request.messages.iter().enumerate() {
        if let Some(own) = message.raw.as_ref().and_then(|raw| raw.get(namespace)) {
            let path = format!("/messages/{index}/raw/{namespace}/message");
            let verbatim = own
                .get("message")
                .filter(|message| message.is_object())
                .ok_or_else(|| {
                    invalid(
                        "input",
                        &path,
                        "raw content of this provider must hold the message object",
                    )
                })?;
            out.push(verbatim.clone());
            continue;
        }
        translate(index, message, names, &mut out)?;
    }
    Ok(out)
}

/// One canonical message as chat-completion messages, appended to `out`.
///
/// Without image and document blocks, the text blocks are joined into one string (separated by a
/// blank line). With them, the content is an array of parts in block order: `text` parts,
/// `image_url` parts with a `data:` URL, `file` parts for PDF documents and `text` parts for
/// plain-text documents (after the title and a blank line, when there is a title). Tool results
/// become `tool` messages, which carry text only: the images of a result go into the user
/// message after them, each result's images after a `text` part naming its `tool_call_id`.
fn translate(
    index: usize,
    message: &Message,
    names: &ToolNames,
    out: &mut Vec<Value>,
) -> Result<(), ErrorObject> {
    let role = message.role.as_str();
    let blocks = match &message.content {
        TextOr::Text(text) => {
            out.push(json!({"role": role, "content": text}));
            return Ok(());
        }
        TextOr::Blocks(blocks) => blocks,
    };
    let mut texts: Vec<&str> = Vec::new();
    let mut parts: Vec<Value> = Vec::new();
    let mut media_parts = false;
    let mut calls = Vec::new();
    let mut results = Vec::new();
    let mut result_images: Vec<Value> = Vec::new();
    for (position, block) in blocks.iter().enumerate() {
        let path = format!("/messages/{index}/content/{position}");
        match block {
            // Text that is empty or white space only carries nothing; left out, it adds no blank
            // separators and no empty user message after tool results.
            ContentBlock::Text { text } if text.trim().is_empty() => {}
            ContentBlock::Text { text } => {
                texts.push(text);
                parts.push(json!({"type": "text", "text": text}));
            }
            ContentBlock::ToolUse { id, name, input } => calls.push(json!({
                "id": id,
                "type": "function",
                "function": {
                    "name": names.api(name.as_str()),
                    "arguments": Value::Object(input.clone()).to_string(),
                },
            })),
            ContentBlock::ToolResult {
                tool_use_id,
                content,
                ..
            } => {
                let content = match content {
                    TextOr::Text(text) => text.clone(),
                    TextOr::Blocks(items) => {
                        let mut result_texts = Vec::new();
                        let mut images = Vec::new();
                        for (item_index, item) in items.iter().enumerate() {
                            match item {
                                ToolResultPart::Text { text } => result_texts.push(text.as_str()),
                                ToolResultPart::Image { source } => {
                                    let path = format!("{path}/content/{item_index}");
                                    let source =
                                        media(message.role, ChatFeature::Image, source, &path)?;
                                    images.push(media_part(source, None));
                                }
                            }
                        }
                        if !images.is_empty() {
                            result_images.push(json!({
                                "type": "text",
                                "text": format!("Images of the result of tool call {tool_use_id}:"),
                            }));
                            result_images.extend(images);
                        }
                        result_texts.join("\n")
                    }
                };
                results
                    .push(json!({"role": "tool", "tool_call_id": tool_use_id, "content": content}));
            }
            ContentBlock::Image { source } => {
                let source = media(message.role, ChatFeature::Image, source, &path)?;
                parts.push(media_part(source, None));
                media_parts = true;
            }
            ContentBlock::Document { source, title } => {
                let source = media(message.role, ChatFeature::Document, source, &path)?;
                parts.push(media_part(source, Some(title.as_deref())));
                media_parts = true;
            }
        }
    }
    let text = texts.join("\n\n");
    if message.role == Role::Assistant {
        let mut assistant = json!({
            "role": "assistant",
            "content": if text.is_empty() && !calls.is_empty() { Value::Null } else { Value::from(text) },
        });
        if !calls.is_empty() {
            assistant["tool_calls"] = Value::Array(calls);
        }
        out.push(assistant);
        out.extend(results);
        return Ok(());
    }
    if media_parts || !result_images.is_empty() {
        out.extend(results);
        result_images.extend(parts);
        out.push(json!({"role": role, "content": result_images}));
        return Ok(());
    }
    let only_results = !results.is_empty() && texts.is_empty();
    out.extend(results);
    if !only_results {
        out.push(json!({"role": role, "content": text}));
    }
    Ok(())
}

/// The content part of an image (`title` `None`) or a document (`title` `Some`): an `image_url`
/// part with a `data:` URL, a `file` part for base64 bytes of a document (named by its title, else
/// `document.pdf`), a `text` part for plain text.
fn media_part(source: Media<'_>, title: Option<Option<&str>>) -> Value {
    match (source, title) {
        (Media::Base64 { media_type, data }, None) => json!({
            "type": "image_url",
            "image_url": {"url": format!("data:{media_type};base64,{data}")},
        }),
        (Media::Base64 { media_type, data }, Some(title)) => json!({
            "type": "file",
            "file": {
                "filename": title.unwrap_or("document.pdf"),
                "file_data": format!("data:{media_type};base64,{data}"),
            },
        }),
        (Media::Text(text), Some(Some(title))) => {
            json!({"type": "text", "text": format!("{title}\n\n{text}")})
        }
        (Media::Text(text), _) => json!({"type": "text", "text": text}),
    }
}

/// The canonical stop reason for a `finish_reason`.
///
/// `stop` → `end`, `tool_calls` (and the older `function_call`) → `tool_calls`, `length` →
/// `max_tokens`, `content_filter` → `refusal`, anything else → `end`. The original is kept in
/// `raw.openai.finish_reason`.
pub fn stop_reason(reason: Option<&str>) -> StopReason {
    match reason {
        Some("tool_calls" | "function_call") => StopReason::ToolCalls,
        Some("length") => StopReason::MaxTokens,
        Some("content_filter") => StopReason::Refusal,
        _ => StopReason::End,
    }
}

struct DecodeContext {
    namespace: String,
    requested_model: String,
    prices: BTreeMap<String, Price>,
    names: ToolNames,
    /// `Some(wrapped)` when the request has `structured`.
    structured: Option<bool>,
}

struct OpenAiDialect {
    context: Arc<DecodeContext>,
}

fn error_text(error: Option<&Value>, member: &str) -> Option<String> {
    match error?.get(member)? {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

impl Dialect for OpenAiDialect {
    type Decoder = OpenAiDecoder;

    fn decoder(&self) -> OpenAiDecoder {
        OpenAiDecoder {
            context: self.context.clone(),
            id: None,
            model: None,
            fingerprint: None,
            text: String::new(),
            reasoning: String::new(),
            calls: Vec::new(),
            by_index: BTreeMap::new(),
            finish_reason: None,
            usage: None,
            refusal: None,
            seen: false,
        }
    }

    fn http_failure(&self, status: u16, _headers: &HeaderMap, body: &[u8]) -> Failure {
        let parsed: Option<Value> = serde_json::from_slice(body).ok();
        let error = parsed.as_ref().and_then(|body| body.get("error"));
        let error_type = error_text(error, "type");
        let error_code = error_text(error, "code");
        let detail = error_text(error, "message")
            .or_else(|| error.and_then(Value::as_str).map(str::to_owned))
            .unwrap_or_else(|| excerpt(&String::from_utf8_lossy(body), 300));
        let permanent = [&error_type, &error_code].iter().any(|kind| {
            kind.as_deref()
                .is_some_and(|kind| PERMANENT_ERRORS.contains(&kind))
        });
        let retryable =
            matches!(status, 408 | 409 | 429 | 500..=599) && !(status == 429 && permanent);
        let mut failure = Failure::new(
            "http_status",
            format!(
                "HTTP {status} {}: {detail}",
                error_type.as_deref().unwrap_or("error")
            ),
        )
        .retryable(retryable);
        failure.error_type = error_type;
        failure.error_code = error_code;
        failure
    }

    fn request_id(&self, headers: &HeaderMap) -> Option<String> {
        ["x-request-id", "request-id"].iter().find_map(|name| {
            headers
                .get(*name)
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned)
        })
    }
}

struct PendingCall {
    id: String,
    name: String,
    arguments: String,
}

struct OpenAiDecoder {
    context: Arc<DecodeContext>,
    id: Option<String>,
    model: Option<String>,
    fingerprint: Option<String>,
    text: String,
    reasoning: String,
    calls: Vec<PendingCall>,
    /// The server's tool-call index → the position in `calls`.
    by_index: BTreeMap<u64, usize>,
    finish_reason: Option<String>,
    usage: Option<Map<String, Value>>,
    refusal: Option<String>,
    seen: bool,
}

impl Decoder for OpenAiDecoder {
    fn event(&mut self, event: SseEvent, emit: &mut Emitter<'_>) -> Result<bool, Failure> {
        let data = event.data.trim();
        if data == "[DONE]" {
            return Ok(true);
        }
        let chunk: Value = serde_json::from_str(data).map_err(|error| {
            Failure::new(
                "malformed_stream",
                format!("a chunk of the stream is not JSON: {error}"),
            )
            .retryable(true)
        })?;
        if let Some(error) = chunk.get("error").filter(|error| !error.is_null()) {
            let error_type = error_text(Some(error), "type");
            let error_code = error_text(Some(error), "code");
            let permanent = [&error_type, &error_code].iter().any(|kind| {
                kind.as_deref()
                    .is_some_and(|kind| PERMANENT_ERRORS.contains(&kind))
            });
            let mut failure = Failure::new(
                "stream_error",
                format!(
                    "the stream reported {}: {}",
                    error_type.as_deref().unwrap_or("an error"),
                    error_text(Some(error), "message").unwrap_or_default()
                ),
            )
            .retryable(!permanent);
            failure.error_type = error_type;
            failure.error_code = error_code;
            return Err(failure);
        }
        if !chunk.is_object() {
            return Err(
                Failure::new("malformed_stream", "a chunk of the stream is not an object")
                    .retryable(true),
            );
        }
        self.seen = true;
        let text = |member: &str| chunk.get(member).and_then(Value::as_str).map(str::to_owned);
        if self.id.is_none() {
            self.id = text("id");
        }
        if self.model.is_none() {
            self.model = text("model");
        }
        if let Some(fingerprint) = text("system_fingerprint") {
            self.fingerprint = Some(fingerprint);
        }
        if let Some(Value::Object(usage)) = chunk.get("usage") {
            self.usage = Some(usage.clone());
        }
        let choice = chunk
            .get("choices")
            .and_then(Value::as_array)
            .and_then(|choices| {
                choices
                    .iter()
                    .find(|choice| choice.get("index").and_then(Value::as_u64).unwrap_or(0) == 0)
            });
        let Some(choice) = choice else {
            return Ok(false);
        };
        if let Some(delta) = choice.get("delta") {
            if let Some(content) = delta.get("content").and_then(Value::as_str) {
                if !content.is_empty() {
                    self.text.push_str(content);
                    // The text of a structured answer is its JSON, which only the output
                    // carries.
                    if self.context.structured.is_none() {
                        emit.send(json!({"text": content}));
                    }
                }
            }
            for member in ["reasoning_content", "reasoning"] {
                if let Some(reasoning) = delta.get(member).and_then(Value::as_str) {
                    self.reasoning.push_str(reasoning);
                }
            }
            if let Some(refusal) = delta.get("refusal").and_then(Value::as_str) {
                self.refusal
                    .get_or_insert_with(String::new)
                    .push_str(refusal);
            }
            for (position, fragment) in delta
                .get("tool_calls")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .enumerate()
            {
                self.tool_fragment(position, fragment, emit);
            }
        }
        if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
            self.finish_reason = Some(reason.to_owned());
        }
        Ok(false)
    }

    fn finish(self, complete: bool) -> Result<ModelOutput, Failure> {
        // A stream is whole once a choice reported its `finish_reason`, whether `[DONE]` follows
        // (some servers end the body after the final chunk without it) or not. `[DONE]` alone
        // does not make a stream whole: without a chunk or a `finish_reason` there is no way to
        // tell a complete answer from a cut one.
        if self.finish_reason.is_none() {
            let place = if complete {
                "[DONE] arrived"
            } else {
                "the stream ended"
            };
            return Err(Failure::new(
                "incomplete_stream",
                if self.seen {
                    format!("{place} before a finish_reason")
                } else {
                    format!("{place} before the first chunk")
                },
            )
            .retryable(true));
        }
        let mut invalid_inputs = Vec::new();
        let mut tool_calls = Vec::new();
        let mut raw_calls = Vec::new();
        for (index, call) in self.calls.iter().enumerate() {
            raw_calls.push(json!({
                "id": call.id,
                "type": "function",
                "function": {"name": call.name, "arguments": call.arguments},
            }));
            let trimmed = call.arguments.trim();
            let args = if trimmed.is_empty() {
                Map::new()
            } else {
                match serde_json::from_str::<Value>(trimmed) {
                    Ok(Value::Object(args)) => args,
                    outcome => {
                        let error = match outcome {
                            Err(error) => error.to_string(),
                            Ok(_) => "the arguments are not a JSON object".to_owned(),
                        };
                        invalid_inputs.push(json!({
                            "index": index,
                            "id": call.id,
                            "name": call.name,
                            "error": error,
                            "arguments": excerpt(&call.arguments, 2000),
                        }));
                        Map::new()
                    }
                }
            };
            tool_calls.push(ToolCall {
                id: call.id.clone(),
                name: self.context.names.canonical(&call.name).to_owned(),
                args,
            });
        }
        let model = self
            .model
            .clone()
            .unwrap_or_else(|| self.context.requested_model.clone());
        let usage = usage(self.usage.as_ref(), &model, &self.context.prices);

        let mut message = json!({
            "role": "assistant",
            "content": if self.text.is_empty() && !raw_calls.is_empty() { Value::Null } else { Value::from(self.text.clone()) },
        });
        if !raw_calls.is_empty() {
            message["tool_calls"] = Value::Array(raw_calls);
        }
        let mut raw = Map::new();
        raw.insert(
            "id".into(),
            self.id.clone().map_or(Value::Null, Value::from),
        );
        raw.insert("model".into(), Value::from(model));
        raw.insert("message".into(), message);
        raw.insert(
            "finish_reason".into(),
            self.finish_reason.clone().map_or(Value::Null, Value::from),
        );
        raw.insert(
            "usage".into(),
            self.usage.clone().map_or(Value::Null, Value::Object),
        );
        if let Some(fingerprint) = &self.fingerprint {
            raw.insert(
                "system_fingerprint".into(),
                Value::from(fingerprint.clone()),
            );
        }
        if !self.reasoning.is_empty() {
            raw.insert(
                "reasoning_content".into(),
                Value::from(self.reasoning.clone()),
            );
        }
        if let Some(refusal) = &self.refusal {
            raw.insert("refusal".into(), Value::from(refusal.clone()));
        }
        if !invalid_inputs.is_empty() {
            raw.insert("invalid_tool_inputs".into(), Value::Array(invalid_inputs));
        }
        let mut raws = Map::new();
        raws.insert(self.context.namespace.clone(), Value::Object(raw));
        let mut stop = if self.refusal.is_some() && self.text.is_empty() && tool_calls.is_empty() {
            StopReason::Refusal
        } else {
            stop_reason(self.finish_reason.as_deref())
        };
        let mut text = self.text;
        let structured = match self.context.structured {
            None => None,
            Some(wrapped) => {
                let value = serde_json::from_str::<Value>(text.trim())
                    .ok()
                    .and_then(|value| unwrap_structured(value, wrapped));
                match value {
                    Some(value) => {
                        text.clear();
                        stop = StopReason::End;
                        Some(value)
                    }
                    None => {
                        return Err(chat::no_structured_output(
                            stop,
                            self.finish_reason.as_deref(),
                            &usage,
                        ))
                    }
                }
            }
        };
        let output = ChatOutput {
            text,
            tool_calls,
            stop,
            usage,
            raw: Some(raws),
            structured,
        };
        let value = serde_json::to_value(&output).map_err(|error| {
            Failure::new(
                "internal",
                format!("the output could not be serialized: {error}"),
            )
        })?;
        Ok(ModelOutput::with_usage(value, usage))
    }
}

impl OpenAiDecoder {
    fn tool_fragment(&mut self, position: usize, fragment: &Value, emit: &mut Emitter<'_>) {
        let server_index = fragment
            .get("index")
            .and_then(Value::as_u64)
            .unwrap_or(position as u64);
        let function = fragment.get("function");
        let id = fragment
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let name = function
            .and_then(|function| function.get("name"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        let arguments = function
            .and_then(|function| function.get("arguments"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        let index = match self.by_index.get(&server_index) {
            Some(index) => {
                let call = &mut self.calls[*index];
                if call.id.is_empty() {
                    call.id = id.to_owned();
                }
                call.name.push_str(name);
                *index
            }
            None => {
                let index = self.calls.len();
                self.calls.push(PendingCall {
                    id: id.to_owned(),
                    name: name.to_owned(),
                    arguments: String::new(),
                });
                self.by_index.insert(server_index, index);
                let mut start = Map::new();
                start.insert("index".into(), Value::from(index));
                if !id.is_empty() {
                    start.insert("id".into(), Value::from(id));
                }
                if !name.is_empty() {
                    start.insert(
                        "name".into(),
                        Value::from(self.context.names.canonical(name)),
                    );
                }
                if arguments.is_empty() || start.len() > 1 {
                    emit.send(json!({"tool_call": start}));
                }
                index
            }
        };
        if !arguments.is_empty() {
            self.calls[index].arguments.push_str(arguments);
            emit.send(json!({"tool_call": {"index": index, "args_delta": arguments}}));
        }
    }
}

fn count(map: Option<&Map<String, Value>>, member: &str) -> Option<u64> {
    map?.get(member).and_then(Value::as_u64)
}

/// Usage in the protocol's convention: `input_tokens` without cached prompt tokens, which are
/// `cache_read_tokens`; `reasoning_tokens` from `completion_tokens_details`.
fn usage(
    raw: Option<&Map<String, Value>>,
    model: &str,
    prices: &BTreeMap<String, Price>,
) -> ModelUsage {
    let prompt = count(raw, "prompt_tokens").unwrap_or(0);
    let completion = count(raw, "completion_tokens").unwrap_or(0);
    let details = |member: &str| {
        raw.and_then(|raw| raw.get(member))
            .and_then(Value::as_object)
    };
    let cached = count(details("prompt_tokens_details"), "cached_tokens");
    let reasoning = count(details("completion_tokens_details"), "reasoning_tokens");
    let cache_read = cached.unwrap_or(0).min(prompt);
    let tokens = Tokens {
        input: prompt - cache_read,
        output: completion,
        cache_read,
        ..Tokens::default()
    };
    ModelUsage {
        input_tokens: tokens.input,
        output_tokens: tokens.output,
        cache_read_tokens: cached.map(|_| cache_read),
        cache_write_tokens: None,
        reasoning_tokens: reasoning,
        cost_usd: raw
            .and(prices.get(model))
            .map(|price| price::cost(price, &tokens, PLAIN_CACHE)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finish_reasons() {
        for (reason, stop) in [
            (Some("stop"), StopReason::End),
            (Some("tool_calls"), StopReason::ToolCalls),
            (Some("function_call"), StopReason::ToolCalls),
            (Some("length"), StopReason::MaxTokens),
            (Some("content_filter"), StopReason::Refusal),
            (Some("something_else"), StopReason::End),
            (None, StopReason::End),
        ] {
            assert_eq!(stop_reason(reason), stop, "{reason:?}");
        }
    }

    #[test]
    fn usage_excludes_cached_tokens_from_input() {
        let raw = json!({"prompt_tokens": 1000, "completion_tokens": 100,
                         "prompt_tokens_details": {"cached_tokens": 600},
                         "completion_tokens_details": {"reasoning_tokens": 40}});
        let mut prices = BTreeMap::new();
        prices.insert("m".to_owned(), Price::new(1.0, 2.0).with_cache_read(0.5));
        let usage = usage(raw.as_object(), "m", &prices);
        assert_eq!(usage.input_tokens, 400);
        assert_eq!(usage.output_tokens, 100);
        assert_eq!(usage.cache_read_tokens, Some(600));
        assert_eq!(usage.reasoning_tokens, Some(40));
        // 400 × 1 + 100 × 2 + 600 × 0.5, per million
        assert_eq!(usage.cost_usd, Some(0.0009));
        let plain = super::usage(
            json!({"prompt_tokens": 5, "completion_tokens": 1}).as_object(),
            "other",
            &prices,
        );
        assert_eq!(
            (plain.input_tokens, plain.cache_read_tokens, plain.cost_usd),
            (5, None, None)
        );
        assert_eq!(super::usage(None, "m", &prices), ModelUsage::default());
    }
}
