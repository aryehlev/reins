//! The Streamable HTTP transport (MCP 2026-07-28, and the legacy shape of 2025-03-26 to
//! 2025-11-25).
//!
//! * Every message is a POST to the server's URL with `Content-Type: application/json` and
//!   `Accept: application/json, text/event-stream`. A modern request carries
//!   `MCP-Protocol-Version`, `Mcp-Method`, `Mcp-Name` (`tools/call`, `resources/read`,
//!   `prompts/get`) and the `Mcp-Param-*` headers of the tool's `x-mcp-header` parameters; a
//!   legacy request carries the negotiated `MCP-Protocol-Version` and the `Mcp-Session-Id` the
//!   server set when it answered `initialize`.
//! * The answer is one JSON body, or an SSE stream of notifications (and, from a legacy server,
//!   requests) that ends with the response. A body, and each event, is bounded by
//!   [`HttpOptions::max_response_bytes`]; the notifications of a stream by
//!   [`HttpOptions::max_notifications`]; the requests in flight by
//!   [`HttpOptions::max_concurrent`], and so are the messages without a response in flight
//!   (notifications, `notifications/cancelled`, answers to a legacy server's requests), which
//!   wait for a turn within [`HttpOptions::connect_ms`]. An answer is posted by the stream that
//!   carried the request before that stream is read further.
//! * Giving up on a request drops its response, which closes the connection: for a modern
//!   server that *is* the cancellation; a legacy server also gets `notifications/cancelled`.
//! * Redirects are never followed: the bearer token goes to the configured URL only.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use reins_core::call::DeltaSink;
use reins_models::reqwest;
use reins_models::sse::{SseError, SseEvent, SseParser};
use serde_json::{json, Map, Value};
use tokio::sync::{oneshot, Semaphore};
use tokio::task::AbortHandle;

use crate::config::{ConfigError, Diagnostics, EnvironmentSource, HttpOptions, ServerConfig};
use crate::connection::{self, Call, Ended, Reply, REPORTED_IGNORED_REQUESTS, SHOWN_NAME_BYTES};
use crate::content::cut;
use crate::headers::encode_header_value;
use crate::jsonrpc::{self, Incoming};
use crate::link::{Extras, HttpFailure};
use crate::PROTOCOL_VERSION;

/// The longest legacy session ID that is accepted.
const MAX_SESSION_ID_BYTES: usize = 256;
/// How much of the body of an error status is read, looking for a JSON-RPC error.
const ERROR_BODY_BYTES: usize = 64 * 1024;

/// Where an HTTP server is and how to authenticate to it. `Debug` never shows the token.
#[derive(Clone)]
pub(crate) struct HttpTarget {
    pub url: url::Url,
    token: Option<String>,
}

impl std::fmt::Debug for HttpTarget {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("HttpTarget")
            .field("url", &self.url.as_str())
            .field("token", &self.token.as_ref().map(|_| "<set>"))
            .finish()
    }
}

impl HttpTarget {
    /// Check the URL and read the token of a server.
    pub fn prepare(
        server: &str,
        config: &ServerConfig,
        environment: &EnvironmentSource,
    ) -> Result<Self, ConfigError> {
        config.check(server)?;
        let Some(text) = &config.url else {
            return Err(ConfigError::new(
                "/url",
                format!("the MCP server {server} has no url"),
            ));
        };
        let url = crate::config::check_url(text).map_err(|reason| {
            ConfigError::new(
                "/url",
                format!("the url of the MCP server {server} {reason}"),
            )
        })?;
        let token = match &config.token {
            None => None,
            Some(source) => Some(source.read(environment).map_err(|reason| {
                ConfigError::new(
                    "/token",
                    format!("the token of the MCP server {server}: {reason}"),
                )
            })?),
        };
        Ok(Self { url, token })
    }
}

/// The state of a legacy session.
#[derive(Clone, Debug, Default)]
struct Legacy {
    /// The negotiated version, once `initialize` was answered.
    version: Option<String>,
    /// The session ID the server set, if any.
    session: Option<String>,
    /// Whether `roots/list` requests are answered.
    roots: bool,
}

