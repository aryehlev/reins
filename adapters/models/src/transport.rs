//! The streaming exchange both providers share: send, classify failures, decode the event
//! stream, retry, and race everything against cancellation and the deadline.

use reins_core::call::{CancelToken, DeltaSink};
use reins_core::model::ModelOutput;
use reins_core::time::Clock;
use reins_protocol::{ErrorCode, ErrorObject};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde_json::{Map, Value};

use crate::env::Secret;
use crate::retry::{RetryHints, RetryPolicy, Sleeper};
use crate::sse::{SseEvent, SseParser};

/// The most bytes of an error response body an adapter reads.
const ERROR_BODY_LIMIT: usize = 64 * 1024;

/// Why one attempt failed, before it becomes the error object of the call. Boxed, so that
/// results carrying it stay small.
#[derive(Clone, Debug)]
pub(crate) struct Failure(Box<FailureFields>);

/// The members of a [`Failure`].
#[derive(Clone, Debug)]
pub(crate) struct FailureFields {
    pub code: ErrorCode,
    /// `data.reason`: `http_status`, `redirect`, `connection`, `stream_error`,
    /// `malformed_stream`, `incomplete_stream`, `unexpected_response`, `credentials`,
    /// `deadline`, ...
    pub reason: &'static str,
    pub message: String,
    pub retryable: bool,
    pub status: Option<u16>,
    pub error_type: Option<String>,
    pub error_code: Option<String>,
    pub request_id: Option<String>,
    pub hints: RetryHints,
    /// Further `data` members.
    pub data: Map<String, Value>,
}

impl std::ops::Deref for Failure {
    type Target = FailureFields;

    fn deref(&self) -> &FailureFields {
        &self.0
    }
}

impl std::ops::DerefMut for Failure {
    fn deref_mut(&mut self) -> &mut FailureFields {
        &mut self.0
    }
}

impl Failure {
    /// A `model_failed` failure that is not retryable.
    pub fn new(reason: &'static str, message: impl Into<String>) -> Self {
        Self(Box::new(FailureFields {
            code: ErrorCode::ModelFailed,
            reason,
            message: message.into(),
            retryable: false,
            status: None,
            error_type: None,
            error_code: None,
            request_id: None,
            hints: RetryHints::default(),
            data: Map::new(),
        }))
    }

    /// Set whether a retry may help.
    pub fn retryable(mut self, retryable: bool) -> Self {
        self.retryable = retryable;
        self
    }

    /// The error object of the call.
    pub fn into_error(self, provider: &str, attempts: u32, secret: Option<&Secret>) -> ErrorObject {
        let FailureFields {
            code,
            reason,
            message,
            retryable,
            status,
            error_type,
            error_code,
            request_id,
            hints,
            mut data,
        } = *self.0;
        data.insert("provider".into(), Value::from(provider));
        data.insert("reason".into(), Value::from(reason));
        if let Some(status) = status {
            data.insert("status".into(), Value::from(status));
        }
        if let Some(error_type) = error_type {
            data.insert("type".into(), Value::from(error_type));
        }
        if let Some(error_code) = error_code {
            data.insert("error_code".into(), Value::from(error_code));
        }
        if let Some(request_id) = request_id {
            data.insert("request_id".into(), Value::from(request_id));
        }
        if let Some(retry_after_ms) = hints.retry_after_ms {
            data.insert("retry_after_ms".into(), Value::from(retry_after_ms));
        }
        if attempts > 0 {
            data.insert("attempts".into(), Value::from(attempts));
        }
        let mut error = ErrorObject::new(code, message);
        error.retryable = Some(retryable);
        error.data = Some(data);
        redact_error(error, secret)
    }
}

/// A `validation_failed` error with `data.stage`, `data.path` and `data.reason`.
pub(crate) fn invalid(stage: &str, path: &str, reason: impl Into<String>) -> ErrorObject {
    let reason = reason.into();
    ErrorObject::new(
        ErrorCode::ValidationFailed,
        format!("{stage} validation failed at {path:?}: {reason}"),
    )
    .with_data("stage", stage)
    .with_data("path", path)
    .with_data("reason", reason)
    .with_retryable(false)
}

/// Remove a credential from an error object.
pub(crate) fn redact_error(mut error: ErrorObject, secret: Option<&Secret>) -> ErrorObject {
    if let Some(secret) = secret {
        error.message = secret.redact(&error.message);
        if let Some(data) = error.data.take() {
            let mut value = Value::Object(data);
            secret.redact_value(&mut value);
            if let Value::Object(data) = value {
                error.data = Some(data);
            }
        }
    }
    error
}

