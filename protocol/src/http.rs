//! The HTTP binding (specification section 11, `openapi.yaml`): the operations with their
//! methods and paths, path parameter encoding, the reasons that `data` carries for the errors the
//! binding adds, and the limits a server enforces.
//!
//! The status of every error code is [`ErrorCode::http_status`](crate::ErrorCode::http_status).
//! The bodies are the types of [`host`](crate::host) and [`adapter`](crate::adapter):
//! [`SignalBody`](crate::host::SignalBody), [`Lease`](crate::adapter::Lease),
//! [`ErrorBody`](crate::envelope::ErrorBody) and so on.
//!
//! ```
//! use reins_protocol::http::{self, Method};
//!
//! let (operation, params) = http::route(Method::Post, "/v1/runs/run%2F7/requests/req_8/resolve").unwrap();
//! assert_eq!(operation.name, "resolve");
//! assert_eq!(params, [("run", "run/7".to_owned()), ("request", "req_8".to_owned())]);
//! assert_eq!(operation.path_for(&["run/7", "req_8"]), "/v1/runs/run%2F7/requests/req_8/resolve");
//! ```

use std::fmt;

use crate::codec::MAX_LINE_BYTES;
use crate::common::string_enum;
use crate::schema::{Definition, SchemaFile};

/// The path prefix of protocol version 1.
pub const PATH_PREFIX: &str = "/v1";

/// The largest request body a server must accept, and the largest response body: 16 MiB, the line
/// limit of section 2.1.
pub const MAX_BODY_BYTES: usize = MAX_LINE_BYTES;

/// The request target (path and query) a server must accept at least, in bytes.
pub const MIN_REQUEST_TARGET_BYTES: usize = 4096;

/// The header section a server must accept at least, in bytes.
pub const MIN_HEADER_SECTION_BYTES: usize = 16_384;

/// The lowest cap a server may put on `wait_ms` of `events`, `result` and `lease`.
pub const MIN_WAIT_CAP_MS: u64 = 30_000;

/// A server sends a heartbeat comment on an idle event stream at least this often.
pub const HEARTBEAT_INTERVAL_MS: u64 = 15_000;

/// A client treats an event stream that sent nothing for this long as dead.
pub const STREAM_SILENCE_MS: u64 = 45_000;

/// The shortest `expires_in_ms` a runtime should grant a lease.
pub const MIN_LEASE_MS: u64 = 10_000;

/// The shortest bearer token, in characters.
pub const MIN_TOKEN_CHARS: usize = 32;

/// The longest bearer token, in characters.
pub const MAX_TOKEN_CHARS: usize = 1024;

/// The lowest limit a server may put on the concurrent waiting requests, and on the concurrent
/// event streams, of one principal.
pub const MIN_CONCURRENT_PER_PRINCIPAL: usize = 16;

/// The HTTP statuses a server answers with a protocol answer. 204 is the answer of `lease`
/// without work, and carries no body.
pub const STATUSES: [u16; 10] = [200, 204, 400, 401, 404, 409, 410, 422, 500, 504];

/// Whether `token` is a bearer token the protocol allows: RFC 6750 `b64token` syntax, 32 to 1024
/// characters.
pub fn is_valid_token(token: &str) -> bool {
    let body = token.trim_end_matches('=');
    (MIN_TOKEN_CHARS..=MAX_TOKEN_CHARS).contains(&token.len())
        && !body.is_empty()
        && body
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-._~+/".contains(&byte))
}

/// An HTTP method of the binding.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Method {
    /// `GET`: a read, with its parameters in the query.
    Get,
    /// `POST`: everything else, with a JSON body.
    Post,
}

impl Method {
    /// The method as it is written in a request line.
    pub const fn as_str(self) -> &'static str {
        match self {
            Method::Get => "GET",
            Method::Post => "POST",
        }
    }

    /// The method of a request line, if the binding uses it.
    pub fn from_wire(method: &str) -> Option<Method> {
        match method {
            "GET" => Some(Method::Get),
            "POST" => Some(Method::Post),
            _ => None,
        }
    }
}

