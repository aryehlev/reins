//! The Anthropic Messages API (provider name `anthropic`).
//!
//! [`AnthropicProvider`] maps the canonical chat request (specification section 7.7) to a
//! streaming `POST {base_url}/v1/messages`, forwards text and tool-call fragments as
//! `ChatDelta`s, and returns the canonical `ChatOutput` with the provider's complete content in
//! `raw.anthropic`. The crate's `README.md` documents every mapping; the summary:
//!
//! * **Request.** `model` from the binding (default [`DEFAULT_MODEL`]), `max_tokens` (default
//!   [`DEFAULT_MAX_TOKENS`]), `stream: true`, `system`, `messages`, `tools`, `stop_sequences`
//!   from `stop`. `temperature` is never sent (API version [`API_VERSION`] rejects sampling
//!   parameters on every model); neither are `top_p`, `top_k` or a forcing `tool_choice` from the
//!   options. What was left out is listed in `raw.anthropic.omitted`. A message whose
//!   `raw.anthropic.content` is present is sent with exactly those blocks.
//! * **Options.** See the crate README: construction defaults, then the binding's options, then
//!   `args.options.anthropic`; owned members `base_url`, `api_key_env`, `betas`, `max_retries`,
//!   `prices`; everything else is merged into the body.
//! * **Refusal fallbacks.** For the models in [`FALLBACK_MODELS`] the adapter sends
//!   `fallbacks: "default"` with the beta [`FALLBACK_BETA`] unless some layer of options sets
//!   `fallbacks` (to anything; `null` or `false` turns it off). The fallback model can bill at its
//!   own rates.
//! * **Credentials.** `x-api-key` from `ANTHROPIC_API_KEY` (or the variable named by
//!   `api_key_env`), else `authorization: Bearer` from `ANTHROPIC_AUTH_TOKEN`. Read from the
//!   environment only and removed from every error, delta and output.

use std::collections::{BTreeMap, HashSet};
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
use reqwest::header::{HeaderMap, HeaderName};
use serde_json::{json, Map, Value};

use crate::chat::{
    self, media, parse_request, provider_input_schema, structured_schema, unwrap_structured, Media,
    ToolNames,
};
use crate::env::{Env, Secret};
use crate::options::{self, Layer, Resolved, Rules};
use crate::price::{self, Price, Tokens, ANTHROPIC_CACHE};
use crate::retry::{RetryPolicy, Sleeper, TokioSleeper};
use crate::sse::SseEvent;
use crate::transport::{self, excerpt, invalid, Decoder, Dialect, Emitter, Exchange, Failure};

/// The provider name, and the default namespace of options and `raw`.
pub const PROVIDER: &str = "anthropic";
/// The `anthropic-version` header.
pub const API_VERSION: &str = "2026-10-21";
/// The API endpoint when neither options nor `ANTHROPIC_BASE_URL` name another.
pub const DEFAULT_BASE_URL: &str = "https://api.anthropic.com";
/// The model when the binding names none.
pub const DEFAULT_MODEL: &str = "claude-opus-5-5";
/// `max_tokens` when the request has none. Calls always stream, so a large bound is safe.
pub const DEFAULT_MAX_TOKENS: u64 = 64_000;
/// The beta header that server-side refusal fallbacks need.
pub const FALLBACK_BETA: &str = "server-side-fallback-2026-07-01";
/// Models for which the adapter asks for server-side refusal fallbacks by default.
pub const FALLBACK_MODELS: &[&str] = &[
    "claude-opus-5-5",
    "claude-fable-5-2",
    "claude-fable-5-1",
    "claude-opus-5",
    "claude-sonnet-5-5",
];
/// The variable with the endpoint.
pub const BASE_URL_ENV: &str = "ANTHROPIC_BASE_URL";
/// The variable with the API key.
pub const API_KEY_ENV: &str = "ANTHROPIC_API_KEY";
/// The variable with a bearer token, used when there is no API key.
pub const AUTH_TOKEN_ENV: &str = "ANTHROPIC_AUTH_TOKEN";

const RULES: Rules = Rules {
    owned: &["base_url", "api_key_env", "betas", "max_retries", "prices"],
    host_only: &["base_url", "api_key_env", "prices"],
    reserved: &[
        "model",
        "messages",
        "system",
        "tools",
        "max_tokens",
        "stream",
        "stop_sequences",
    ],
};

/// Sampling parameters the API version rejects; dropped from options.
const SAMPLING: &[&str] = &["temperature", "top_p", "top_k"];

/// Error types of the API that a retry cannot fix.
const PERMANENT_ERROR_TYPES: &[&str] = &[
    "invalid_request_error",
    "authentication_error",
    "billing_error",
    "permission_error",
    "not_found_error",
    "request_too_large",
];

/// The model adapter for the Anthropic Messages API.
#[derive(Clone)]
pub struct AnthropicProvider {
    namespace: String,
    model: Option<String>,
    defaults: Map<String, Value>,
    client: Result<reqwest::Client, String>,
    clock: Arc<dyn Clock>,
    sleeper: Arc<dyn Sleeper>,
    env: Env,
    retry: RetryPolicy,
}

impl std::fmt::Debug for AnthropicProvider {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AnthropicProvider")
            .field("namespace", &self.namespace)
            .field("model", &self.model)
            .field("defaults", &self.defaults)
            .field("env", &self.env)
            .field("retry", &self.retry)
            .finish_non_exhaustive()
    }
}

impl Default for AnthropicProvider {
    fn default() -> Self {
        Self::new()
    }
}

/// A request ready to send: everything but the credential.
#[derive(Clone, Debug, PartialEq)]
pub struct Prepared {
    /// `{base_url}/v1/messages`.
    pub url: String,
    /// The headers, without the credential.
    pub headers: Vec<(String, String)>,
    /// The JSON body.
    pub body: Value,
    /// The model the request names.
    pub model: String,
    /// Members of the canonical request or of the options that were left out.
    pub omitted: Vec<String>,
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

impl AnthropicProvider {
    /// An adapter with the defaults: the process environment, the system clock, two retries.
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
    /// (default `anthropic`).
    #[must_use]
    pub fn namespace(mut self, namespace: impl Into<String>) -> Self {
        self.namespace = namespace.into();
        self
    }

