//! One HTTP request, examined in the order of protocol section 11.3.

use std::collections::BTreeSet;
use std::fmt;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use http::header::{self, HeaderMap, HeaderValue};
use http::request::Parts;
use http::{Method, Request, Response, StatusCode};
use hyper::body::Body as _;
use reins_protocol::adapter::{LeaseParams, WorkerAnnouncement};
use reins_protocol::codec::{self, LineError};
use reins_protocol::common::ProtocolRange;
use reins_protocol::host::{
    ArtifactParams, CancelParams, EventsParams, ResolveParams, ResolveResponse, ResultParams,
    ResumeParams, SignalParams, StartParams,
};
use reins_protocol::http::{
    decode_path_segment, BodyRefusal, Operation, Role, UnauthorizedReason, MAX_BODY_BYTES,
};
use reins_protocol::ident::{Id, Name};
use reins_protocol::schema::{self, Definition};
use reins_protocol::{ErrorCode, ErrorObject};
use serde::de::DeserializeOwned;
use serde_json::{json, Map, Value};
use tokio::sync::OwnedSemaphorePermit;

use super::auth::Principal;
use super::{sse, Body, Received, Shared};
use crate::lease::{Leased, Step};
use crate::ops::{HostOp, Origin};

/// The longest request target (path and query) the endpoint takes; a longer one is 414. Twice
/// what section 11.7 requires.
pub(super) const MAX_TARGET_BYTES: usize = 8192;

/// The largest header section the endpoint takes; a larger one is 431. Twice what section 11.7
/// requires.
pub(super) const MAX_HEADER_BYTES: usize = 32 * 1024;

/// The largest integer of a query parameter: 2^53 − 1 (section 11.3).
const MAX_QUERY_INTEGER: u64 = (1 << 53) - 1;

/// How long a client waits after `Retry-After` for a busy principal or a full runtime.
const RETRY_AFTER_SECONDS: u64 = 1;

/// The request could not be read in time: the connection is closed (a transport failure).
#[derive(Debug)]
pub(super) struct Aborted;

impl fmt::Display for Aborted {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("the request was not received in time")
    }
}

impl std::error::Error for Aborted {}

/// A response with a JSON body. A body larger than [`MAX_BODY_BYTES`] is not sent (section
/// 11.7): the answer is the error `internal` instead, as on the pipe for a reply that does not fit
/// on a line.
pub(super) fn json_response(status: StatusCode, body: &Value) -> Response<Body> {
    let bytes = serde_json::to_vec(body).unwrap_or_else(|_| b"{}".to_vec());
    if bytes.len() > MAX_BODY_BYTES {
        let error = ErrorObject::new(
            ErrorCode::Internal,
            format!(
                "the reply cannot be written: it is {} bytes, larger than {MAX_BODY_BYTES}",
                bytes.len()
            ),
        );
        return json_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            &json!({ "error": error }),
        );
    }
    let mut response = Response::new(Body::Full(Some(Bytes::from(bytes))));
    *response.status_mut() = status;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    response
}