struct Pending {
    reply: oneshot::Sender<Reply>,
    task: Option<AbortHandle>,
    legacy: bool,
}

struct State {
    next_id: u64,
    pending: HashMap<u64, Pending>,
    ended: Option<Ended>,
    legacy: Option<Legacy>,
    batches: bool,
    /// Requests of the server on modern streams so far (only the first
    /// [`REPORTED_IGNORED_REQUESTS`] are reported).
    ignored: usize,
}

struct Inner {
    client: reqwest::Client,
    url: url::Url,
    authorization: Option<String>,
    label: String,
    diagnostics: Option<Diagnostics>,
    limits: HttpOptions,
    permits: Arc<Semaphore>,
    /// The messages without a response in flight ([`HttpOptions::max_concurrent`] of them).
    quiet: Arc<Semaphore>,
    state: Mutex<State>,
}

/// A request to send.
struct Outgoing {
    id: u64,
    method: String,
    body: Vec<u8>,
    headers: Vec<(String, String)>,
    progress: Option<DeltaSink>,
    roots: Option<Vec<Value>>,
    legacy: bool,
    session: bool,
}

/// A link to a server over Streamable HTTP. Dropping it ends its requests in flight.
pub(crate) struct HttpLink {
    inner: Arc<Inner>,
}

impl Drop for HttpLink {
    fn drop(&mut self) {
        self.inner.end(Ended::Stopped);
    }
}