impl fmt::Display for Method {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Who calls an operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Role {
    /// A host operation (section 11.4); it needs the host role.
    Host,
    /// A remote-worker step (section 11.6); it needs the worker name in the path.
    Worker,
}

/// One operation of the binding: a host operation of section 11.4 or a remote-worker step of
/// section 11.6.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Operation {
    /// The name of section 11: the host operation (`start`, `events`, ...) or the remote-worker
    /// step (`announce`, `lease`, `stream`, `renew`, `reply`, and with revision 1.4
    /// `artifact_read` and `artifact_put`).
    pub name: &'static str,
    /// Who calls it.
    pub role: Role,
    /// The method.
    pub method: Method,
    /// The path, with each parameter written as `{name}`.
    pub path: &'static str,
    /// The query parameters it accepts. Only a `GET` has any.
    pub query: &'static [&'static str],
    /// For a host operation, the definition of its `params`, which the path, the query and the
    /// body form together. `None` for a remote-worker step, whose body is validated by itself.
    pub params: Option<Definition>,
    /// The definitions a request body may satisfy. Empty for a `GET`. An empty body of a `POST`
    /// means `{}`.
    pub body: &'static [Definition],
    /// The definition of the 200 response. `None` for `subscribe`, whose response is an event
    /// stream.
    pub response: Option<Definition>,
}

const fn def(schema: SchemaFile, name: &'static str) -> Definition {
    Definition::new_unchecked(schema, name)
}

use SchemaFile::{Adapter, Common, Controller, Host};