/// The headers of a request: `plain`, then the credential (`authorization` gets `Bearer `
/// before it), marked sensitive so that it is never printed.
pub(crate) fn headers(
    plain: &[(String, String)],
    credential: Option<(HeaderName, &Secret)>,
) -> Result<HeaderMap, Failure> {
    let mut headers = HeaderMap::new();
    for (name, value) in plain {
        let name = HeaderName::from_bytes(name.as_bytes())
            .map_err(|_| Failure::new("request", format!("{name} is not a header name")))?;
        let value = HeaderValue::from_str(value).map_err(|_| {
            Failure::new(
                "request",
                format!("the value of {name} is not a header value"),
            )
        })?;
        headers.insert(name, value);
    }
    if let Some((name, secret)) = credential {
        let text = if name == reqwest::header::AUTHORIZATION {
            format!("Bearer {}", secret.expose())
        } else {
            secret.expose().to_owned()
        };
        let mut value = HeaderValue::from_str(&text).map_err(|_| {
            Failure::new(
                "credentials",
                format!(
                    "the credential in {} is not a valid header value",
                    secret.variable()
                ),
            )
        })?;
        value.set_sensitive(true);
        headers.insert(name, value);
    }
    Ok(headers)
}

/// What differs between providers in the exchange.
pub(crate) trait Dialect: Send + Sync {
    type Decoder: Decoder;

    /// A fresh decoder for one attempt.
    fn decoder(&self) -> Self::Decoder;

    /// Classify a response with a status other than 2xx.
    fn http_failure(&self, status: u16, headers: &HeaderMap, body: &[u8]) -> Failure;

    /// The request ID the provider put in the response headers.
    fn request_id(&self, headers: &HeaderMap) -> Option<String>;
}

/// Turns the events of one stream into deltas and, at the end, the output.
pub(crate) trait Decoder: Send {
    /// Handle one event. `Ok(true)` means the stream is complete and nothing more is read.
    fn event(&mut self, event: SseEvent, emit: &mut Emitter<'_>) -> Result<bool, Failure>;

    /// The output, once the stream ended. `complete` says whether the decoder reported the end
    /// itself (or the body just stopped).
    fn finish(self, complete: bool) -> Result<ModelOutput, Failure>;
}

/// Hands deltas to the call's sink, redacted, and counts them.
pub(crate) struct Emitter<'a> {
    sink: &'a DeltaSink,
    secret: Option<&'a Secret>,
    emitted: u64,
}

impl Emitter<'_> {
    /// Emit one delta.
    pub fn send(&mut self, mut delta: Value) {
        if let Some(secret) = self.secret {
            secret.redact_value(&mut delta);
        }
        self.emitted += 1;
        self.sink.send(delta);
    }
}

/// Everything one call needs besides the request and the dialect.
pub(crate) struct Exchange<'a> {
    pub provider: &'a str,
    pub clock: &'a dyn Clock,
    pub sleeper: &'a dyn Sleeper,
    pub retry: RetryPolicy,
    pub secret: Option<&'a Secret>,
    pub deltas: &'a DeltaSink,
    pub cancel: &'a CancelToken,
    pub deadline_ms: u64,
}

/// Run a streaming call with retries.
pub(crate) async fn run<D: Dialect>(
    exchange: Exchange<'_>,
    dialect: &D,
    request: impl Fn() -> reqwest::RequestBuilder,
) -> Result<ModelOutput, ErrorObject> {
    let Exchange {
        provider,
        clock,
        sleeper,
        retry,
        secret,
        deltas,
        cancel,
        deadline_ms,
    } = exchange;
    let deadline_at = clock.now_ms().saturating_add(deadline_ms);
    let deadline = || {
        Failure::new(
            "deadline",
            format!("{provider}: the model call did not finish within {deadline_ms} ms"),
        )
        .retryable(true)
    };
    let deadline_error = |attempts: u32| {
        let cause = ErrorObject::new(
            ErrorCode::DeadlineExceeded,
            format!("the model call did not finish within {deadline_ms} ms"),
        )
        .with_data("deadline_ms", deadline_ms);
        let mut failure = deadline();
        failure.data.insert("cause".into(), cause.to_value());
        failure.into_error(provider, attempts, secret)
    };
    let cancelled = || {
        ErrorObject::new(
            ErrorCode::Cancelled,
            format!("{provider}: the model call was cancelled"),
        )
    };
    let mut emitter = Emitter {
        sink: deltas,
        secret,
        emitted: 0,
    };
    let mut attempts: u32 = 0;
    loop {
        if cancel.is_cancelled() {
            return Err(cancelled());
        }
        attempts += 1;
        let outcome = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(cancelled()),
            _ = clock.sleep_until(deadline_at) => return Err(deadline_error(attempts)),
            outcome = attempt(dialect, request(), &mut emitter) => outcome,
        };
        let failure = match outcome {
            Ok(mut output) => {
                if let Some(secret) = secret {
                    secret.redact_value(&mut output.value);
                }
                return Ok(output);
            }
            Err(failure) => failure,
        };
        let wanted = failure.hints.should_retry.unwrap_or(failure.retryable);
        if !wanted || attempts > retry.max_retries || emitter.emitted > 0 {
            return Err(failure.into_error(provider, attempts, secret));
        }
        let pause = match failure.hints.retry_after_ms {
            Some(asked) if asked > retry.max_retry_after_ms => {
                return Err(failure.into_error(provider, attempts, secret));
            }
            Some(asked) => asked,
            None => retry.backoff_ms(attempts),
        };
        if clock.now_ms().saturating_add(pause) >= deadline_at {
            return Err(failure.into_error(provider, attempts, secret));
        }
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(cancelled()),
            _ = clock.sleep_until(deadline_at) => return Err(deadline_error(attempts)),
            _ = sleeper.sleep(pause) => {}
        }
    }
}