/// The response of a failed operation: `ErrorBody` with the status of section 11.1.
pub(super) fn error_response(error: ErrorObject) -> Response<Body> {
    let status =
        StatusCode::from_u16(error.code.http_status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let retry = error.code == ErrorCode::Internal
        && error
            .data
            .as_ref()
            .and_then(|data| data.get("reason"))
            .and_then(Value::as_str)
            == Some("too_many_requests");
    let mut response = json_response(status, &json!({ "error": error }));
    if retry {
        retry_after(&mut response, RETRY_AFTER_SECONDS);
    }
    response
}

pub(super) fn retry_after(response: &mut Response<Body>, seconds: u64) {
    response
        .headers_mut()
        .insert(header::RETRY_AFTER, HeaderValue::from(seconds.max(1)));
}

/// A refusal of the HTTP layer, without a protocol body (414, 431).
fn plain(status: StatusCode, text: &'static str) -> Response<Body> {
    let mut response = Response::new(Body::Full(Some(Bytes::from_static(text.as_bytes()))));
    *response.status_mut() = status;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    response
        .headers_mut()
        .insert(header::CONNECTION, HeaderValue::from_static("close"));
    response
}

fn unauthorized(reason: UnauthorizedReason) -> Response<Body> {
    let message = match reason {
        UnauthorizedReason::TokenMissing => {
            "a bearer token is required: Authorization: Bearer <token>"
        }
        UnauthorizedReason::TokenInvalid => "the bearer token is not valid",
        UnauthorizedReason::NotPermitted => "the principal of the token may not do this",
        UnauthorizedReason::IdentityNotAllowed => {
            "the principal of the token may not resolve in the name of another identity"
        }
    };
    let error =
        ErrorObject::new(ErrorCode::Unauthorized, message).with_data("reason", reason.as_str());
    let mut response = error_response(error);
    if let Ok(value) = HeaderValue::from_str(&reason.www_authenticate()) {
        response
            .headers_mut()
            .insert(header::WWW_AUTHENTICATE, value);
    }
    response
}

fn refusal(refusal: BodyRefusal, message: impl Into<String>) -> ErrorObject {
    let error =
        ErrorObject::invalid_message(message, Some("")).with_data("reason", refusal.as_str());
    if refusal == BodyRefusal::TooLarge {
        error.with_data("limit", MAX_BODY_BYTES)
    } else {
        error
    }
}

/// The origin of a request, when CORS is configured for it.
fn cors_origin(shared: &Shared, headers: &HeaderMap) -> Option<HeaderValue> {
    let cors = shared.settings.cors.as_ref()?;
    let origin = headers.get(header::ORIGIN)?;
    let text = origin.to_str().ok()?;
    cors.origins
        .iter()
        .any(|allowed| allowed == text)
        .then(|| origin.clone())
}

/// Answer one request.
pub(super) async fn handle(
    shared: Arc<Shared>,
    request: Request<Received>,
) -> Result<Response<Body>, Aborted> {
    let origin = cors_origin(&shared, request.headers());
    let mut response = examine(&shared, request, origin.is_some()).await?;
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    if let Some(origin) = origin {
        headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin);
        headers.insert(header::VARY, HeaderValue::from_static("Origin"));
        headers.insert(
            header::ACCESS_CONTROL_EXPOSE_HEADERS,
            HeaderValue::from_static("Retry-After, WWW-Authenticate"),
        );
    }
    Ok(response)
}