impl Operation {
    /// `start`: `POST /v1/runs`.
    pub const START: Operation = Operation {
        name: "start",
        role: Role::Host,
        method: Method::Post,
        path: "/v1/runs",
        query: &[],
        params: Some(def(Host, "StartParams")),
        body: &[def(Host, "StartParams")],
        response: Some(def(Host, "StartResult")),
    };
    /// `events`: `GET /v1/runs/{run}/events`.
    pub const EVENTS: Operation = Operation {
        name: "events",
        role: Role::Host,
        method: Method::Get,
        path: "/v1/runs/{run}/events",
        query: &["after", "limit", "wait_ms"],
        params: Some(def(Host, "EventsParams")),
        body: &[],
        response: Some(def(Host, "EventsResult")),
    };
    /// `subscribe`: the `GET` of [`Operation::EVENTS`] with `Accept: text/event-stream`.
    pub const SUBSCRIBE: Operation = Operation {
        name: "subscribe",
        role: Role::Host,
        method: Method::Get,
        path: "/v1/runs/{run}/events",
        query: &["after"],
        params: Some(def(Host, "SubscribeParams")),
        body: &[],
        response: None,
    };
    /// `signal`: `POST /v1/runs/{run}/signal`.
    pub const SIGNAL: Operation = Operation {
        name: "signal",
        role: Role::Host,
        method: Method::Post,
        path: "/v1/runs/{run}/signal",
        query: &[],
        params: Some(def(Host, "SignalParams")),
        body: &[def(Host, "SignalBody")],
        response: Some(def(Host, "SignalResult")),
    };
    /// `resolve`: `POST /v1/runs/{run}/requests/{request}/resolve`.
    pub const RESOLVE: Operation = Operation {
        name: "resolve",
        role: Role::Host,
        method: Method::Post,
        path: "/v1/runs/{run}/requests/{request}/resolve",
        query: &[],
        params: Some(def(Host, "ResolveParams")),
        body: &[def(Host, "ResolveBody")],
        response: Some(def(Host, "ResolveResult")),
    };
    /// `cancel`: `POST /v1/runs/{run}/cancel`.
    pub const CANCEL: Operation = Operation {
        name: "cancel",
        role: Role::Host,
        method: Method::Post,
        path: "/v1/runs/{run}/cancel",
        query: &[],
        params: Some(def(Host, "CancelParams")),
        body: &[def(Host, "CancelBody")],
        response: Some(def(Host, "CancelResult")),
    };
    /// `resume`: `POST /v1/runs/{run}/resume`.
    pub const RESUME: Operation = Operation {
        name: "resume",
        role: Role::Host,
        method: Method::Post,
        path: "/v1/runs/{run}/resume",
        query: &[],
        params: Some(def(Host, "ResumeParams")),
        body: &[def(Common, "Empty")],
        response: Some(def(Host, "ResumeResult")),
    };
    /// `result`: `GET /v1/runs/{run}/result`.
    pub const RESULT: Operation = Operation {
        name: "result",
        role: Role::Host,
        method: Method::Get,
        path: "/v1/runs/{run}/result",
        query: &["wait_ms"],
        params: Some(def(Host, "ResultParams")),
        body: &[],
        response: Some(def(Host, "ResultResult")),
    };
    /// `artifact`: `GET /v1/runs/{run}/artifacts/{ref}`.
    pub const ARTIFACT: Operation = Operation {
        name: "artifact",
        role: Role::Host,
        method: Method::Get,
        path: "/v1/runs/{run}/artifacts/{ref}",
        query: &["offset", "limit"],
        params: Some(def(Host, "ArtifactParams")),
        body: &[],
        response: Some(def(Host, "ArtifactResult")),
    };
    /// The remote-worker step `announce`: `POST /v1/workers/{worker}/hello`.
    pub const ANNOUNCE: Operation = Operation {
        name: "announce",
        role: Role::Worker,
        method: Method::Post,
        path: "/v1/workers/{worker}/hello",
        query: &[],
        params: None,
        body: &[def(Adapter, "WorkerAnnouncement")],
        response: Some(def(Host, "HostHelloResult")),
    };
    /// The remote-worker step `lease`: `POST /v1/workers/{worker}/lease`. Its 204 answer has no
    /// body.
    pub const LEASE: Operation = Operation {
        name: "lease",
        role: Role::Worker,
        method: Method::Post,
        path: "/v1/workers/{worker}/lease",
        query: &[],
        params: None,
        body: &[def(Adapter, "LeaseParams")],
        response: Some(def(Adapter, "Lease")),
    };
    /// The remote-worker step `stream`: `POST /v1/workers/{worker}/leases/{lease}/delta`.
    pub const STREAM: Operation = Operation {
        name: "stream",
        role: Role::Worker,
        method: Method::Post,
        path: "/v1/workers/{worker}/leases/{lease}/delta",
        query: &[],
        params: None,
        body: &[def(Adapter, "InvokeDelta")],
        response: Some(def(Common, "Empty")),
    };
    /// The remote-worker step `renew`: `POST /v1/workers/{worker}/leases/{lease}/renew`.
    pub const RENEW: Operation = Operation {
        name: "renew",
        role: Role::Worker,
        method: Method::Post,
        path: "/v1/workers/{worker}/leases/{lease}/renew",
        query: &[],
        params: None,
        body: &[def(Common, "Empty")],
        response: Some(def(Adapter, "LeaseRenewal")),
    };
    /// The remote-worker step `reply`: `POST /v1/workers/{worker}/leases/{lease}/reply`.
    pub const REPLY: Operation = Operation {
        name: "reply",
        role: Role::Worker,
        method: Method::Post,
        path: "/v1/workers/{worker}/leases/{lease}/reply",
        query: &[],
        params: None,
        body: &[
            def(Controller, "DecideReply"),
            def(Adapter, "InvokeReply"),
            def(Common, "ErrorReply"),
        ],
        response: Some(def(Common, "Empty")),
    };
    /// The remote-worker step `artifact_read`: `GET
    /// /v1/workers/{worker}/leases/{lease}/artifacts/{ref}`. Worker capability `artifacts`
    /// (sections 7.10 and 11.6, revision 1.4). `run` defaults to the run of the leased request.
    pub const ARTIFACT_READ: Operation = Operation {
        name: "artifact_read",
        role: Role::Worker,
        method: Method::Get,
        path: "/v1/workers/{worker}/leases/{lease}/artifacts/{ref}",
        query: &["offset", "limit", "run"],
        params: None,
        body: &[],
        response: Some(def(Host, "ArtifactResult")),
    };
    /// The remote-worker step `artifact_put`: `POST
    /// /v1/workers/{worker}/leases/{lease}/artifacts`. Worker capability `artifacts` (sections
    /// 7.10 and 11.6, revision 1.4).
    pub const ARTIFACT_PUT: Operation = Operation {
        name: "artifact_put",
        role: Role::Worker,
        method: Method::Post,
        path: "/v1/workers/{worker}/leases/{lease}/artifacts",
        query: &[],
        params: None,
        body: &[def(Common, "ArtifactPut")],
        response: Some(def(Common, "ArtifactRef")),
    };