impl HttpLink {
    /// A link to `target`. Nothing is sent yet.
    pub fn new(
        target: &HttpTarget,
        label: String,
        diagnostics: Option<Diagnostics>,
        limits: HttpOptions,
    ) -> Result<Arc<Self>, String> {
        let limits = limits.clamped();
        let mut builder = reqwest::Client::builder()
            .user_agent(concat!("reins-mcp/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(Duration::from_millis(limits.connect_ms))
            // Every request carries the token: a redirect is never followed.
            .redirect(reqwest::redirect::Policy::none());
        if crate::config::is_loopback(&target.url) {
            builder = builder.no_proxy();
        }
        let client = builder
            .build()
            .map_err(|error| format!("{label}: the HTTP client cannot be built: {error}"))?;
        Ok(Arc::new(Self {
            inner: Arc::new(Inner {
                client,
                url: target.url.clone(),
                authorization: target.token.as_ref().map(|token| format!("Bearer {token}")),
                label,
                diagnostics,
                permits: Arc::new(Semaphore::new(limits.max_concurrent)),
                quiet: Arc::new(Semaphore::new(limits.max_concurrent)),
                limits,
                state: Mutex::new(State {
                    next_id: 1,
                    pending: HashMap::new(),
                    ended: None,
                    legacy: None,
                    batches: false,
                    ignored: 0,
                }),
            }),
        }))
    }

    /// Send a request; its reply arrives on the returned [`Call`].
    pub fn call(
        &self,
        method: &str,
        mut params: Map<String, Value>,
        progress: Option<DeltaSink>,
        extras: Extras,
    ) -> Result<Call, Ended> {
        let (sender, reply) = oneshot::channel();
        let mut state = self.inner.lock();
        if let Some(ended) = &state.ended {
            return Err(ended.clone());
        }
        let id = state.next_id;
        state.next_id += 1;
        if progress.is_some() {
            let meta = params
                .entry("_meta")
                .or_insert_with(|| Value::Object(Map::new()));
            if let Value::Object(meta) = meta {
                meta.insert("progressToken".to_owned(), Value::from(id));
            }
        }
        let legacy = state.legacy.clone();
        let mut headers = self.inner.headers(method, legacy.as_ref());
        if legacy.is_none() {
            if let Some(name) = mcp_name(method, &params) {
                headers.push((
                    "Mcp-Name".to_owned(),
                    encode_header_value(name).into_owned(),
                ));
            }
            headers.extend(extras.headers);
        }
        let body = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        let outgoing = Outgoing {
            id,
            method: method.to_owned(),
            body: body.to_string().into_bytes(),
            headers,
            progress,
            roots: legacy
                .as_ref()
                .filter(|legacy| legacy.roots)
                .map(|_| extras.roots.unwrap_or_default()),
            legacy: legacy.is_some(),
            session: legacy
                .as_ref()
                .is_some_and(|legacy| legacy.session.is_some()),
        };
        state.pending.insert(
            id,
            Pending {
                reply: sender,
                task: None,
                legacy: legacy.is_some(),
            },
        );
        // The task cannot finish before its abort handle is stored: it needs the state lock,
        // which is held until then.
        let inner = self.inner.clone();
        let task = tokio::spawn(async move {
            let reply = inner.exchange(outgoing).await;
            inner.finish(id, reply);
        });
        if let Some(pending) = state.pending.get_mut(&id) {
            pending.task = Some(task.abort_handle());
        }
        Ok(Call { id, reply })
    }

    /// Post a notification (best effort, within [`HttpOptions::connect_ms`]).
    pub async fn notify(&self, method: &str, params: Option<Map<String, Value>>) {
        let legacy = {
            let state = self.inner.lock();
            if state.ended.is_some() {
                return;
            }
            state.legacy.clone()
        };
        let body = match params {
            Some(params) => json!({"jsonrpc": "2.0", "method": method, "params": params}),
            None => json!({"jsonrpc": "2.0", "method": method}),
        };
        let headers = self.inner.headers(method, legacy.as_ref());
        self.inner.post_quietly(body, headers, method).await;
    }

    /// Give up on the request `id`: its response stream is closed, and a legacy server gets
    /// `notifications/cancelled`.
    pub fn cancel(&self, id: u64, reason: &str) {
        let (pending, legacy) = {
            let mut state = self.inner.lock();
            let legacy = state.legacy.clone();
            (state.pending.remove(&id), legacy)
        };
        let Some(pending) = pending else { return };
        if let Some(task) = &pending.task {
            task.abort();
        }
        if pending.legacy {
            let inner = self.inner.clone();
            let body = json!({"jsonrpc": "2.0", "method": "notifications/cancelled",
                "params": {"requestId": id, "reason": reason}});
            let headers = inner.headers("notifications/cancelled", legacy.as_ref());
            tokio::spawn(async move {
                inner
                    .post_quietly(body, headers, "notifications/cancelled")
                    .await;
            });
        }
    }

    /// Give up on the request `id` without telling a legacy server.
    pub fn forget(&self, id: u64) {
        let pending = self.inner.lock().pending.remove(&id);
        if let Some(task) = pending.and_then(|pending| pending.task) {
            task.abort();
        }
    }

    /// End the link: requests in flight fail with [`Ended::Stopped`], and a legacy session is
    /// ended with `DELETE` (best effort, within `grace`).
    pub async fn stop(&self, grace: Duration) {
        let session = {
            let state = self.inner.lock();
            state
                .legacy
                .as_ref()
                .and_then(|legacy| legacy.session.is_some().then(|| legacy.clone()))
        };
        self.inner.end(Ended::Stopped);
        if let Some(legacy) = session {
            let mut request = self.inner.client.delete(self.inner.url.clone());
            for (name, value) in self.inner.headers("", Some(&legacy)) {
                if name != "Content-Type" && name != "Accept" {
                    request = request.header(name, value);
                }
            }
            match tokio::time::timeout(grace, request.send()).await {
                Ok(Ok(response)) => self.inner.say(&format!(
                    "the session was ended with DELETE (HTTP status {})",
                    response.status().as_u16()
                )),
                Ok(Err(error)) => self.inner.say(&format!(
                    "the session could not be ended with DELETE: {}",
                    describe_error(&error)
                )),
                Err(_) => self.inner.say(&format!(
                    "the session was not ended with DELETE within {} ms",
                    grace.as_millis()
                )),
            }
        }
    }

    /// End the link at once, without ending a legacy session.
    pub fn kill(&self) {
        self.inner.end(Ended::Stopped);
    }

    /// Why the link ended, once it has.
    pub fn ended(&self) -> Option<Ended> {
        self.inner.lock().ended.clone()
    }

    /// Accept JSON arrays of messages (a session of MCP 2025-03-26).
    pub fn accept_batches(&self) {
        self.inner.lock().batches = true;
    }

    /// The requests from now on are legacy requests.
    pub fn begin_legacy(&self, roots: bool) {
        self.inner.lock().legacy = Some(Legacy {
            roots,
            ..Legacy::default()
        });
    }

    /// The negotiated version of the legacy session.
    pub fn legacy_version(&self, version: &str) {
        if let Some(legacy) = &mut self.inner.lock().legacy {
            legacy.version = Some(version.to_owned());
        }
    }
}

/// The `Mcp-Name` of a request: `params.name` for `tools/call` and `prompts/get`, `params.uri`
/// for `resources/read`.
fn mcp_name<'a>(method: &str, params: &'a Map<String, Value>) -> Option<&'a str> {
    let member = match method {
        "tools/call" | "prompts/get" => "name",
        "resources/read" => "uri",
        _ => return None,
    };
    params.get(member).and_then(Value::as_str)
}