async fn examine(
    shared: &Arc<Shared>,
    request: Request<Received>,
    cors: bool,
) -> Result<Response<Body>, Aborted> {
    // 1. Limits of the HTTP layer.
    let target = request
        .uri()
        .path_and_query()
        .map_or(request.uri().path(), |target| target.as_str());
    if target.len() > MAX_TARGET_BYTES {
        return Ok(plain(
            StatusCode::URI_TOO_LONG,
            "the request target is too long\n",
        ));
    }
    let header_bytes: usize = request
        .headers()
        .iter()
        .map(|(name, value)| name.as_str().len() + value.len() + 4)
        .sum();
    if header_bytes > MAX_HEADER_BYTES {
        return Ok(plain(
            StatusCode::REQUEST_HEADER_FIELDS_TOO_LARGE,
            "the header section is too large\n",
        ));
    }
    // A CORS preflight carries no credentials; it reveals nothing but the CORS settings.
    if request.method() == Method::OPTIONS && shared.settings.cors.is_some() {
        let mut response = Response::new(Body::Empty);
        *response.status_mut() = StatusCode::NO_CONTENT;
        if cors {
            let headers = response.headers_mut();
            headers.insert(
                header::ACCESS_CONTROL_ALLOW_METHODS,
                HeaderValue::from_static("GET, POST"),
            );
            headers.insert(
                header::ACCESS_CONTROL_ALLOW_HEADERS,
                HeaderValue::from_static("Authorization, Content-Type, Last-Event-ID, Accept"),
            );
            headers.insert(
                header::ACCESS_CONTROL_MAX_AGE,
                HeaderValue::from_static("600"),
            );
        }
        return Ok(response);
    }
    // 2. Authentication: nothing else is looked at before it, the body included. More than one
    // Authorization header is a malformed one.
    let mut authorization = request.headers().get_all(header::AUTHORIZATION).iter();
    let presented = match (authorization.next(), authorization.next()) {
        (Some(value), None) => Some(value.as_bytes()),
        _ => None,
    };
    let principal = match shared.principals.authenticate(presented) {
        Ok(principal) => principal,
        Err(reason) => return Ok(unauthorized(reason)),
    };
    let Ok(permit) = shared.inflight.clone().try_acquire_owned() else {
        let limit = shared.settings.limits.requests_in_flight;
        return Ok(error_response(
            ErrorObject::new(
                ErrorCode::Internal,
                format!("the runtime serves {limit} requests at once, the most it serves; try again later"),
            )
            .with_retryable(true)
            .with_data("reason", "too_many_requests"),
        ));
    };
    // 3. Version.
    let path = request.uri().path().to_owned();
    if let Some(received) = other_version(&path) {
        return Ok(error_response(ErrorObject::unsupported_version(
            received,
            ProtocolRange::SUPPORTED,
        )));
    }
    // 4. Route.
    let method = request.method().clone();
    let stream = accepts_event_stream(request.headers());
    let Some((operation, raw)) = route(&method, &path, stream) else {
        return Ok(error_response(
            ErrorObject::new(
                ErrorCode::UnsupportedOp,
                format!("no operation is {method} {path}"),
            )
            .with_data("op", format!("{method} {path}")),
        ));
    };
    // 5. Permission.
    let permitted = match operation.role {
        Role::Host => principal.host,
        Role::Worker => {
            let worker = raw
                .iter()
                .find(|(name, _)| *name == "worker")
                .and_then(|(_, segment)| decode_path_segment(segment))
                .filter(|worker| worker.parse::<Name>().is_ok());
            // A name that does not decode fails at step 7, which reveals nothing.
            worker.is_none_or(|worker| principal.workers.contains(&worker))
        }
    };
    if !permitted {
        return Ok(unauthorized(UnauthorizedReason::NotPermitted));
    }
    let (parts, body) = request.into_parts();
    let mut params = match path_params(&raw) {
        Ok(params) => params,
        Err(error) => return Ok(error_response(error)),
    };
    if operation.role == Role::Worker
        && matches!(
            operation.name,
            "stream" | "renew" | "reply" | "artifact_read" | "artifact_put"
        )
    {
        // Section 11.6: the lease is examined first, then the body.
        let worker = params["worker"].as_str().unwrap_or_default().to_owned();
        let lease = params["lease"].as_str().unwrap_or_default().to_owned();
        if let Err(error) = shared.remote.check(&worker, &principal.name, &lease) {
            return Ok(error_response(error));
        }
    }
    // 6. Body.
    let body = match read_body(shared, &parts, body).await? {
        Ok(body) => body,
        // A body refused unread ends the connection after the response: hyper closes a
        // connection whose request body was not read to its end.
        Err(error) => return Ok(error_response(error)),
    };
    // 7 and 8. Parameters and the operation. A remote-worker step has no query parameters, so
    // any query refuses it (section 11.3), as one a host operation does not take.
    if let Err(error) = query_params(&operation, parts.uri.query(), &mut params) {
        return Ok(error_response(error));
    }
    let response = match operation.role {
        Role::Host => {
            let headers = &parts.headers;
            host(shared, &principal, operation, headers, params, body, permit).await
        }
        Role::Worker => worker(shared, &principal, operation, params, body).await,
    };
    Ok(response.unwrap_or_else(|error| error_response(strip_params(error))))
}

/// The version of a path that starts with `/v<n>/` for another `n` than 1.
fn other_version(path: &str) -> Option<u64> {
    let rest = path.strip_prefix("/v")?;
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    if digits.is_empty() || !rest[digits.len()..].starts_with('/') {
        return None;
    }
    let version = digits.parse::<u64>().unwrap_or(u64::MAX);
    (version != 1).then_some(version)
}

/// Whether `Accept` lists `text/event-stream` with a quality above zero (section 11.5).
fn accepts_event_stream(headers: &HeaderMap) -> bool {
    headers.get_all(header::ACCEPT).iter().any(|value| {
        value.to_str().is_ok_and(|value| {
            value.split(',').any(|range| {
                let mut parts = range.split(';');
                let media = parts.next().unwrap_or("").trim();
                if !media.eq_ignore_ascii_case("text/event-stream") {
                    return false;
                }
                parts.all(|parameter| {
                    let (name, value) = parameter.split_once('=').unwrap_or((parameter, ""));
                    if !name.trim().eq_ignore_ascii_case("q") {
                        return true;
                    }
                    value
                        .trim()
                        .parse::<f32>()
                        .map_or(true, |quality| quality > 0.0)
                })
            })
        })
    })
}