    /// The model for bindings that name none (default [`DEFAULT_MODEL`]).
    #[must_use]
    pub fn model(mut self, model: impl Into<String>) -> Self {
        self.model = Some(model.into());
        self
    }

    /// The endpoint, overridden by a binding's `base_url`.
    #[must_use]
    pub fn base_url(self, url: impl Into<String>) -> Self {
        self.option("base_url", Value::String(url.into()))
    }

    /// The variable to read the API key from, overridden by a binding's `api_key_env`.
    #[must_use]
    pub fn api_key_env(self, name: impl Into<String>) -> Self {
        self.option("api_key_env", Value::String(name.into()))
    }

    /// A beta to send with every request.
    #[must_use]
    pub fn beta(mut self, beta: impl Into<String>) -> Self {
        let betas = self
            .defaults
            .entry("betas")
            .or_insert_with(|| Value::Array(Vec::new()));
        if let Value::Array(items) = betas {
            items.push(Value::String(beta.into()));
        }
        self
    }

    /// The price of a model, overriding the built-in table.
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

    /// A default option: an owned setting (`base_url`, `api_key_env`, `betas`, `max_retries`,
    /// `prices`) or a member of the request body (for example `output_config`).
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

    /// Where credentials and `ANTHROPIC_BASE_URL` are read.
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

    /// Build the request for `call` without sending it. Fails with `validation_failed` when the
    /// arguments are not a canonical chat request or an option is not acceptable.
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
        let model = call
            .model
            .clone()
            .or_else(|| self.model.clone())
            .unwrap_or_else(|| DEFAULT_MODEL.to_owned());
        let base_url = match resolved.base_url.take() {
            Some(url) => url,
            None => match self.env.var(BASE_URL_ENV) {
                Some(url) => {
                    options::base_url(&Value::String(url), "config", "/env/ANTHROPIC_BASE_URL")?
                }
                None => DEFAULT_BASE_URL.to_owned(),
            },
        };

        let mut omitted = Vec::new();
        let mut body = Map::new();
        for (member, value) in std::mem::take(&mut resolved.body) {
            let forcing = member == "tool_choice"
                && matches!(
                    value.get("type").and_then(Value::as_str),
                    Some("any" | "tool")
                );
            if SAMPLING.contains(&member.as_str()) || forcing {
                omitted.push(member);
            } else {
                body.insert(member, value);
            }
        }
        if request.temperature.is_some() && !omitted.iter().any(|member| member == "temperature") {
            omitted.push("temperature".to_owned());
        }
        if !resolved
            .mentioned
            .iter()
            .any(|member| member == "fallbacks")
            && FALLBACK_MODELS.contains(&model.as_str())
        {
            body.insert("fallbacks".into(), Value::from("default"));
        }
        if matches!(
            body.get("fallbacks"),
            Some(Value::Null | Value::Bool(false))
        ) {
            body.remove("fallbacks");
        }
        let mut betas = resolved.betas.clone();
        if body.contains_key("fallbacks")
            && !betas
                .iter()
                .any(|beta| beta.starts_with("server-side-fallback-"))
        {
            betas.push(FALLBACK_BETA.to_owned());
        }

        body.insert("model".into(), Value::from(model.clone()));
        body.insert(
            "max_tokens".into(),
            Value::from(request.max_tokens.unwrap_or(DEFAULT_MAX_TOKENS)),
        );
        body.insert("stream".into(), Value::Bool(true));
        if let Some(system) = request.system.as_ref().filter(|system| !blank(system)) {
            body.insert("system".into(), Value::from(system.clone()));
        }
        let names = ToolNames::for_request(&request);
        body.insert(
            "messages".into(),
            Value::Array(messages(&request, &self.namespace, &names)?),
        );
        if let Some(tools) = request.tools.as_ref().filter(|tools| !tools.is_empty()) {
            let tools = tools
                .iter()
                .enumerate()
                .map(|(index, tool)| {
                    Ok(json!({
                        "name": names.api(tool.name.as_str()),
                        "description": tool.description,
                        "input_schema": provider_input_schema(index, &tool.input_schema)?,
                    }))
                })
                .collect::<Result<Vec<Value>, ErrorObject>>()?;
            body.insert("tools".into(), Value::Array(tools));
        }
        if let Some(stop) = request.stop.as_ref().filter(|stop| !stop.is_empty()) {
            body.insert("stop_sequences".into(), json!(stop));
        }
        let structured = request.structured.as_ref().map(|structured| {
            let (mut schema, wrapped) = structured_schema(&structured.schema);
            if let (Some(description), Value::Object(root)) = (&structured.description, &mut schema)
            {
                root.entry("description")
                    .or_insert_with(|| Value::from(description.clone()));
            }
            adapt_schema(&mut schema);
            let format = json!({"type": "json_schema", "schema": schema});
            match body.get_mut("output_config") {
                Some(Value::Object(config)) => {
                    if config.insert("format".into(), format).is_some() {
                        omitted.push("output_config.format".to_owned());
                    }
                }
                other => {
                    if other.is_some() {
                        omitted.push("output_config".to_owned());
                    }
                    body.insert("output_config".into(), json!({ "format": format }));
                }
            }
            wrapped
        });

        let mut headers = vec![
            ("content-type".to_owned(), "application/json".to_owned()),
            ("accept".to_owned(), "text/event-stream".to_owned()),
            ("anthropic-version".to_owned(), API_VERSION.to_owned()),
        ];
        if !betas.is_empty() {
            headers.push(("anthropic-beta".to_owned(), betas.join(",")));
        }
        Ok(Prepared {
            url: format!("{base_url}/v1/messages"),
            headers,
            body: Value::Object(body),
            model,
            omitted,
            api_key_env: resolved.api_key_env,
            max_retries: resolved.max_retries,
            prices: resolved.prices,
            tool_names: names,
            structured,
        })
    }