/// A reqwest error without the URL's query (which the configuration may hold): its kind and its
/// innermost cause.
fn describe_error(error: &reqwest::Error) -> String {
    let kind = if error.is_connect() {
        "connecting failed"
    } else if error.is_timeout() {
        "timed out"
    } else if error.is_body() || error.is_decode() {
        "reading the response failed"
    } else if error.is_request() {
        "sending the request failed"
    } else {
        "the request failed"
    };
    let mut source: Option<&dyn std::error::Error> = std::error::Error::source(error);
    let mut innermost = None;
    while let Some(cause) = source {
        innermost = Some(cause.to_string());
        source = cause.source();
    }
    match innermost {
        Some(cause) => format!("{kind}: {}", cut(&cause, 512)),
        None => kind.to_owned(),
    }
}

enum BodyError {
    TooLarge,
    Read(String),
}

/// Read a body of at most `limit` bytes.
async fn read_body(response: &mut reqwest::Response, limit: usize) -> Result<Vec<u8>, BodyError> {
    if response
        .content_length()
        .is_some_and(|length| length > limit as u64)
    {
        return Err(BodyError::TooLarge);
    }
    let mut body = Vec::new();
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                if body.len() + chunk.len() > limit {
                    return Err(BodyError::TooLarge);
                }
                body.extend_from_slice(&chunk);
            }
            Ok(None) => return Ok(body),
            Err(error) => return Err(BodyError::Read(describe_error(&error))),
        }
    }
}

/// Whether a session ID is 1 to 256 visible ASCII characters.
fn valid_session_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_SESSION_ID_BYTES
        && id.bytes().all(|byte| byte.is_ascii_graphic())
}

/// Counts of what a response stream carried besides its response.
#[derive(Default)]
struct Stream {
    notifications: usize,
    dropped: usize,
    /// Answers to requests of a legacy server, posted before the stream is read further.
    answers: Vec<(Value, String)>,
}

impl Inner {
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn say(&self, line: &str) {
        if let Some(diagnostics) = &self.diagnostics {
            diagnostics(&format!("[{}] {line}", self.label));
        }
    }

    /// End the link (once): every request in flight fails with `how`.
    fn end(&self, how: Ended) {
        let pending = {
            let mut state = self.lock();
            if state.ended.is_none() {
                state.ended = Some(how.clone());
            }
            std::mem::take(&mut state.pending)
        };
        for (_, pending) in pending {
            if let Some(task) = pending.task {
                task.abort();
            }
            let _ = pending.reply.send(Reply::Gone(how.clone()));
        }
    }

    fn finish(&self, id: u64, reply: Reply) {
        let pending = self.lock().pending.remove(&id);
        if let Some(pending) = pending {
            let _ = pending.reply.send(reply);
        }
    }