    /// Every operation of section 11, in the order of its tables. `events` comes before
    /// `subscribe`, which shares its method and path.
    pub const ALL: [Operation; 16] = [
        Operation::START,
        Operation::EVENTS,
        Operation::SUBSCRIBE,
        Operation::SIGNAL,
        Operation::RESOLVE,
        Operation::CANCEL,
        Operation::RESUME,
        Operation::RESULT,
        Operation::ARTIFACT,
        Operation::ANNOUNCE,
        Operation::LEASE,
        Operation::STREAM,
        Operation::RENEW,
        Operation::REPLY,
        Operation::ARTIFACT_READ,
        Operation::ARTIFACT_PUT,
    ];

    /// The operation of a name of section 11.
    pub fn find(name: &str) -> Option<Operation> {
        Operation::ALL
            .into_iter()
            .find(|operation| operation.name == name)
    }

    /// The names of the path parameters, in order.
    pub fn path_parameters(&self) -> impl Iterator<Item = &'static str> {
        self.path.split('/').filter_map(|segment| {
            segment
                .strip_prefix('{')
                .and_then(|rest| rest.strip_suffix('}'))
        })
    }

    /// The path parameters of `path` when it is a path of this operation, decoded. `None` when
    /// the path does not match, or a parameter does not decode to UTF-8 or is empty.
    pub fn match_path(&self, path: &str) -> Option<Vec<(&'static str, String)>> {
        let mut template = self.path.split('/');
        let mut given = path.split('/');
        let mut parameters = Vec::new();
        loop {
            match (template.next(), given.next()) {
                (None, None) => return Some(parameters),
                (Some(expected), Some(segment)) => {
                    match expected
                        .strip_prefix('{')
                        .and_then(|rest| rest.strip_suffix('}'))
                    {
                        Some(name) => parameters.push((name, decode_path_segment(segment)?)),
                        None if expected == segment => {}
                        None => return None,
                    }
                }
                _ => return None,
            }
        }
    }

    /// The path of this operation with `values` for its parameters, in order, percent-encoded.
    ///
    /// # Panics
    ///
    /// When the number of values is not the number of path parameters.
    pub fn path_for(&self, values: &[&str]) -> String {
        let mut values = values.iter();
        let path = self
            .path
            .split('/')
            .map(|segment| {
                if segment.starts_with('{') {
                    encode_path_segment(values.next().expect("a value for every path parameter"))
                } else {
                    segment.to_owned()
                }
            })
            .collect::<Vec<_>>()
            .join("/");
        assert!(values.next().is_none(), "more values than path parameters");
        path
    }
}

/// The operation a request line names, with its decoded path parameters. A `GET` of the events
/// path is [`Operation::EVENTS`]; it is [`Operation::SUBSCRIBE`] when its `Accept` header asks for
/// `text/event-stream` (section 11.5). `None` means `unsupported_op`, or `unsupported_version`
/// when the path starts with another version (section 11.3).
pub fn route(method: Method, path: &str) -> Option<(Operation, Vec<(&'static str, String)>)> {
    Operation::ALL.into_iter().find_map(|operation| {
        if operation.method != method {
            return None;
        }
        operation
            .match_path(path)
            .map(|parameters| (operation, parameters))
    })
}

/// Percent-encode a path parameter: every byte outside `A-Z a-z 0-9 - . _ ~` becomes `%XX` with
/// upper-case hex digits, and so does every `.` of a value made only of dots, which clients and
/// intermediaries would otherwise take for the dot segments `.` and `..` (section 11.3).
pub fn encode_path_segment(value: &str) -> String {
    let only_dots = !value.is_empty() && value.bytes().all(|byte| byte == b'.');
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_~".contains(&byte) || (byte == b'.' && !only_dots) {
            encoded.push(char::from(byte));
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

/// Decode one path segment, exactly once. `None` for an empty segment, a malformed escape or
/// bytes that are not UTF-8.
pub fn decode_path_segment(segment: &str) -> Option<String> {
    if segment.is_empty() {
        return None;
    }
    let bytes = segment.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let hex = bytes.get(index + 1..index + 3)?;
            let hex = std::str::from_utf8(hex).ok()?;
            if !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                return None;
            }
            decoded.push(u8::from_str_radix(hex, 16).ok()?);
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(decoded).ok()
}

string_enum! {
    /// `data.reason` of `unauthorized` (section 11.2).
    UnauthorizedReason, kind = "unauthorized reason" {
        /// No `Authorization` header, another scheme, or a malformed header.
        TokenMissing = "token_missing",
        /// The token matches no configured token.
        TokenInvalid = "token_invalid",
        /// The principal lacks the host role, or may not serve the worker name in the path.
        NotPermitted = "not_permitted",
        /// A `resolve` names another identity and the principal may not act for others.
        IdentityNotAllowed = "identity_not_allowed",
    }
}

impl UnauthorizedReason {
    /// The `error` parameter of the `WWW-Authenticate` header that goes with this reason
    /// (RFC 6750), if any.
    pub const fn bearer_error(self) -> Option<&'static str> {
        match self {
            UnauthorizedReason::TokenMissing => None,
            UnauthorizedReason::TokenInvalid => Some("invalid_token"),
            UnauthorizedReason::NotPermitted | UnauthorizedReason::IdentityNotAllowed => {
                Some("insufficient_scope")
            }
        }
    }

    /// The value of the `WWW-Authenticate` header of the 401 response.
    pub fn www_authenticate(self) -> String {
        match self.bearer_error() {
            Some(error) => format!("Bearer realm=\"reins\", error=\"{error}\""),
            None => "Bearer realm=\"reins\"".to_owned(),
        }
    }
}