async fn attempt<D: Dialect>(
    dialect: &D,
    request: reqwest::RequestBuilder,
    emitter: &mut Emitter<'_>,
) -> Result<ModelOutput, Failure> {
    let mut response = request.send().await.map_err(connection_failure)?;
    let status = response.status().as_u16();
    let request_id = dialect.request_id(response.headers());
    if response.status().is_redirection() {
        return Err(redirect_failure(status, response.headers(), request_id));
    }
    if !response.status().is_success() {
        let headers = response.headers().clone();
        let body = read_bounded(&mut response, ERROR_BODY_LIMIT).await;
        let mut failure = dialect.http_failure(status, &headers, &body);
        failure.status = Some(status);
        failure.hints = RetryHints::from_headers(&headers);
        if failure.request_id.is_none() {
            failure.request_id = request_id;
        }
        return Err(failure);
    }
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_ascii_lowercase);
    if let Some(content_type) = content_type {
        if !content_type.starts_with("text/event-stream") {
            let body = read_bounded(&mut response, 512).await;
            let mut failure = Failure::new(
                "unexpected_response",
                format!(
                    "expected an event stream, got {content_type}: {}",
                    excerpt(&String::from_utf8_lossy(&body), 512)
                ),
            );
            failure.status = Some(status);
            failure.request_id = request_id;
            return Err(failure);
        }
    }
    let with_id = |mut failure: Failure| {
        if failure.request_id.is_none() {
            failure.request_id.clone_from(&request_id);
        }
        failure
    };
    let mut parser = SseParser::new();
    let mut decoder = dialect.decoder();
    loop {
        let chunk = match response.chunk().await {
            Ok(chunk) => chunk,
            Err(error) => {
                let mut failure = connection_failure(error);
                failure.message = format!("the stream broke off: {}", failure.message);
                return Err(with_id(failure));
            }
        };
        let Some(chunk) = chunk else {
            let complete = match parser.finish() {
                Some(event) => decoder.event(event, emitter).map_err(with_id)?,
                None => false,
            };
            return decoder.finish(complete).map_err(with_id);
        };
        let events = parser.push(&chunk).map_err(|error| {
            with_id(Failure::new("malformed_stream", error.to_string()).retryable(true))
        })?;
        for event in events {
            if decoder.event(event, emitter).map_err(with_id)? {
                return decoder.finish(true).map_err(with_id);
            }
        }
    }
}

/// The failure of a response that redirects: redirects are never followed (see
/// [`crate::client_builder`]). Only the host of the `location` is reported, since its path or
/// query could carry something that should not be logged.
fn redirect_failure(status: u16, headers: &HeaderMap, request_id: Option<String>) -> Failure {
    let host = headers
        .get(reqwest::header::LOCATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|location| reqwest::Url::parse(location).ok())
        .and_then(|url| url.host_str().map(str::to_owned));
    let mut failure = Failure::new(
        "redirect",
        match &host {
            Some(host) => format!(
                "the provider answered with a redirect (HTTP {status}) to {host}; redirects are \
                 not followed, so that the credential only goes to the configured base_url"
            ),
            None => format!(
                "the provider answered with a redirect (HTTP {status}); redirects are not \
                 followed, so that the credential only goes to the configured base_url"
            ),
        },
    );
    failure.status = Some(status);
    failure.request_id = request_id;
    if let Some(host) = host {
        failure
            .data
            .insert("location_host".into(), Value::from(host));
    }
    failure
}

fn connection_failure(error: reqwest::Error) -> Failure {
    let mut message = error.to_string();
    let mut source = std::error::Error::source(&error);
    while let Some(cause) = source {
        message.push_str(": ");
        message.push_str(&cause.to_string());
        source = cause.source();
    }
    Failure::new("connection", message).retryable(true)
}

async fn read_bounded(response: &mut reqwest::Response, limit: usize) -> Vec<u8> {
    let mut body = Vec::new();
    while body.len() < limit {
        match response.chunk().await {
            Ok(Some(chunk)) => body.extend_from_slice(&chunk),
            _ => break,
        }
    }
    body.truncate(limit);
    body
}

/// The first `limit` characters of `text`, with an ellipsis when it was longer.
pub(crate) fn excerpt(text: &str, limit: usize) -> String {
    match text.char_indices().nth(limit) {
        None => text.to_owned(),
        Some((cut, _)) => format!("{}...", &text[..cut]),
    }
}