    /// The headers of a message with `method` (`""`: none of the method headers).
    fn headers(&self, method: &str, legacy: Option<&Legacy>) -> Vec<(String, String)> {
        let mut headers = vec![
            ("Content-Type".to_owned(), "application/json".to_owned()),
            (
                "Accept".to_owned(),
                "application/json, text/event-stream".to_owned(),
            ),
        ];
        match legacy {
            None => {
                headers.push((
                    "MCP-Protocol-Version".to_owned(),
                    PROTOCOL_VERSION.to_owned(),
                ));
                if !method.is_empty() {
                    headers.push((
                        "Mcp-Method".to_owned(),
                        encode_header_value(method).into_owned(),
                    ));
                }
            }
            Some(legacy) => {
                if method != "initialize" {
                    if let Some(version) = &legacy.version {
                        headers.push(("MCP-Protocol-Version".to_owned(), version.clone()));
                    }
                    if let Some(session) = &legacy.session {
                        headers.push(("Mcp-Session-Id".to_owned(), session.clone()));
                    }
                }
            }
        }
        headers
    }

    fn post(&self, body: Vec<u8>, headers: &[(String, String)]) -> reqwest::RequestBuilder {
        let mut request = self.client.post(self.url.clone()).body(body);
        for (name, value) in headers {
            request = request.header(name.as_str(), value.as_str());
        }
        if let Some(authorization) = &self.authorization {
            let mut value = match reqwest::header::HeaderValue::from_str(authorization) {
                Ok(value) => value,
                // A token is visible ASCII (checked when it was read).
                Err(_) => reqwest::header::HeaderValue::from_static(""),
            };
            value.set_sensitive(true);
            request = request.header(reqwest::header::AUTHORIZATION, value);
        }
        request
    }

    /// Post a message that has no response (a notification, an answer to a server request):
    /// a failure is a diagnostic. At most [`HttpOptions::max_concurrent`] are in flight; one
    /// that gets no turn within [`HttpOptions::connect_ms`] is not sent.
    async fn post_quietly(&self, body: Value, headers: Vec<(String, String)>, what: &str) {
        let bound = Duration::from_millis(self.limits.connect_ms);
        let what = cut(what, SHOWN_NAME_BYTES);
        let deadline = tokio::time::Instant::now() + bound;
        let _permit = match tokio::time::timeout_at(deadline, self.quiet.acquire()).await {
            Ok(Ok(permit)) => permit,
            Ok(Err(_)) => return,
            Err(_) => {
                self.say(&format!(
                    "the message {what:?} was not sent: {} messages were being sent for {} ms",
                    self.limits.max_concurrent,
                    bound.as_millis()
                ));
                return;
            }
        };
        let request = self.post(body.to_string().into_bytes(), &headers);
        match tokio::time::timeout_at(deadline, request.send()).await {
            Ok(Ok(response)) if response.status().is_success() => {}
            Ok(Ok(response)) => self.say(&format!(
                "answered the message {what:?} with HTTP status {}",
                response.status().as_u16()
            )),
            Ok(Err(error)) => self.say(&format!(
                "the message {what:?} could not be sent: {}",
                describe_error(&error)
            )),
            Err(_) => self.say(&format!(
                "the message {what:?} was not sent within {} ms",
                bound.as_millis()
            )),
        }
    }

    fn failure(
        &self,
        reason: &'static str,
        message: String,
        status: Option<u16>,
        retryable: bool,
    ) -> Reply {
        Reply::Http(HttpFailure {
            reason,
            message,
            status,
            limit: None,
            retryable,
        })
    }

    fn too_large(&self, what: &str, status: u16) -> Reply {
        Reply::Http(HttpFailure {
            reason: "response_too_large",
            message: format!(
                "answered with {what} larger than {} bytes",
                self.limits.max_response_bytes
            ),
            status: Some(status),
            limit: Some(self.limits.max_response_bytes),
            retryable: false,
        })
    }