string_enum! {
    /// `data.reason` of `lease_expired` (section 11.6).
    LeaseExpiredReason, kind = "lease expired reason" {
        /// The server does not know the lease: never granted for this worker name, forgotten, or
        /// granted before the runtime restarted.
        Unknown = "unknown",
        /// The lease was answered by a reply.
        Answered = "answered",
        /// The lease expired without a reply.
        Expired = "expired",
    }
}

string_enum! {
    /// `data.reason` of `invalid_message` for a request body the server refuses before reading it
    /// as JSON params (section 11.3).
    BodyRefusal, kind = "body refusal" {
        /// The media type is not `application/json`, or the body has a content coding.
        ContentType = "content_type",
        /// The body is not a JSON object.
        NotJson = "not_json",
        /// The body is larger than [`MAX_BODY_BYTES`]; `data.limit` holds the limit.
        TooLarge = "too_large",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::ErrorCode;

    #[test]
    fn every_operation_has_its_definitions() {
        for operation in Operation::ALL {
            for definition in operation
                .params
                .iter()
                .chain(operation.body)
                .chain(operation.response.iter())
            {
                assert_eq!(
                    Definition::find(definition.schema(), definition.name()),
                    Some(*definition),
                    "{}",
                    operation.name
                );
            }
            assert_eq!(operation.method == Method::Get, operation.body.is_empty());
            assert_eq!(operation.role == Role::Host, operation.params.is_some());
            assert!(operation.path.starts_with(PATH_PREFIX));
            assert_eq!(Operation::find(operation.name), Some(operation));
            // The params of a host operation are its path parameters, its query parameters and
            // the members of its body, each exactly once.
            if let Some(params) = operation.params {
                let mut expected: Vec<&str> = params.json()["properties"]
                    .as_object()
                    .unwrap()
                    .keys()
                    .map(String::as_str)
                    .collect();
                let mut found: Vec<&str> = operation
                    .path_parameters()
                    .chain(operation.query.iter().copied())
                    .chain(operation.body.iter().flat_map(|body| {
                        body.json()["properties"]
                            .as_object()
                            .unwrap()
                            .keys()
                            .map(String::as_str)
                    }))
                    .collect();
                expected.sort_unstable();
                found.sort_unstable();
                assert_eq!(found, expected, "{}", operation.name);
            }
        }
        assert_eq!(Operation::find("hello"), None);
    }

    #[test]
    fn routes_decode_each_segment_once() {
        let (operation, parameters) =
            route(Method::Get, "/v1/runs/a%2Fb%25c/artifacts/art_1").unwrap();
        assert_eq!(operation, Operation::ARTIFACT);
        assert_eq!(
            parameters,
            [("run", "a/b%c".to_owned()), ("ref", "art_1".to_owned())]
        );
        // A raw `/` splits segments before decoding, so it cannot be part of an identifier.
        assert!(route(Method::Get, "/v1/runs/a/b/result").is_none());
        assert!(route(Method::Post, "/v1/runs/run_1/result").is_none());
        assert!(route(Method::Get, "/v1/runs//result").is_none());
        assert!(route(Method::Get, "/v1/runs/run_1/result/").is_none());
        assert!(route(Method::Get, "/v2/runs/run_1/result").is_none());
        assert!(route(Method::Get, "/v1/runs/%ZZ/result").is_none());
        assert!(route(Method::Get, "/v1/runs/%FF/result").is_none());
        assert_eq!(
            route(Method::Get, "/v1/runs/run_1/events").unwrap().0,
            Operation::EVENTS
        );
        let (operation, parameters) = route(
            Method::Post,
            "/v1/workers/ci-runner/leases/lease_V7kq2mX9bLr4TfK1sZ0aWc/reply",
        )
        .unwrap();
        assert_eq!(operation, Operation::REPLY);
        assert_eq!(parameters[0], ("worker", "ci-runner".to_owned()));
        // The lease artifact paths of revision 1.4: the read names the artifact, the put does not.
        let (operation, parameters) = route(
            Method::Get,
            "/v1/workers/ci-runner/leases/lease_1/artifacts/log_0a1b2c3d4e5f6071",
        )
        .unwrap();
        assert_eq!(operation, Operation::ARTIFACT_READ);
        assert_eq!(
            parameters,
            [
                ("worker", "ci-runner".to_owned()),
                ("lease", "lease_1".to_owned()),
                ("ref", "log_0a1b2c3d4e5f6071".to_owned())
            ]
        );
        assert_eq!(
            route(
                Method::Post,
                "/v1/workers/ci-runner/leases/lease_1/artifacts"
            )
            .unwrap()
            .0,
            Operation::ARTIFACT_PUT
        );
        assert!(route(
            Method::Get,
            "/v1/workers/ci-runner/leases/lease_1/artifacts"
        )
        .is_none());
        assert!(route(
            Method::Post,
            "/v1/workers/ci-runner/leases/lease_1/artifacts/log_1"
        )
        .is_none());
        for identifier in ["run_42/0", "a b", "%", "?#&=+", "~.-_", "é", ".", ".."] {
            let path = Operation::RESULT.path_for(&[identifier]);
            assert_eq!(
                route(Method::Get, &path).unwrap().1,
                [("run", identifier.to_owned())],
                "{path}"
            );
        }
        assert_eq!(encode_path_segment("run_42/0"), "run_42%2F0");
        assert_eq!(encode_path_segment("ä"), "%C3%A4");
        // A value made only of dots is encoded completely; dots among other characters are not.
        assert_eq!(encode_path_segment("."), "%2E");
        assert_eq!(encode_path_segment(".."), "%2E%2E");
        assert_eq!(encode_path_segment("..."), "%2E%2E%2E");
        assert_eq!(encode_path_segment("..a"), "..a");
        assert_eq!(encode_path_segment("v1.2"), "v1.2");
        for value in [".", "..", "...", "..a"] {
            assert_eq!(
                decode_path_segment(&encode_path_segment(value)).as_deref(),
                Some(value)
            );
        }
    }

    #[test]
    fn statuses_and_reasons() {
        for code in ErrorCode::REGISTRY {
            assert!(STATUSES.contains(&code.http_status()), "{code:?}");
        }
        assert_eq!(
            UnauthorizedReason::TokenInvalid.www_authenticate(),
            "Bearer realm=\"reins\", error=\"invalid_token\""
        );
        assert_eq!(
            UnauthorizedReason::TokenMissing.www_authenticate(),
            "Bearer realm=\"reins\""
        );
        assert_eq!(LeaseExpiredReason::Answered.as_str(), "answered");
        assert_eq!(BodyRefusal::TooLarge.as_str(), "too_large");
        assert_eq!(MAX_BODY_BYTES, 16_777_216);
    }

    #[test]
    fn tokens_have_the_bearer_syntax() {
        assert!(is_valid_token("example-host-token-not-a-real-secret"));
        assert!(is_valid_token(&format!("{}==", "a".repeat(30))));
        assert!(!is_valid_token("short"));
        assert!(!is_valid_token(&"a".repeat(1025)));
        assert!(!is_valid_token("example host token with spaces inside"));
        assert!(!is_valid_token(&"=".repeat(40)));
        assert!(!is_valid_token(
            "example-token-with-a-padding=-in-the-middle"
        ));
    }
}