/// The operation of a method and a path, with its raw path parameters. A path parameter is
/// any non-empty segment here; it is decoded and checked at step 7.
fn route<'a>(
    method: &Method,
    path: &'a str,
    stream: bool,
) -> Option<(Operation, Vec<(&'static str, &'a str)>)> {
    let method = match *method {
        Method::GET => reins_protocol::http::Method::Get,
        Method::POST => reins_protocol::http::Method::Post,
        _ => return None,
    };
    Operation::ALL.into_iter().find_map(|operation| {
        if operation.method != method {
            return None;
        }
        if operation.path == Operation::EVENTS.path && (operation == Operation::SUBSCRIBE) != stream
        {
            return None;
        }
        let mut template = operation.path.split('/');
        let mut given = path.split('/');
        let mut parameters = Vec::new();
        loop {
            match (template.next(), given.next()) {
                (None, None) => return Some((operation, parameters)),
                (Some(expected), Some(segment)) => {
                    match expected
                        .strip_prefix('{')
                        .and_then(|rest| rest.strip_suffix('}'))
                    {
                        Some(name) if !segment.is_empty() => parameters.push((name, segment)),
                        Some(_) => return None,
                        None if expected == segment => {}
                        None => return None,
                    }
                }
                _ => return None,
            }
        }
    })
}