    /// Send one request and wait for its response.
    async fn exchange(self: &Arc<Self>, outgoing: Outgoing) -> Reply {
        let Ok(_permit) = self.permits.clone().acquire_owned().await else {
            return Reply::Gone(Ended::Stopped);
        };
        let request = self.post(outgoing.body.clone(), &outgoing.headers);
        let mut response = match request.send().await {
            Ok(response) => response,
            Err(error) if error.is_connect() => {
                // Nothing reached the server: the call can be made again.
                return self.failure(
                    "server_unavailable",
                    format!("cannot be reached: {}", describe_error(&error)),
                    None,
                    true,
                );
            }
            Err(error) => {
                self.say(&format!(
                    "the request {:?} failed: {}",
                    cut(&outgoing.method, SHOWN_NAME_BYTES),
                    describe_error(&error)
                ));
                return Reply::Gone(Ended::Dropped);
            }
        };
        let status = response.status().as_u16();
        if !response.status().is_success() {
            return self.refused(&mut response, &outgoing).await;
        }
        if outgoing.method == "initialize" {
            if let Some(session) = response.headers().get("mcp-session-id") {
                match session.to_str().ok().filter(|id| valid_session_id(id)) {
                    Some(id) => {
                        if let Some(legacy) = &mut self.lock().legacy {
                            legacy.session = Some(id.to_owned());
                        }
                    }
                    None => {
                        return Reply::Malformed(format!(
                            "the session ID it set is not 1 to {MAX_SESSION_ID_BYTES} visible ASCII characters"
                        ))
                    }
                }
            }
        }
        if status == 202 {
            // Accepted with no body: the request has no response.
            return Reply::Gone(Ended::Dropped);
        }
        let media_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .map(|value| {
                value
                    .split(';')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase()
            })
            .unwrap_or_default();
        match media_type.as_str() {
            "application/json" => self.json(&mut response, &outgoing, status).await,
            "text/event-stream" => self.stream(&mut response, &outgoing, status).await,
            other => self.failure(
                "invalid_message",
                format!(
                    "answered with the content type {:?}, which is neither application/json nor text/event-stream",
                    cut(other, SHOWN_NAME_BYTES)
                ),
                Some(status),
                false,
            ),
        }
    }

    /// A response with a status other than 2xx.
    async fn refused(&self, response: &mut reqwest::Response, outgoing: &Outgoing) -> Reply {
        let status = response.status().as_u16();
        if matches!(status, 401 | 403) {
            return self.failure(
                "unauthorized",
                format!("refused the credentials (HTTP status {status})"),
                Some(status),
                false,
            );
        }
        if (300..400).contains(&status) {
            return self.failure(
                "http_status",
                format!("answered with HTTP status {status}; redirects are not followed"),
                Some(status),
                false,
            );
        }
        // A JSON-RPC error in the body is the server's answer (400 for the modern errors, 404
        // with -32601 for an unknown method).
        let limit = self.limits.max_response_bytes.min(ERROR_BODY_BYTES);
        if let Ok(body) = read_body(response, limit).await {
            if let Ok(value) = serde_json::from_slice::<Value>(&body) {
                if let Ok(Incoming::Response {
                    id,
                    outcome: Err(mut error),
                }) = jsonrpc::classify(value)
                {
                    if id.as_u64() == Some(outgoing.id) || id.is_null() {
                        error.http_status = Some(status);
                        return Reply::Error(error);
                    }
                }
            }
        }
        if status == 404 && outgoing.session {
            // The legacy session ended: this request was not processed.
            let ended = {
                let mut state = self.lock();
                if state.ended.is_none() {
                    state.ended = Some(Ended::SessionExpired);
                }
                state.ended.clone()
            };
            self.say("answered a request of the session with HTTP status 404: the session ended");
            return Reply::Gone(ended.unwrap_or(Ended::SessionExpired));
        }
        self.failure(
            "http_status",
            format!("answered with HTTP status {status}"),
            Some(status),
            status >= 500,
        )
    }