    fn credential(&self, api_key_env: Option<&str>) -> Result<(HeaderName, Secret), Failure> {
        let missing = |message: String, variable: &str| {
            let mut failure = Failure::new("credentials", message);
            failure
                .data
                .insert("variable".into(), Value::from(variable));
            failure
        };
        if let Some(name) = api_key_env {
            return match self.env.var(name) {
                Some(key) => Ok((HeaderName::from_static("x-api-key"), Secret::new(key, name))),
                None => Err(missing(
                    format!("the environment variable {name}, named by api_key_env, is not set in the runtime's environment"),
                    name,
                )),
            };
        }
        if let Some(key) = self.env.var(API_KEY_ENV) {
            return Ok((
                HeaderName::from_static("x-api-key"),
                Secret::new(key, API_KEY_ENV),
            ));
        }
        if let Some(token) = self.env.var(AUTH_TOKEN_ENV) {
            return Ok((
                HeaderName::from_static("authorization"),
                Secret::new(token, AUTH_TOKEN_ENV),
            ));
        }
        Err(missing(
            format!("no credential: set {API_KEY_ENV} (or {AUTH_TOKEN_ENV}) in the runtime's environment, or name another variable with the binding option api_key_env"),
            API_KEY_ENV,
        ))
    }
}

#[async_trait]
impl ModelProvider for AnthropicProvider {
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
        let (auth_header, secret) = self
            .credential(prepared.api_key_env.as_deref())
            .map_err(|failure| failure.into_error(PROVIDER, 0, None))?;
        let headers = transport::headers(&prepared.headers, Some((auth_header, &secret)))
            .map_err(|failure| failure.into_error(PROVIDER, 0, Some(&secret)))?;
        let body = serde_json::to_vec(&prepared.body).map_err(|error| {
            Failure::new(
                "request",
                format!("the request could not be serialized: {error}"),
            )
            .into_error(PROVIDER, 0, Some(&secret))
        })?;
        let dialect = AnthropicDialect {
            context: Arc::new(DecodeContext {
                namespace: self.namespace.clone(),
                requested_model: prepared.model.clone(),
                prices: prepared.prices.clone(),
                omitted: prepared.omitted.clone(),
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
                secret: Some(&secret),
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

/// The messages of the request in the API's shape.
///
/// The API refuses a text block whose text is empty or white space only, and a message without
/// content. Such text blocks are left out (of canonical content and of raw content alike), and a
/// message with nothing left is left out: the API joins consecutive turns of one role into one
/// turn, so the conversation it sees is the same. A request with no message left is refused
/// before sending.
fn messages(
    request: &ChatRequest,
    namespace: &str,
    names: &ToolNames,
) -> Result<Vec<Value>, ErrorObject> {
    let mut out = Vec::with_capacity(request.messages.len());
    for (index, message) in request.messages.iter().enumerate() {
        if let Some(message) = translate(index, message, namespace, names)? {
            out.push(message);
        }
    }
    if out.is_empty() {
        return Err(invalid(
            "input",
            "/messages",
            "no message has content the API accepts: text that is empty or white space only is \
             never sent",
        ));
    }
    Ok(out)
}

/// Whether text is empty or white space only, which the API refuses as a text block.
fn blank(text: &str) -> bool {
    text.trim().is_empty()
}

/// One message in the API's shape; `None` when nothing of it can be sent.
fn translate(
    index: usize,
    message: &Message,
    namespace: &str,
    names: &ToolNames,
) -> Result<Option<Value>, ErrorObject> {
    let role = message.role.as_str();
    if let Some(own) = message.raw.as_ref().and_then(|raw| raw.get(namespace)) {
        let path = format!("/messages/{index}/raw/{namespace}/content");
        let blocks = own
            .get("content")
            .and_then(Value::as_array)
            .filter(|blocks| blocks.iter().all(Value::is_object))
            .ok_or_else(|| {
                invalid(
                    "input",
                    &path,
                    "raw content of this provider must be an array of content blocks",
                )
            })?;
        let content = echo_content(blocks);
        return Ok((!content.is_empty()).then(|| json!({"role": role, "content": content})));
    }
    let content = match &message.content {
        TextOr::Text(text) if blank(text) => return Ok(None),
        TextOr::Text(text) => Value::from(text.clone()),
        TextOr::Blocks(blocks) => {
            let mut out = Vec::with_capacity(blocks.len());
            for (position, item) in blocks.iter().enumerate() {
                let path = format!("/messages/{index}/content/{position}");
                if let Some(item) = block(item, message.role, &path, names)? {
                    out.push(item);
                }
            }
            if out.is_empty() {
                return Ok(None);
            }
            Value::Array(out)
        }
    };
    Ok(Some(json!({"role": role, "content": content})))
}

/// One content block in the API's shape; `None` for a text block that is empty or white space
/// only. A tool result keeps only its text parts that are not, and its image parts, and is sent
/// without `content` (which the API makes optional) when none is left. `path` is the block's
/// JSON Pointer in the request, for errors.
fn block(
    block: &ContentBlock,
    role: Role,
    path: &str,
    names: &ToolNames,
) -> Result<Option<Value>, ErrorObject> {
    Ok(match block {
        ContentBlock::Text { text } if blank(text) => None,
        ContentBlock::Text { text } => Some(json!({"type": "text", "text": text})),
        ContentBlock::ToolUse { id, name, input } => Some(
            json!({"type": "tool_use", "id": id, "name": names.api(name.as_str()), "input": input}),
        ),
        ContentBlock::ToolResult {
            tool_use_id,
            content,
            is_error,
        } => {
            let mut result = json!({"type": "tool_result", "tool_use_id": tool_use_id});
            let content = match content {
                TextOr::Text(text) if blank(text) => None,
                TextOr::Text(text) => Some(Value::from(text.clone())),
                TextOr::Blocks(parts) => {
                    let mut out = Vec::with_capacity(parts.len());
                    for (position, part) in parts.iter().enumerate() {
                        match part {
                            ToolResultPart::Text { text } if blank(text) => {}
                            ToolResultPart::Text { text } => {
                                out.push(json!({"type": "text", "text": text}));
                            }
                            ToolResultPart::Image { source } => {
                                let path = format!("{path}/content/{position}");
                                let source = media(role, ChatFeature::Image, source, &path)?;
                                out.push(json!({"type": "image", "source": api_source(source)}));
                            }
                        }
                    }
                    (!out.is_empty()).then_some(Value::Array(out))
                }
            };
            if let Some(content) = content {
                result["content"] = content;
            }
            if let Some(is_error) = is_error {
                result["is_error"] = Value::Bool(*is_error);
            }
            Some(result)
        }
        ContentBlock::Image { source } => {
            let source = media(role, ChatFeature::Image, source, path)?;
            Some(json!({"type": "image", "source": api_source(source)}))
        }
        ContentBlock::Document { source, title } => {
            let source = media(role, ChatFeature::Document, source, path)?;
            let mut document = json!({"type": "document", "source": api_source(source)});
            if let Some(title) = title {
                document["title"] = Value::from(title.clone());
            }
            Some(document)
        }
    })
}

/// The API's `source` of an image or a document: `base64` (images and PDFs) or `text` (plain-text
/// documents, also those the request gives as base64).
fn api_source(media: Media<'_>) -> Value {
    match media {
        Media::Base64 { media_type, data } => {
            json!({"type": "base64", "media_type": media_type, "data": data})
        }
        Media::Text(text) => json!({"type": "text", "media_type": "text/plain", "data": text}),
    }
}

/// Keywords the API's structured outputs do not support. They are taken out of the schema sent
/// and written into its `description`, so the model still reads them; the runtime checks the
/// answer against the whole canonical schema.
const UNSUPPORTED_KEYWORDS: &[&str] = &[
    "minimum",
    "maximum",
    "exclusiveMinimum",
    "exclusiveMaximum",
    "multipleOf",
    "minLength",
    "maxLength",
    "maxItems",
    "uniqueItems",
    "contains",
    "minContains",
    "maxContains",
    "minProperties",
    "maxProperties",
];

/// Adapt a structured schema to what the API's structured outputs accept: every object schema
/// gets `additionalProperties: false` (the API requires it), and the keywords in
/// [`UNSUPPORTED_KEYWORDS`] (and `minItems` above 1) move into the schema's `description`.
/// Subschemas under `properties`, `items`, `prefixItems`, `anyOf`, `allOf`, `oneOf`, `$defs` and
/// `definitions` are adapted too. The answer then satisfies a narrower schema; the runtime checks
/// it against the canonical one. Recursive schemas, which the API refuses, are sent as they are.
pub fn adapt_schema(schema: &mut Value) {
    let Value::Object(members) = schema else {
        return;
    };
    let mut moved = Map::new();
    for keyword in UNSUPPORTED_KEYWORDS {
        if let Some(value) = members.remove(*keyword) {
            moved.insert((*keyword).to_owned(), value);
        }
    }
    if members
        .get("minItems")
        .and_then(Value::as_u64)
        .is_some_and(|minimum| minimum > 1)
    {
        if let Some(value) = members.remove("minItems") {
            moved.insert("minItems".to_owned(), value);
        }
    }
    let is_object = match members.get("type") {
        Some(Value::String(kind)) => kind == "object",
        Some(_) => false,
        None => members.contains_key("properties"),
    };
    if is_object && members.get("additionalProperties") != Some(&Value::Bool(false)) {
        if let Some(value) = members.insert("additionalProperties".into(), Value::Bool(false)) {
            moved.insert("additionalProperties".to_owned(), value);
        }
    }
    if !moved.is_empty() {
        let note = Value::Object(moved).to_string();
        let description = match members.get("description").and_then(Value::as_str) {
            Some(text) if !text.is_empty() => format!("{text}\n\n{note}"),
            _ => note,
        };
        members.insert("description".into(), Value::from(description));
    }
    for keyword in ["properties", "$defs", "definitions"] {
        if let Some(Value::Object(children)) = members.get_mut(keyword) {
            children.values_mut().for_each(adapt_schema);
        }
    }
    for keyword in ["prefixItems", "anyOf", "allOf", "oneOf"] {
        if let Some(Value::Array(children)) = members.get_mut(keyword) {
            children.iter_mut().for_each(adapt_schema);
        }
    }
    if let Some(items) = members.get_mut("items") {
        adapt_schema(items);
    }
}

fn kind(block: &Value) -> Option<&str> {
    block.get("type").and_then(Value::as_str)
}

/// Whether a raw block is a `text` block the API refuses: one whose `text` is missing, empty or
/// white space only.
fn blank_text_block(block: &Value) -> bool {
    kind(block) == Some("text") && block.get("text").and_then(Value::as_str).is_none_or(blank)
}

/// The content blocks of an assistant turn as they must be sent back.
///
/// Blocks are sent exactly as received, except that `text` blocks that are empty or white space
/// only (which the API refuses) are left out, and around a server-side refusal fallback: before
/// the last `fallback` block, only `text` blocks, the `fallback` blocks themselves and
/// server-tool blocks that come with their result are kept; `thinking`, `redacted_thinking`,
/// `tool_use`, unpaired server-tool blocks and block types the adapter does not know are left
/// out, as the API requires. Everything from the last `fallback` block on is kept.
pub fn echo_content(blocks: &[Value]) -> Vec<Value> {
    let Some(boundary) = blocks
        .iter()
        .rposition(|block| kind(block) == Some("fallback"))
    else {
        return blocks
            .iter()
            .filter(|block| !blank_text_block(block))
            .cloned()
            .collect();
    };
    let before = &blocks[..boundary];
    let server_use = |block: &Value| {
        kind(block).is_some_and(|kind| kind.ends_with("_tool_use") && kind != "tool_use")
    };
    let server_result =
        |block: &Value| kind(block).is_some_and(|kind| kind.ends_with("_tool_result"));
    let id =
        |block: &Value, member: &str| block.get(member).and_then(Value::as_str).map(str::to_owned);
    let results: HashSet<String> = before
        .iter()
        .filter(|block| server_result(block))
        .filter_map(|block| id(block, "tool_use_id"))
        .collect();
    let uses: HashSet<String> = before
        .iter()
        .filter(|block| server_use(block))
        .filter_map(|block| id(block, "id"))
        .collect();
    blocks
        .iter()
        .enumerate()
        .filter(|(_, block)| !blank_text_block(block))
        .filter(|(position, block)| {
            *position >= boundary
                || matches!(kind(block), Some("text" | "fallback"))
                || (server_use(block) && id(block, "id").is_some_and(|id| results.contains(&id)))
                || (server_result(block)
                    && id(block, "tool_use_id").is_some_and(|id| uses.contains(&id)))
        })
        .map(|(_, block)| block.clone())
        .collect()
}

/// The canonical stop reason for an Anthropic `stop_reason`.
///
/// `end_turn` → `end`, `tool_use` → `tool_calls`, `max_tokens` → `max_tokens`,
/// `stop_sequence` → `stop_sequence`, `refusal` → `refusal`; `pause_turn` (a server-side tool
/// loop paused; send the conversation again to continue) and anything else → `end`. The
/// original value is always kept in `raw.anthropic.stop_reason`.
pub fn stop_reason(reason: Option<&str>) -> StopReason {
    match reason {
        Some("tool_use") => StopReason::ToolCalls,
        Some("max_tokens") => StopReason::MaxTokens,
        Some("stop_sequence") => StopReason::StopSequence,
        Some("refusal") => StopReason::Refusal,
        _ => StopReason::End,
    }
}

struct DecodeContext {
    namespace: String,
    requested_model: String,
    prices: BTreeMap<String, Price>,
    omitted: Vec<String>,
    names: ToolNames,
    /// `Some(wrapped)` when the request has `structured`.
    structured: Option<bool>,
}

struct AnthropicDialect {
    context: Arc<DecodeContext>,
}

impl Dialect for AnthropicDialect {
    type Decoder = AnthropicDecoder;

    fn decoder(&self) -> AnthropicDecoder {
        AnthropicDecoder {
            context: self.context.clone(),
            started: false,
            id: None,
            model: None,
            usage: Map::new(),
            blocks: BTreeMap::new(),
            tool_count: 0,
            stop_reason: None,
            stop_sequence: None,
            stop_details: None,
            invalid_inputs: Vec::new(),
            unapplied: Vec::new(),
        }
    }

    fn http_failure(&self, status: u16, _headers: &HeaderMap, body: &[u8]) -> Failure {
        let parsed: Option<Value> = serde_json::from_slice(body).ok();
        let error = parsed.as_ref().and_then(|body| body.get("error"));
        let text = |member: &str| {
            error
                .and_then(|error| error.get(member))
                .and_then(Value::as_str)
                .map(str::to_owned)
        };
        let error_type = text("type");
        let error_code = error
            .and_then(|error| error.get("details"))
            .and_then(|details| details.get("error_code"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        let detail =
            text("message").unwrap_or_else(|| excerpt(&String::from_utf8_lossy(body), 300));
        let retryable = matches!(status, 408 | 409 | 429 | 500..=599)
            && error_code.as_deref() != Some("enforced_spend_limit_reached");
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
        failure.request_id = parsed
            .as_ref()
            .and_then(|body| body.get("request_id"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        failure
    }

    fn request_id(&self, headers: &HeaderMap) -> Option<String> {
        headers
            .get("request-id")
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned)
    }
}

struct Block {
    value: Map<String, Value>,
    json: String,
    tool_index: Option<u64>,
}

struct AnthropicDecoder {
    context: Arc<DecodeContext>,
    started: bool,
    id: Option<String>,
    model: Option<String>,
    usage: Map<String, Value>,
    blocks: BTreeMap<u64, Block>,
    tool_count: u64,
    stop_reason: Option<String>,
    stop_sequence: Option<String>,
    stop_details: Option<Value>,
    invalid_inputs: Vec<Value>,
    unapplied: Vec<Value>,
}

impl Decoder for AnthropicDecoder {
    fn event(&mut self, event: SseEvent, emit: &mut Emitter<'_>) -> Result<bool, Failure> {
        let data: Value = serde_json::from_str(&event.data).map_err(|error| {
            Failure::new(
                "malformed_stream",
                format!("an event of the stream is not JSON: {error}"),
            )
            .retryable(true)
        })?;
        let kind = data
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or(event.kind())
            .to_owned();
        let index = data.get("index").and_then(Value::as_u64);
        match kind.as_str() {
            "message_start" => {
                let message = data.get("message");
                let text = |member: &str| {
                    message
                        .and_then(|message| message.get(member))
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                };
                self.started = true;
                self.id = text("id");
                self.model = text("model");
                if let Some(Value::Object(usage)) = message.and_then(|message| message.get("usage"))
                {
                    self.usage = usage.clone();
                }
            }
            "content_block_start" => {
                let (Some(index), Some(Value::Object(value))) = (index, data.get("content_block"))
                else {
                    return Err(malformed(
                        "content_block_start without index or content_block",
                    ));
                };
                let mut block = Block {
                    value: value.clone(),
                    json: String::new(),
                    tool_index: None,
                };
                let has_id =
                    matches!(block.value.get("id"), Some(Value::String(id)) if !id.is_empty());
                match block.value.get("type").and_then(Value::as_str) {
                    // A server-side refusal fallback supersedes the tool calls before it (they
                    // are not in the output), so the calls after it are numbered from 0 again.
                    Some("fallback") => self.tool_count = 0,
                    // A call without an id cannot be answered: it is neither streamed nor in
                    // the output's `tool_calls` (it stays in `raw.anthropic.content`).
                    Some("tool_use") if has_id => {
                        let tool_index = self.tool_count;
                        self.tool_count += 1;
                        block.tool_index = Some(tool_index);
                        let mut call = Map::new();
                        call.insert("index".into(), Value::from(tool_index));
                        call.insert("id".into(), block.value["id"].clone());
                        if let Some(Value::String(name)) = block.value.get("name") {
                            let name = self.context.names.canonical(name);
                            call.insert("name".into(), Value::from(name));
                        }
                        emit.send(json!({"tool_call": call}));
                    }
                    // The text of a structured answer is its JSON, which only the output carries.
                    Some("text") if self.context.structured.is_none() => {
                        if let Some(text) = block.value.get("text").and_then(Value::as_str) {
                            if !text.is_empty() {
                                emit.send(json!({"text": text}));
                            }
                        }
                    }
                    _ => {}
                }
                self.blocks.insert(index, block);
            }
            "content_block_delta" => {
                let (Some(index), Some(Value::Object(delta))) = (index, data.get("delta")) else {
                    return Err(malformed("content_block_delta without index or delta"));
                };
                self.apply_delta(index, delta, emit);
            }
            "content_block_stop" => {
                if let Some(index) = index {
                    self.close_block(index);
                }
            }
            "message_delta" => {
                if let Some(Value::Object(delta)) = data.get("delta") {
                    if let Some(reason) = delta.get("stop_reason").and_then(Value::as_str) {
                        self.stop_reason = Some(reason.to_owned());
                    }
                    if let Some(sequence) = delta.get("stop_sequence").and_then(Value::as_str) {
                        self.stop_sequence = Some(sequence.to_owned());
                    }
                    if let Some(details) = delta
                        .get("stop_details")
                        .filter(|details| !details.is_null())
                    {
                        self.stop_details = Some(details.clone());
                    }
                }
                if let Some(Value::Object(usage)) = data.get("usage") {
                    for (member, value) in usage {
                        if !value.is_null() {
                            self.usage.insert(member.clone(), value.clone());
                        }
                    }
                }
            }
            "message_stop" => {
                if !self.started {
                    return Err(malformed("message_stop before message_start"));
                }
                return Ok(true);
            }
            "error" => {
                let error = data.get("error");
                let text = |member: &str| {
                    error
                        .and_then(|error| error.get(member))
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                };
                let error_type = text("type");
                let retryable = !error_type
                    .as_deref()
                    .is_some_and(|kind| PERMANENT_ERROR_TYPES.contains(&kind));
                let mut failure = Failure::new(
                    "stream_error",
                    format!(
                        "the stream reported {}: {}",
                        error_type.as_deref().unwrap_or("an error"),
                        text("message").unwrap_or_default()
                    ),
                )
                .retryable(retryable);
                failure.error_type = error_type;
                failure.request_id = data
                    .get("request_id")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                return Err(failure);
            }
            // `ping` and event types this adapter does not know.
            _ => {}
        }
        Ok(false)
    }

    fn finish(mut self, complete: bool) -> Result<ModelOutput, Failure> {
        if !complete {
            return Err(Failure::new(
                "incomplete_stream",
                if self.started {
                    "the stream ended before message_stop"
                } else {
                    "the stream ended before message_start"
                },
            )
            .retryable(true));
        }
        let open: Vec<u64> = self
            .blocks
            .iter()
            .filter(|(_, block)| !block.json.is_empty())
            .map(|(index, _)| *index)
            .collect();
        for index in open {
            self.close_block(index);
        }
        let content: Vec<Value> = self
            .blocks
            .values()
            .map(|block| Value::Object(block.value.clone()))
            .collect();
        let boundary = content
            .iter()
            .rposition(|block| kind(block) == Some("fallback"));
        let mut text: String = content
            .iter()
            .filter(|block| kind(block) == Some("text"))
            .filter_map(|block| block.get("text").and_then(Value::as_str))
            .collect();
        let tool_calls: Vec<ToolCall> = content
            .iter()
            .enumerate()
            .filter(|(position, block)| {
                kind(block) == Some("tool_use")
                    && boundary.is_none_or(|boundary| *position > boundary)
            })
            .map(|(_, block)| ToolCall {
                id: block
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                name: self
                    .context
                    .names
                    .canonical(
                        block
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or_default(),
                    )
                    .to_owned(),
                args: block
                    .get("input")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default(),
            })
            .filter(|call| !call.id.is_empty())
            .collect();
        let response_model = self
            .model
            .clone()
            .unwrap_or_else(|| self.context.requested_model.clone());
        let usage = usage(&self.usage, &response_model, &self.context.prices);
        let mut stop = stop_reason(self.stop_reason.as_deref());
        let structured = match self.context.structured {
            None => None,
            Some(wrapped) => {
                // The answer is the JSON text after the last fallback boundary (the text before
                // it belongs to the superseded attempt).
                let answer: String = content
                    .iter()
                    .enumerate()
                    .filter(|(position, block)| {
                        kind(block) == Some("text")
                            && boundary.is_none_or(|boundary| *position > boundary)
                    })
                    .filter_map(|(_, block)| block.get("text").and_then(Value::as_str))
                    .collect();
                let value = serde_json::from_str::<Value>(answer.trim())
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
                            self.stop_reason.as_deref(),
                            &usage,
                        ))
                    }
                }
            }
        };

        let mut raw = Map::new();
        raw.insert("content".into(), Value::Array(content));
        raw.insert(
            "id".into(),
            self.id.clone().map_or(Value::Null, Value::from),
        );
        raw.insert("model".into(), Value::from(response_model));
        raw.insert(
            "stop_reason".into(),
            self.stop_reason.clone().map_or(Value::Null, Value::from),
        );
        if let Some(sequence) = &self.stop_sequence {
            raw.insert("stop_sequence".into(), Value::from(sequence.clone()));
        }
        if let Some(details) = &self.stop_details {
            raw.insert("stop_details".into(), details.clone());
        }
        raw.insert("usage".into(), Value::Object(self.usage.clone()));
        if !self.context.omitted.is_empty() {
            raw.insert("omitted".into(), json!(self.context.omitted));
        }
        if !self.invalid_inputs.is_empty() {
            raw.insert(
                "invalid_tool_inputs".into(),
                Value::Array(std::mem::take(&mut self.invalid_inputs)),
            );
        }
        if !self.unapplied.is_empty() {
            raw.insert(
                "unapplied_deltas".into(),
                Value::Array(std::mem::take(&mut self.unapplied)),
            );
        }
        let mut raws = Map::new();
        raws.insert(self.context.namespace.clone(), Value::Object(raw));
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

fn malformed(what: &str) -> Failure {
    Failure::new("malformed_stream", format!("malformed stream: {what}")).retryable(true)
}

impl AnthropicDecoder {
    fn apply_delta(&mut self, index: u64, delta: &Map<String, Value>, emit: &mut Emitter<'_>) {
        let Some(block) = self.blocks.get_mut(&index) else {
            self.unapplied
                .push(json!({"index": index, "delta": Value::Object(delta.clone())}));
            return;
        };
        let mut applied = false;
        match delta.get("type").and_then(Value::as_str) {
            Some("text_delta") => {
                if let Some(text) = delta.get("text").and_then(Value::as_str) {
                    append(&mut block.value, "text", text);
                    if !text.is_empty()
                        && self.context.structured.is_none()
                        && block.value.get("type").and_then(Value::as_str) == Some("text")
                    {
                        emit.send(json!({"text": text}));
                    }
                    applied = true;
                }
            }
            Some("input_json_delta") => {
                if let Some(fragment) = delta.get("partial_json").and_then(Value::as_str) {
                    block.json.push_str(fragment);
                    if let (Some(tool_index), false) = (block.tool_index, fragment.is_empty()) {
                        emit.send(
                            json!({"tool_call": {"index": tool_index, "args_delta": fragment}}),
                        );
                    }
                    applied = true;
                }
            }
            Some("citations_delta") => {
                if let Some(citation) = delta.get("citation") {
                    let citations = block
                        .value
                        .entry("citations")
                        .or_insert_with(|| Value::Array(Vec::new()));
                    if !citations.is_array() {
                        *citations = Value::Array(Vec::new());
                    }
                    if let Value::Array(items) = citations {
                        items.push(citation.clone());
                    }
                    applied = true;
                }
            }
            _ => {
                // `thinking_delta.thinking`, `signature_delta.signature` and deltas of types this
                // adapter does not know: a string member appends to the block's member of the
                // same name, when the block has one.
                for (member, value) in delta {
                    if member == "type" {
                        continue;
                    }
                    match (value, block.value.get(member)) {
                        (Value::String(text), Some(Value::String(_)) | None)
                            if matches!(member.as_str(), "thinking" | "signature")
                                || block.value.get(member).is_some() =>
                        {
                            append(&mut block.value, member, text);
                            applied = true;
                        }
                        _ => {}
                    }
                }
            }
        }
        if !applied {
            self.unapplied
                .push(json!({"index": index, "delta": Value::Object(delta.clone())}));
        }
    }

    fn close_block(&mut self, index: u64) {
        let Some(block) = self.blocks.get_mut(&index) else {
            return;
        };
        if block.json.is_empty() {
            return;
        }
        let text = std::mem::take(&mut block.json);
        let trimmed = text.trim();
        let parsed = if trimmed.is_empty() {
            Ok(Value::Object(Map::new()))
        } else {
            serde_json::from_str::<Value>(trimmed).map_err(|error| error.to_string())
        };
        let is_tool_use = block.value.get("type").and_then(Value::as_str) == Some("tool_use");
        match parsed {
            Ok(Value::Object(input)) => {
                block.value.insert("input".into(), Value::Object(input));
            }
            Ok(other) if !is_tool_use => {
                block.value.insert("input".into(), other);
            }
            outcome => {
                let reason = match outcome {
                    Err(reason) => reason,
                    Ok(_) => "the input is not a JSON object".to_owned(),
                };
                block
                    .value
                    .insert("input".into(), Value::Object(Map::new()));
                self.invalid_inputs.push(json!({
                    "index": index,
                    "id": block.value.get("id").cloned().unwrap_or(Value::Null),
                    "name": block.value.get("name").cloned().unwrap_or(Value::Null),
                    "error": reason,
                    "partial_json": excerpt(&text, 2000),
                }));
            }
        }
    }
}

fn append(block: &mut Map<String, Value>, member: &str, text: &str) {
    match block.get_mut(member) {
        Some(Value::String(existing)) => existing.push_str(text),
        _ => {
            block.insert(member.to_owned(), Value::from(text));
        }
    }
}

fn count(usage: &Map<String, Value>, member: &str) -> Option<u64> {
    usage.get(member).and_then(Value::as_u64)
}

/// Token counts and the flags of which members were reported.
struct Counted {
    tokens: Tokens,
    cache_read: bool,
    cache_write: bool,
    reasoning: Option<u64>,
}

fn counted(usage: &Map<String, Value>) -> Option<Counted> {
    let input = count(usage, "input_tokens")?;
    let output = count(usage, "output_tokens")?;
    let cache_read = count(usage, "cache_read_input_tokens");
    let cache_creation = count(usage, "cache_creation_input_tokens");
    let one_hour = usage
        .get("cache_creation")
        .and_then(|creation| creation.get("ephemeral_1h_input_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0)
        .min(cache_creation.unwrap_or(0));
    let reasoning = usage
        .get("output_tokens_details")
        .and_then(|details| details.get("thinking_tokens"))
        .and_then(Value::as_u64);
    Some(Counted {
        tokens: Tokens {
            input,
            output,
            cache_read: cache_read.unwrap_or(0),
            cache_write: cache_creation.unwrap_or(0) - one_hour,
            cache_write_1h: one_hour,
        },
        cache_read: cache_read.is_some(),
        cache_write: cache_creation.is_some(),
        reasoning,
    })
}

/// The canonical usage of a response.
///
/// With `usage.iterations` (server-side refusal fallbacks and server-side steps such as
/// compaction itemize their attempts there, and the top-level counts cover only the attempt that
/// produced the message), the counts and the cost are the sums over the iterations, each priced
/// at its own `model` when the entry names one. `cost_usd` is omitted when a model has no price.
/// Fast mode (`usage.speed` `fast`) is priced at twice the standard rates.
fn usage(raw: &Map<String, Value>, model: &str, prices: &BTreeMap<String, Price>) -> ModelUsage {
    let price_of = |model: &str| {
        prices
            .get(model)
            .copied()
            .or_else(|| price::anthropic_price(model))
    };
    let iterations: Option<Vec<(Counted, String)>> = raw
        .get("iterations")
        .and_then(Value::as_array)
        .filter(|entries| !entries.is_empty())
        .and_then(|entries| {
            entries
                .iter()
                .map(|entry| {
                    let entry = entry.as_object()?;
                    let model = entry
                        .get("model")
                        .and_then(Value::as_str)
                        .unwrap_or(model)
                        .to_owned();
                    Some((counted(entry)?, model))
                })
                .collect()
        });
    let parts = match iterations {
        Some(parts) => parts,
        None => match counted(raw) {
            Some(top) => vec![(top, model.to_owned())],
            None => vec![(
                Counted {
                    tokens: Tokens {
                        input: count(raw, "input_tokens").unwrap_or(0),
                        output: count(raw, "output_tokens").unwrap_or(0),
                        ..Tokens::default()
                    },
                    cache_read: false,
                    cache_write: false,
                    reasoning: None,
                },
                model.to_owned(),
            )],
        },
    };
    let mut total = ModelUsage::default();
    let mut cost = Some(0.0);
    let mut cache_read = false;
    let mut cache_write = false;
    let mut reasoning = None;
    for (part, model) in &parts {
        let tokens = part.tokens;
        total.input_tokens += tokens.input;
        total.output_tokens += tokens.output;
        let written = tokens.cache_write + tokens.cache_write_1h;
        total.cache_read_tokens = Some(total.cache_read_tokens.unwrap_or(0) + tokens.cache_read);
        total.cache_write_tokens = Some(total.cache_write_tokens.unwrap_or(0) + written);
        cache_read |= part.cache_read;
        cache_write |= part.cache_write;
        if let Some(thinking) = part.reasoning {
            reasoning = Some(reasoning.unwrap_or(0) + thinking);
        }
        cost = match (cost, price_of(model)) {
            (Some(sum), Some(price)) => Some(sum + price::cost(&price, &tokens, ANTHROPIC_CACHE)),
            _ => None,
        };
    }
    if !(cache_read || raw.contains_key("cache_read_input_tokens")) {
        total.cache_read_tokens = None;
    }
    if !(cache_write || raw.contains_key("cache_creation_input_tokens")) {
        total.cache_write_tokens = None;
    }
    total.reasoning_tokens = reasoning;
    let fast = raw.get("speed").and_then(Value::as_str) == Some("fast");
    total.cost_usd = cost.map(|cost| {
        let cost = if fast { cost * 2.0 } else { cost };
        (cost * 1e10).round() / 1e10
    });
    total
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stop_reasons() {
        for (reason, stop) in [
            (Some("end_turn"), StopReason::End),
            (Some("tool_use"), StopReason::ToolCalls),
            (Some("max_tokens"), StopReason::MaxTokens),
            (Some("stop_sequence"), StopReason::StopSequence),
            (Some("refusal"), StopReason::Refusal),
            (Some("pause_turn"), StopReason::End),
            (Some("model_context_window_exceeded"), StopReason::End),
            (None, StopReason::End),
        ] {
            assert_eq!(stop_reason(reason), stop, "{reason:?}");
        }
    }

    #[test]
    fn echo_rules_around_a_fallback() {
        let blocks = vec![
            json!({"type": "thinking", "thinking": "", "signature": "a"}),
            json!({"type": "text", "text": "partial "}),
            json!({"type": "tool_use", "id": "toolu_x", "name": "n", "input": {}}),
            json!({"type": "server_tool_use", "id": "srv_1", "name": "web_search", "input": {}}),
            json!({"type": "web_search_tool_result", "tool_use_id": "srv_1", "content": []}),
            json!({"type": "server_tool_use", "id": "srv_2", "name": "web_search", "input": {}}),
            json!({"type": "redacted_thinking", "data": "x"}),
            json!({"type": "something_new"}),
            json!({"type": "fallback", "from": {"model": "claude-opus-5-5"}, "to": {"model": "claude-opus-5"}}),
            json!({"type": "thinking", "thinking": "", "signature": "b"}),
            json!({"type": "text", "text": "rest"}),
            json!({"type": "tool_use", "id": "toolu_y", "name": "n", "input": {}}),
        ];
        let echoed = echo_content(&blocks);
        let kinds: Vec<&str> = echoed.iter().filter_map(kind).collect();
        assert_eq!(
            kinds,
            vec![
                "text",
                "server_tool_use",
                "web_search_tool_result",
                "fallback",
                "thinking",
                "text",
                "tool_use"
            ]
        );
        let plain = vec![json!({"type": "thinking"}), json!({"type": "tool_use"})];
        assert_eq!(echo_content(&plain), plain);
    }

    #[test]
    fn usage_sums_iterations_and_prices_each() {
        let raw = json!({
            "input_tokens": 100, "output_tokens": 50,
            "cache_read_input_tokens": 0, "cache_creation_input_tokens": 0,
            "iterations": [
                {"type": "message", "model": "claude-opus-5-5", "input_tokens": 1000, "output_tokens": 10},
                {"type": "fallback_message", "model": "claude-opus-5", "input_tokens": 100, "output_tokens": 50}
            ]
        });
        let usage = usage(raw.as_object().unwrap(), "claude-opus-5", &BTreeMap::new());
        assert_eq!((usage.input_tokens, usage.output_tokens), (1100, 60));
        // 1000 × 4 + 10 × 20 + 100 × 5 + 50 × 25, per million
        assert_eq!(usage.cost_usd, Some(0.00595));
        assert_eq!(usage.cache_read_tokens, Some(0));

        let raw = json!({"input_tokens": 10, "output_tokens": 5, "speed": "fast",
                         "cache_creation_input_tokens": 1000, "cache_creation": {"ephemeral_1h_input_tokens": 400},
                         "output_tokens_details": {"thinking_tokens": 3}});
        let usage = usage_of(&raw, "claude-opus-5-5");
        assert_eq!(usage.cache_write_tokens, Some(1000));
        assert_eq!(usage.cache_read_tokens, None);
        assert_eq!(usage.reasoning_tokens, Some(3));
        // (10 × 4 + 5 × 20 + 600 × 5 + 400 × 8) × 2, per million
        assert_eq!(usage.cost_usd, Some(0.01268));

        assert_eq!(
            usage_of(
                &json!({"input_tokens": 1, "output_tokens": 1}),
                "unknown-model"
            )
            .cost_usd,
            None
        );
        let mut prices = BTreeMap::new();
        prices.insert("unknown-model".to_owned(), Price::new(1_000_000.0, 0.0));
        let priced = super::usage(
            json!({"input_tokens": 2, "output_tokens": 1})
                .as_object()
                .unwrap(),
            "unknown-model",
            &prices,
        );
        assert_eq!(priced.cost_usd, Some(2.0));
    }

    fn usage_of(raw: &Value, model: &str) -> ModelUsage {
        usage(raw.as_object().unwrap(), model, &BTreeMap::new())
    }
}