/// Decode the path parameters, each exactly once, and check them (step 7).
fn path_params(raw: &[(&'static str, &str)]) -> Result<Map<String, Value>, ErrorObject> {
    let mut params = Map::new();
    for (name, segment) in raw {
        let decoded = decode_path_segment(segment).filter(|value| {
            if *name == "worker" {
                value.parse::<Name>().is_ok()
            } else {
                value.parse::<Id>().is_ok()
            }
        });
        let Some(decoded) = decoded else {
            let what = if *name == "worker" {
                "a worker name"
            } else {
                "an identifier"
            };
            return Err(ErrorObject::invalid_message(
                format!("the path parameter {name} does not decode to {what}"),
                Some(&format!("/{name}")),
            ));
        };
        params.insert((*name).to_owned(), Value::String(decoded));
    }
    Ok(params)
}

/// A JSON Pointer token.
fn pointer_token(name: &str) -> String {
    name.replace('~', "~0").replace('/', "~1")
}

/// Add the query parameters (step 7): only the operation's, each once, integers only.
fn query_params(
    operation: &Operation,
    query: Option<&str>,
    params: &mut Map<String, Value>,
) -> Result<(), ErrorObject> {
    let Some(query) = query else {
        return Ok(());
    };
    let mut seen = BTreeSet::new();
    for pair in query.split('&') {
        let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
        let shown = decode_path_segment(name).unwrap_or_else(|| name.to_owned());
        let path = format!("/{}", pointer_token(&shown));
        if !operation.query.contains(&name) {
            let allowed = if operation.query.is_empty() {
                "none".to_owned()
            } else {
                operation.query.join(", ")
            };
            return Err(ErrorObject::invalid_message(
                format!(
                    "{shown:?} is not a query parameter of {} (allowed: {allowed})",
                    operation.name
                ),
                Some(&path),
            ));
        }
        if !seen.insert(name) {
            return Err(ErrorObject::invalid_message(
                format!("the query parameter {name} is given twice"),
                Some(&path),
            ));
        }
        // The `run` of `artifact_read` is a run ID, percent-decoded (revision 1.4); the schema
        // of the step checks it.
        if name == "run" {
            let run = decode_path_segment(value).ok_or_else(|| {
                ErrorObject::invalid_message(
                    "the query parameter run is not valid UTF-8",
                    Some(&path),
                )
            })?;
            params.insert(name.to_owned(), Value::from(run));
            continue;
        }
        let number = integer(value).ok_or_else(|| {
            ErrorObject::invalid_message(
                format!(
                    "the query parameter {name} is an integer from 0 to 2^53 - 1 in decimal without sign or leading zeros"
                ),
                Some(&path),
            )
        })?;
        params.insert(name.to_owned(), Value::from(number));
    }
    Ok(())
}

/// An integer of a query parameter or of `Last-Event-ID`: `0|[1-9][0-9]*`, at most 2^53 − 1.
fn integer(text: &str) -> Option<u64> {
    let valid = text == "0"
        || (!text.is_empty()
            && !text.starts_with('0')
            && text.len() <= 16
            && text.bytes().all(|byte| byte.is_ascii_digit()));
    if !valid {
        return None;
    }
    text.parse::<u64>()
        .ok()
        .filter(|number| *number <= MAX_QUERY_INTEGER)
}

/// Whether a `Content-Type` is `application/json`, optionally with `charset=utf-8`.
fn is_json(value: &HeaderValue) -> bool {
    let Ok(value) = value.to_str() else {
        return false;
    };
    let mut parts = value.split(';');
    if !parts
        .next()
        .is_some_and(|media| media.trim().eq_ignore_ascii_case("application/json"))
    {
        return false;
    }
    parts.all(|parameter| {
        let (name, value) = parameter.split_once('=').unwrap_or((parameter, ""));
        name.trim().eq_ignore_ascii_case("charset")
            && value.trim().trim_matches('"').eq_ignore_ascii_case("utf-8")
    })
}

/// A request body: `None` when there is none.
type ParsedBody = Option<(Map<String, Value>, Option<ErrorObject>)>;

/// Step 6: read and parse the body, within its size and time.
async fn read_body(
    shared: &Shared,
    parts: &Parts,
    mut body: Received,
) -> Result<Result<ParsedBody, ErrorObject>, Aborted> {
    if let Some(coding) = parts.headers.get(header::CONTENT_ENCODING) {
        if !coding
            .to_str()
            .is_ok_and(|coding| coding.trim().eq_ignore_ascii_case("identity"))
        {
            return Ok(Err(refusal(
                BodyRefusal::ContentType,
                "a body with a content coding is not accepted",
            )));
        }
    }
    let declared = parts
        .headers
        .get(header::CONTENT_LENGTH)
        .and_then(|length| length.to_str().ok())
        .and_then(|length| length.parse::<u64>().ok());
    if declared.is_some_and(|length| length > MAX_BODY_BYTES as u64) {
        return Ok(Err(refusal(
            BodyRefusal::TooLarge,
            format!("the body is larger than {MAX_BODY_BYTES} bytes"),
        )));
    }
    let mut collected: Vec<u8> = Vec::new();
    let reading = async {
        while let Some(frame) =
            std::future::poll_fn(|context| Pin::new(&mut body).poll_frame(context)).await
        {
            let Ok(frame) = frame else {
                return Err(Aborted);
            };
            if let Ok(data) = frame.into_data() {
                if collected.len() + data.len() > MAX_BODY_BYTES {
                    return Ok(false);
                }
                collected.extend_from_slice(&data);
            }
        }
        Ok(true)
    };
    let limit = Duration::from_millis(shared.settings.limits.body_read_ms);
    let complete = tokio::time::timeout(limit, reading)
        .await
        .map_err(|_| Aborted)??;
    if !complete {
        return Ok(Err(refusal(
            BodyRefusal::TooLarge,
            format!("the body is larger than {MAX_BODY_BYTES} bytes"),
        )));
    }
    if collected.is_empty() {
        return Ok(Ok(None));
    }
    if parts.method == Method::GET {
        return Ok(Err(ErrorObject::invalid_message(
            "a GET request has no body",
            Some(""),
        )));
    }
    if !parts.headers.get(header::CONTENT_TYPE).is_some_and(is_json) {
        return Ok(Err(refusal(
            BodyRefusal::ContentType,
            "the body must be application/json",
        )));
    }
    match codec::parse_body(&collected) {
        Ok(parsed) => Ok(Ok(Some(parsed))),
        Err(error) => {
            let reason = match &error {
                LineError::NotAnObject { .. } => "the body is not a JSON object".to_owned(),
                other => format!("the body is not a JSON object: {other}"),
            };
            Ok(Err(refusal(BodyRefusal::NotJson, reason)))
        }
    }
}

/// Validate `value` against `definition` and read it.
fn read<T: DeserializeOwned>(definition: Definition, value: Value) -> Result<T, ErrorObject> {
    definition
        .validate(&value)
        .map_err(|issues| schema::invalid_message(&issues))?;
    serde_json::from_value(value)
        .map_err(|error| ErrorObject::invalid_message(error.to_string(), None))
}

/// Paths of errors about params are pointers into the params, as on a pipe, without `/params`.
fn strip_params(mut error: ErrorObject) -> ErrorObject {
    if error.code != ErrorCode::InvalidMessage {
        return error;
    }
    if let Some(Value::String(path)) = error.data.as_mut().and_then(|data| data.get_mut("path")) {
        if path == "/params" {
            path.clear();
        } else if let Some(rest) = path.strip_prefix("/params/") {
            *path = format!("/{rest}");
        }
    }
    error
}

/// The `identity` of a `resolve` response.
fn identity(response: &mut ResolveResponse) -> &mut Option<String> {
    match response {
        ResolveResponse::Approval(approval) => &mut approval.identity,
        ResolveResponse::Input(input) => &mut input.identity,
    }
}

/// Steps 7 and 8 of a host operation, which keeps `permit`, its place among the requests in
/// flight, for as long as it is at work.
async fn host(
    shared: &Arc<Shared>,
    principal: &Principal,
    operation: Operation,
    headers: &HeaderMap,
    mut params: Map<String, Value>,
    body: ParsedBody,
    permit: OwnedSemaphorePermit,
) -> Result<Response<Body>, ErrorObject> {
    // The body is checked against its own definition first (a member that belongs in the path
    // is unknown there), then the params it forms with the path and the query.
    if let Some((body, defect)) = body {
        if let Some(defect) = defect {
            return Err(defect);
        }
        let body = Value::Object(body);
        if let Some(definition) = operation.body.first() {
            definition
                .validate(&body)
                .map_err(|issues| schema::invalid_message(&issues))?;
        }
        if let Value::Object(body) = body {
            for (name, value) in body {
                params.insert(name, value);
            }
        }
    }
    if operation == Operation::SUBSCRIBE {
        if let Some(cursor) = headers.get("last-event-id") {
            let cursor = cursor.to_str().ok().and_then(integer).ok_or_else(|| {
                ErrorObject::invalid_message(
                    "Last-Event-ID is an integer from 0 to 2^53 - 1 in decimal",
                    Some("/after"),
                )
            })?;
            params.insert("after".to_owned(), Value::from(cursor));
        }
    }
    if matches!(operation.name, "events" | "subscribe") && !params.contains_key("after") {
        let message = if operation == Operation::SUBSCRIBE {
            "after is required, as a query parameter or as Last-Event-ID"
        } else {
            "after is required"
        };
        return Err(ErrorObject::invalid_message(message, Some("/after")));
    }
    let definition = operation
        .params
        .expect("every host operation has a params definition");
    let params = Value::Object(params);
    let origin = Origin::Http(principal.caller.clone());
    let ops = &shared.ops;
    let op = match operation.name {
        "start" => HostOp::Start(Box::new(read::<StartParams>(definition, params)?)),
        "events" => return events(shared, principal, read(definition, params)?).await,
        "subscribe" => {
            let params: reins_protocol::host::SubscribeParams = read(definition, params)?;
            return Ok(sse::subscribe(shared, principal, params.run, params.after).await);
        }
        "signal" => HostOp::Signal(read::<SignalParams>(definition, params)?),
        "resolve" => {
            let mut params: ResolveParams = read(definition, params)?;
            // A run the principal may not name does not exist for it, whatever the identity.
            ops.check_owner(&params.run, &origin).await?;
            let identity = identity(&mut params.response);
            match identity.as_deref() {
                None => *identity = Some(principal.name.clone()),
                Some(name) if name == principal.name => {}
                Some(other) if principal.act_for_others => shared.log.say(format_args!(
                    "the principal {} resolves {} of {} as {other:?}",
                    principal.name, params.request, params.run
                )),
                Some(_) => {
                    return Ok(unauthorized(UnauthorizedReason::IdentityNotAllowed));
                }
            }
            HostOp::Resolve(params)
        }
        "cancel" => HostOp::Cancel(read::<CancelParams>(definition, params)?),
        "resume" => HostOp::Resume(read::<ResumeParams>(definition, params)?),
        "result" => return result(shared, principal, read(definition, params)?).await,
        "artifact" => HostOp::Artifact(read::<ArtifactParams>(definition, params)?),
        other => unreachable!("{other} is not a host operation"),
    };
    let value = finish(shared, permit, op, origin).await?;
    Ok(json_response(StatusCode::OK, &value))
}

/// Run a host operation to its end, whether or not its client still waits: hyper drops the
/// future of a request whose connection closed, and an operation dropped halfway would leave
/// what it had begun (the opened workers of a run that never starts, a run that is resumed and
/// that nobody drives). Over pipes an operation is a task of its own as well. Its place among the
/// requests in flight is free again when it ended, just before its outcome is answered.
async fn finish(
    shared: &Shared,
    permit: OwnedSemaphorePermit,
    op: HostOp,
    origin: Origin,
) -> Result<Value, ErrorObject> {
    let ops = shared.ops.clone();
    let operation = shared.tasks.run(async move {
        let outcome = ops.perform(op, origin).await;
        drop(permit);
        outcome
    });
    operation.await.unwrap_or_else(|_| {
        Err(ErrorObject::new(
            ErrorCode::Internal,
            "the operation did not finish",
        ))
    })
}

/// Take a place to wait for `principal`, or wait for nothing (`Retry-After`).
fn wait_place(
    shared: &Arc<Shared>,
    principal: &Principal,
    wait_ms: &mut Option<u64>,
) -> (Option<super::Held>, bool) {
    if wait_ms.unwrap_or(0) == 0 {
        return (None, false);
    }
    *wait_ms = wait_ms.map(|wait| wait.min(shared.settings.max_wait_ms));
    if shared.stopping() {
        *wait_ms = None;
        return (None, false);
    }
    match shared.hold(&principal.name, false) {
        Some(held) => (Some(held), false),
        None => {
            *wait_ms = None;
            (None, true)
        }
    }
}

/// `events`: a long poll that ends at the shutdown, and a page that never exceeds the largest
/// body (section 11.7: fewer events rather than a larger page).
async fn events(
    shared: &Arc<Shared>,
    principal: &Principal,
    mut params: EventsParams,
) -> Result<Response<Body>, ErrorObject> {
    let (_held, busy) = wait_place(shared, principal, &mut params.wait_ms);
    let origin = Origin::Http(principal.caller.clone());
    let mut limit = params.limit.unwrap_or(100);
    loop {
        let mut page = params.clone();
        page.limit = Some(limit);
        let value = if page.wait_ms.unwrap_or(0) > 0 {
            let waiting = shared
                .ops
                .perform(HostOp::Events(page.clone()), origin.clone());
            tokio::select! {
                value = waiting => value?,
                () = shared.stopped() => {
                    page.wait_ms = None;
                    shared.ops.perform(HostOp::Events(page), origin.clone()).await?
                }
            }
        } else {
            shared
                .ops
                .perform(HostOp::Events(page), origin.clone())
                .await?
        };
        let bytes = serde_json::to_vec(&value).unwrap_or_default();
        if bytes.len() > MAX_BODY_BYTES && limit > 1 {
            // The events are in the log: read fewer, at once.
            limit = (limit / 2).max(1);
            params.wait_ms = None;
            continue;
        }
        let mut response = json_response(StatusCode::OK, &value);
        if busy {
            retry_after(&mut response, RETRY_AFTER_SECONDS);
        }
        return Ok(response);
    }
}

/// `result`: a long poll that ends at the shutdown.
async fn result(
    shared: &Arc<Shared>,
    principal: &Principal,
    mut params: ResultParams,
) -> Result<Response<Body>, ErrorObject> {
    let (_held, busy) = wait_place(shared, principal, &mut params.wait_ms);
    let origin = Origin::Http(principal.caller.clone());
    let value = if params.wait_ms.unwrap_or(0) > 0 {
        let waiting = shared
            .ops
            .perform(HostOp::Result(params.clone()), origin.clone());
        tokio::select! {
            value = waiting => value?,
            () = shared.stopped() => {
                params.wait_ms = None;
                shared.ops.perform(HostOp::Result(params), origin).await?
            }
        }
    } else {
        shared.ops.perform(HostOp::Result(params), origin).await?
    };
    let mut response = json_response(StatusCode::OK, &value);
    if busy {
        retry_after(&mut response, RETRY_AFTER_SECONDS);
    }
    Ok(response)
}

/// Steps 7 and 8 of a remote-worker step (section 11.6).
async fn worker(
    shared: &Arc<Shared>,
    principal: &Principal,
    operation: Operation,
    params: Map<String, Value>,
    body: ParsedBody,
) -> Result<Response<Body>, ErrorObject> {
    let worker = params["worker"].as_str().unwrap_or_default().to_owned();
    let remote = &shared.remote;
    let (body, defect) = body.unwrap_or_default();
    match operation.name {
        "announce" => {
            if let Some(defect) = defect {
                return Err(defect);
            }
            let announcement: WorkerAnnouncement =
                read(Definition::WORKER_ANNOUNCEMENT, Value::Object(body))?;
            let result = remote.announce(&worker, announcement)?;
            let value = serde_json::to_value(result)
                .map_err(|error| ErrorObject::new(ErrorCode::Internal, error.to_string()))?;
            Ok(json_response(StatusCode::OK, &value))
        }
        "lease" => {
            if let Some(defect) = defect {
                return Err(defect);
            }
            let params: LeaseParams = read(Definition::LEASE_PARAMS, Value::Object(body))?;
            let mut wait_ms = params.wait_ms;
            let (_held, busy) = wait_place(shared, principal, &mut wait_ms);
            let leased = remote
                .lease(&worker, &principal.name, wait_ms.unwrap_or(0))
                .await?;
            // `Retry-After` goes with a 204 only (section 11.6): a worker that got a request
            // leases again when it wants.
            let response = match leased {
                Leased::Granted(lease) => json_response(StatusCode::OK, &lease),
                Leased::Empty | Leased::Busy => {
                    let mut response = Response::new(Body::Empty);
                    *response.status_mut() = StatusCode::NO_CONTENT;
                    if busy || matches!(leased, Leased::Busy) {
                        retry_after(&mut response, RETRY_AFTER_SECONDS);
                    }
                    response
                }
            };
            Ok(response)
        }
        "renew" => {
            if let Some(defect) = defect {
                return Err(defect);
            }
            let _: Map<String, Value> = read(Definition::EMPTY, Value::Object(body))?;
            let lease = params["lease"].as_str().unwrap_or_default();
            let value = remote
                .step(&worker, &principal.name, lease, Step::Renew)
                .await?;
            Ok(json_response(StatusCode::OK, &value))
        }
        "stream" | "reply" => {
            let lease = params["lease"].as_str().unwrap_or_default();
            let step = if operation.name == "stream" {
                Step::Delta(body, defect)
            } else {
                Step::Reply(body, defect)
            };
            let value = remote.step(&worker, &principal.name, lease, step).await?;
            Ok(json_response(StatusCode::OK, &value))
        }
        // Revision 1.4 (sections 7.10 and 11.6).
        "artifact_read" => {
            if let Some(defect) = defect {
                return Err(defect);
            }
            let _: Map<String, Value> = read(Definition::EMPTY, Value::Object(body))?;
            let lease = params["lease"].as_str().unwrap_or_default();
            let reference = params["ref"]
                .as_str()
                .unwrap_or_default()
                .parse()
                .map_err(|_| {
                    let missing = params["ref"].as_str().unwrap_or_default();
                    reins_core::error::errors::not_found("ref", "artifact", missing)
                })?;
            let run = match params.get("run").and_then(Value::as_str) {
                Some(run) => Some(run.parse().map_err(|error| {
                    ErrorObject::invalid_message(
                        format!("the query parameter run is not a run ID: {error}"),
                        Some("/run"),
                    )
                })?),
                None => None,
            };
            let step = Step::ArtifactRead {
                reference,
                run,
                offset: params.get("offset").and_then(Value::as_u64),
                limit: params.get("limit").and_then(Value::as_u64),
            };
            let value = remote.step(&worker, &principal.name, lease, step).await?;
            Ok(json_response(StatusCode::OK, &value))
        }
        "artifact_put" => {
            let lease = params["lease"].as_str().unwrap_or_default();
            let step = Step::ArtifactPut(body, defect);
            let value = remote.step(&worker, &principal.name, lease, step).await?;
            Ok(json_response(StatusCode::OK, &value))
        }
        other => unreachable!("{other} is not a remote-worker step"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn body_len(response: &Response<Body>) -> usize {
        match response.body() {
            Body::Full(Some(bytes)) => bytes.len(),
            _ => 0,
        }
    }

    #[test]
    fn an_answer_larger_than_a_body_is_internal_and_not_sent() {
        let fits = json_response(StatusCode::OK, &json!({"output": "x"}));
        assert_eq!(fits.status(), StatusCode::OK);
        let full = json_response(
            StatusCode::OK,
            &json!({"output": "x".repeat(MAX_BODY_BYTES - r#"{"output":""}"#.len())}),
        );
        assert_eq!(full.status(), StatusCode::OK);
        assert_eq!(body_len(&full), MAX_BODY_BYTES);
        let over = json_response(
            StatusCode::OK,
            &json!({"output": "x".repeat(MAX_BODY_BYTES)}),
        );
        assert_eq!(over.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert!(body_len(&over) < 1024);
    }
}