    /// A JSON body: one response (or, from a 2025-03-26 server, a batch that holds it).
    async fn json(
        self: &Arc<Self>,
        response: &mut reqwest::Response,
        outgoing: &Outgoing,
        status: u16,
    ) -> Reply {
        let body = match read_body(response, self.limits.max_response_bytes).await {
            Ok(body) => body,
            Err(BodyError::TooLarge) => return self.too_large("a body", status),
            Err(BodyError::Read(reason)) => {
                self.say(&format!("the response could not be read: {reason}"));
                return Reply::Gone(Ended::Dropped);
            }
        };
        let value: Value = match serde_json::from_slice(&body) {
            Ok(value) => value,
            Err(error) => {
                return self.failure(
                    "invalid_message",
                    format!("answered with a body that is not JSON ({error})"),
                    Some(status),
                    false,
                )
            }
        };
        let messages = match value {
            Value::Array(messages) if self.lock().batches && !messages.is_empty() => messages,
            other => vec![other],
        };
        let mut stream = Stream::default();
        for message in messages {
            let reply = self.message(message, outgoing, &mut stream);
            self.answer(&mut stream).await;
            if let Some(reply) = reply {
                return reply;
            }
        }
        self.failure(
            "invalid_message",
            "answered with a body that holds no response to the request".to_owned(),
            Some(status),
            false,
        )
    }

    /// An SSE stream: notifications and requests, then the response.
    async fn stream(
        self: &Arc<Self>,
        response: &mut reqwest::Response,
        outgoing: &Outgoing,
        status: u16,
    ) -> Reply {
        let mut parser = SseParser::with_limit(self.limits.max_response_bytes);
        let mut stream = Stream::default();
        let reply = loop {
            let chunk = match response.chunk().await {
                Ok(Some(chunk)) => chunk,
                Ok(None) => break None,
                Err(error) => {
                    self.say(&format!(
                        "the response stream broke off: {}",
                        describe_error(&error)
                    ));
                    break None;
                }
            };
            let events = match parser.push(&chunk) {
                Ok(events) => events,
                Err(SseError::TooLarge { .. }) => break Some(self.too_large("an event", status)),
            };
            let reply = events
                .into_iter()
                .find_map(|event| self.event(event, outgoing, &mut stream, status));
            // The server may wait for the answers before it goes on.
            self.answer(&mut stream).await;
            if let Some(reply) = reply {
                break Some(reply);
            }
        };
        let reply = reply.or_else(|| {
            parser
                .finish()
                .and_then(|event| self.event(event, outgoing, &mut stream, status))
        });
        self.answer(&mut stream).await;
        if stream.dropped > 0 {
            self.say(&format!(
                "sent {} more notifications on the stream of one request than the {} that are handled; they were dropped",
                stream.dropped, self.limits.max_notifications
            ));
        }
        reply.unwrap_or(Reply::Gone(Ended::Dropped))
    }

    /// Post the answers to the requests a legacy server sent on `stream`, one at a time.
    async fn answer(&self, stream: &mut Stream) {
        if stream.answers.is_empty() {
            return;
        }
        let legacy = self.lock().legacy.clone();
        for (answer, method) in std::mem::take(&mut stream.answers) {
            let headers = self.headers("", legacy.as_ref());
            self.post_quietly(answer, headers, &method).await;
        }
    }

    fn event(
        self: &Arc<Self>,
        event: SseEvent,
        outgoing: &Outgoing,
        stream: &mut Stream,
        status: u16,
    ) -> Option<Reply> {
        if event.kind() != "message" || event.data.trim().is_empty() {
            return None;
        }
        match serde_json::from_str::<Value>(&event.data) {
            Ok(message) => self.message(message, outgoing, stream),
            Err(error) => Some(self.failure(
                "invalid_message",
                format!("sent an event that is not JSON ({error})"),
                Some(status),
                false,
            )),
        }
    }

    /// One message of a response; `Some` when it is the response to `outgoing`.
    fn message(
        self: &Arc<Self>,
        message: Value,
        outgoing: &Outgoing,
        stream: &mut Stream,
    ) -> Option<Reply> {
        let message = match jsonrpc::classify(message) {
            Ok(message) => message,
            Err(reason) => {
                return Some(self.failure(
                    "invalid_message",
                    format!("sent something that is not a JSON-RPC message ({reason})"),
                    None,
                    false,
                ))
            }
        };
        match message {
            Incoming::Response { id, outcome } => {
                if id.as_u64() != Some(outgoing.id) {
                    self.say(&format!(
                        "discarded a response for the id {}, which is not the request of its stream",
                        cut(&id.to_string(), SHOWN_NAME_BYTES)
                    ));
                    return None;
                }
                Some(match outcome {
                    Ok(result) => Reply::Result(result),
                    Err(error) => Reply::Error(error),
                })
            }
            Incoming::BadResponse { id, reason } => {
                (id.as_u64() == Some(outgoing.id)).then_some(Reply::Malformed(reason))
            }
            Incoming::Notification { method, params } => {
                stream.notifications += 1;
                if stream.notifications > self.limits.max_notifications {
                    stream.dropped += 1;
                    return None;
                }
                match method.as_str() {
                    "notifications/progress" => match connection::progress_delta(params.as_ref()) {
                        Err(reason) => self.say(reason),
                        Ok(Some((token, delta))) if token == outgoing.id => {
                            if let Some(sink) = &outgoing.progress {
                                sink.send(delta);
                            }
                        }
                        Ok(_) => {}
                    },
                    "notifications/message" => self.say(&connection::log_line(params.as_ref())),
                    _ => {}
                }
                None
            }
            Incoming::Request { id, method, .. } => {
                let method = cut(&method, SHOWN_NAME_BYTES).to_owned();
                if !outgoing.legacy {
                    // A modern server MUST NOT send requests on a response stream; input arrives
                    // in InputRequiredResult.
                    let count = {
                        let mut state = self.lock();
                        state.ignored += 1;
                        state.ignored
                    };
                    if count <= REPORTED_IGNORED_REQUESTS {
                        self.say(&format!(
                            "sent the request {method:?} on the response stream of a modern request; it is ignored"
                        ));
                    }
                    if count == REPORTED_IGNORED_REQUESTS {
                        self.say(
                            "further requests from the server are ignored without a diagnostic",
                        );
                    }
                    return None;
                }
                stream.notifications += 1;
                if stream.notifications > self.limits.max_notifications {
                    stream.dropped += 1;
                    return None;
                }
                let answer = match (method.as_str(), &outgoing.roots) {
                    ("ping", _) => json!({"jsonrpc": "2.0", "id": id, "result": {}}),
                    ("roots/list", Some(roots)) => {
                        json!({"jsonrpc": "2.0", "id": id, "result": {"roots": roots}})
                    }
                    _ => {
                        self.say(&format!(
                            "sent the request {method:?}, which this client does not serve"
                        ));
                        json!({"jsonrpc": "2.0", "id": id, "error": {
                            "code": jsonrpc::METHOD_NOT_FOUND,
                            "message": format!("the client does not serve {method}")}})
                    }
                };
                stream.answers.push((answer, method));
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_ids_are_visible_ascii_and_bounded() {
        assert!(valid_session_id("1868a90c-1234"));
        assert!(valid_session_id(&"a".repeat(256)));
        assert!(!valid_session_id(&"a".repeat(257)));
        assert!(!valid_session_id(""));
        assert!(!valid_session_id("a b"));
        assert!(!valid_session_id("a\u{1}b"));
    }

    #[test]
    fn the_target_never_shows_its_token() {
        let target = HttpTarget {
            url: url::Url::parse("https://example.com/mcp").unwrap(),
            token: Some("very-secret-value".to_owned()),
        };
        let shown = format!("{target:?}");
        assert!(!shown.contains("very-secret-value"), "{shown}");
        assert!(shown.contains("<set>"), "{shown}");
    }

    #[test]
    fn the_name_header_comes_from_the_body() {
        let params = |value: Value| value.as_object().unwrap().clone();
        assert_eq!(
            mcp_name("tools/call", &params(json!({"name": "t"}))),
            Some("t")
        );
        assert_eq!(
            mcp_name("resources/read", &params(json!({"uri": "file:///x"}))),
            Some("file:///x")
        );
        assert_eq!(mcp_name("tools/list", &params(json!({"name": "t"}))), None);
    }
}
