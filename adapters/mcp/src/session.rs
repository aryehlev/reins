//! Version detection, the handshake and the tool listing.
//!
//! MCP 2026-07-28 is stateless: there is no handshake, and every request carries the protocol
//! version, the client's identity and its capabilities in `_meta`. A client that also speaks the
//! initialization-based revisions probes with `server/discover` first (2026-07-28, stdio,
//! "Backward Compatibility"):
//!
//! * a `DiscoverResult` means a modern server; the client uses 2026-07-28 if the server lists it;
//! * a recognized modern error (such as `UnsupportedProtocolVersionError`, -32022) means a modern
//!   server that does not speak 2026-07-28: the start fails, with no fall back to `initialize`;
//! * any other error, or no answer within the probe timeout, means a legacy server: the client
//!   sends `initialize` and then `notifications/initialized`.
//!
//! Over Streamable HTTP the probe follows that transport's backward compatibility rules: a 400
//! whose body is not a recognized modern error (or is empty), and a 404 or 405 without a
//! JSON-RPC body, mean a legacy server; a 404 with the JSON-RPC error -32601 means a modern
//! server without `server/discover`; 401 and 403 refuse the start.

use std::time::Duration;

use serde_json::{json, Map, Value};

use crate::config::ServerConfig;
use crate::connection::{Ended, Reply};
use crate::jsonrpc::{self, RpcError};
use crate::link::{Extras, Link};
use crate::{LEGACY_VERSIONS, PROTOCOL_VERSION};

/// The most pages of `tools/list` that are read.
const MAX_PAGES: usize = 1000;
/// The most tools a server may list; a server that lists more does not start.
pub(crate) const MAX_TOOLS: usize = 1024;
/// The most bytes the tools of a listing may take, serialized, over all its pages; a server whose
/// listing is larger does not start.
pub(crate) const MAX_LISTING_BYTES: usize = 16 * 1024 * 1024;

/// The era of a server.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Era {
    /// MCP 2026-07-28: stateless, every request carries its protocol metadata.
    Modern,
    /// An initialization-based revision (2025-11-25 and earlier): a session opened with
    /// `initialize`.
    Legacy,
}

/// What the handshake established.
#[derive(Clone, Debug)]
pub(crate) struct Session {
    pub era: Era,
    pub version: String,
    pub server: Option<Value>,
    pub instructions: Option<String>,
    pub capabilities: Map<String, Value>,
    /// The capabilities this client declares in the `_meta` of modern requests.
    pub client_capabilities: Value,
}

/// The client capabilities the configuration enables, as a modern request declares them:
/// `roots`, `sampling` (no tools, no context) and `elicitation` (form and URL).
pub(crate) fn client_capabilities(config: &ServerConfig) -> Value {
    let mut capabilities = Map::new();
    if config.roots {
        capabilities.insert("roots".to_owned(), json!({}));
    }
    if config.sampling.is_some() {
        capabilities.insert("sampling".to_owned(), json!({}));
    }
    if config.elicitation {
        capabilities.insert("elicitation".to_owned(), json!({"form": {}, "url": {}}));
    }
    Value::Object(capabilities)
}

/// [`Failure::Ended`] during `server/discover`: some legacy servers exit on a request before
/// `initialize`.
pub(crate) const PROBE: &str = "the version probe";

/// Why a handshake or a listing failed.
#[derive(Debug)]
pub(crate) enum Failure {
    /// The connection ended: how, and during what.
    Ended(Ended, &'static str),
    /// Anything else.
    Failed(String),
}

impl From<String> for Failure {
    fn from(message: String) -> Self {
        Failure::Failed(message)
    }
}

/// The client's identity, as MCP's `Implementation`.
fn client_info() -> Value {
    json!({"name": "reins", "version": env!("CARGO_PKG_VERSION")})
}

/// The `_meta` of a modern request that declares `capabilities`.
fn modern_meta(capabilities: &Value) -> Map<String, Value> {
    let mut meta = Map::new();
    meta.insert(
        "io.modelcontextprotocol/protocolVersion".to_owned(),
        Value::String(PROTOCOL_VERSION.to_owned()),
    );
    meta.insert(
        "io.modelcontextprotocol/clientInfo".to_owned(),
        client_info(),
    );
    meta.insert(
        "io.modelcontextprotocol/clientCapabilities".to_owned(),
        capabilities.clone(),
    );
    meta
}

impl Session {
    /// The parameters of a request in this session: `params` and, for a modern server, the
    /// protocol metadata in `_meta`.
    pub fn params(&self, mut params: Map<String, Value>) -> Map<String, Value> {
        if self.era == Era::Modern {
            params.insert(
                "_meta".to_owned(),
                Value::Object(modern_meta(&self.client_capabilities)),
            );
        }
        params
    }

    /// Whether the server offers tools.
    pub fn has_tools(&self) -> bool {
        self.capabilities.get("tools").is_some_and(Value::is_object)
    }
}

/// What a request in the handshake received.
enum Answer {
    Result(Value),
    Error(RpcError),
    Malformed(String),
    /// An HTTP failure: what happened (it completes "<the server> ...") and the status.
    Failed(String, Option<u16>),
}

async fn ask(
    link: &Link,
    method: &'static str,
    params: Map<String, Value>,
) -> Result<Answer, Failure> {
    let call = link
        .call(method, params, None, Extras::default())
        .map_err(|how| Failure::Ended(how, method))?;
    match call.reply.await {
        Ok(Reply::Result(result)) => Ok(Answer::Result(result)),
        Ok(Reply::Error(error)) => Ok(Answer::Error(error)),
        Ok(Reply::Malformed(reason)) => Ok(Answer::Malformed(reason)),
        Ok(Reply::Http(failure)) => Ok(Answer::Failed(failure.message, failure.status)),
        Ok(Reply::Gone(how)) => Err(Failure::Ended(how, method)),
        Err(_) => Err(Failure::Ended(Ended::Exited, method)),
    }
}

/// Find out the server's era and open a session. With `legacy`, skip the probe.
pub(crate) async fn open(
    link: &Link,
    label: &str,
    probe: Duration,
    legacy: bool,
    config: &ServerConfig,
    say: &(dyn Fn(&str) + Send + Sync),
) -> Result<Session, Failure> {
    let capabilities = client_capabilities(config);
    if !legacy {
        let mut params = Map::new();
        params.insert(
            "_meta".to_owned(),
            Value::Object(modern_meta(&capabilities)),
        );
        let call = link
            .call("server/discover", params, None, Extras::default())
            .map_err(|how| Failure::Ended(how, PROBE))?;
        let id = call.id;
        let legacy_because = match tokio::time::timeout(probe, call.reply).await {
            // No answer: a legacy server that ignores requests before `initialize`. The probe
            // is forgotten (a late answer is discarded), and not cancelled: a legacy server
            // expects nothing but `initialize` first.
            Err(_) => {
                link.forget(id);
                format!("no answer within {} ms", probe.as_millis())
            }
            Ok(Ok(Reply::Result(result))) => {
                return discovered(result, label, capabilities).map_err(Failure::from)
            }
            Ok(Ok(Reply::Error(error))) if error.is_modern() => {
                return Err(Failure::Failed(modern_refusal(label, &error)))
            }
            // Streamable HTTP: a modern server that does not implement server/discover answers
            // 404 with -32601; the body tells it apart from a legacy server's 404.
            Ok(Ok(Reply::Error(error)))
                if error.http_status == Some(404) && error.code == jsonrpc::METHOD_NOT_FOUND =>
            {
                say("answered server/discover with HTTP 404 and -32601: a modern server without server/discover");
                return Ok(Session {
                    era: Era::Modern,
                    version: PROTOCOL_VERSION.to_owned(),
                    server: None,
                    instructions: None,
                    capabilities: Map::from_iter([("tools".to_owned(), json!({}))]),
                    client_capabilities: capabilities,
                });
            }
            Ok(Ok(Reply::Error(error))) => format!("error {}: {}", error.code, error.message),
            Ok(Ok(Reply::Malformed(reason))) => reason,
            Ok(Ok(Reply::Http(failure)))
                if failure.reason == "http_status"
                    && matches!(failure.status, Some(400 | 404 | 405)) =>
            {
                failure.message
            }
            Ok(Ok(Reply::Http(failure))) => {
                return Err(Failure::Failed(format!(
                    "{label} {} during {PROBE}",
                    failure.message
                )))
            }
            Ok(Ok(Reply::Gone(Ended::Dropped))) => {
                "the response stream ended without a response".to_owned()
            }
            Ok(Ok(Reply::Gone(how))) => return Err(Failure::Ended(how, PROBE)),
            Ok(Err(_)) => return Err(Failure::Ended(Ended::Exited, PROBE)),
        };
        say(&format!(
            "the version probe server/discover failed ({legacy_because}): a legacy server; sending initialize"
        ));
    }
    initialize(link, label, config.roots, capabilities).await
}

fn discovered(result: Value, label: &str, client: Value) -> Result<Session, String> {
    let malformed = |reason: &str| {
        format!("{label} answered server/discover with a malformed result: {reason}")
    };
    let Value::Object(mut result) = result else {
        return Err(malformed("it is not an object"));
    };
    let versions: Vec<String> = match result.get("supportedVersions") {
        Some(Value::Array(versions)) => versions
            .iter()
            .map(|version| version.as_str().map(str::to_owned))
            .collect::<Option<_>>()
            .ok_or_else(|| malformed("supportedVersions holds something other than strings"))?,
        _ => return Err(malformed("supportedVersions is not an array")),
    };
    if !versions.iter().any(|version| version == PROTOCOL_VERSION) {
        return Err(format!(
            "{label} speaks the MCP versions {}, and this client speaks {PROTOCOL_VERSION} with modern servers",
            versions.join(", ")
        ));
    }
    let capabilities = match result.remove("capabilities") {
        Some(Value::Object(capabilities)) => capabilities,
        _ => return Err(malformed("capabilities is not an object")),
    };
    let server = result
        .get("_meta")
        .and_then(|meta| meta.get("io.modelcontextprotocol/serverInfo"))
        .cloned();
    Ok(Session {
        era: Era::Modern,
        version: PROTOCOL_VERSION.to_owned(),
        server,
        instructions: result
            .get("instructions")
            .and_then(Value::as_str)
            .map(str::to_owned),
        capabilities,
        client_capabilities: client,
    })
}

fn modern_refusal(label: &str, error: &RpcError) -> String {
    if error.code == jsonrpc::UNSUPPORTED_PROTOCOL_VERSION {
        let supported = error
            .data
            .as_ref()
            .and_then(|data| data.get("supported"))
            .and_then(Value::as_array)
            .map(|versions| {
                versions
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .unwrap_or_default();
        format!(
            "{label} does not support MCP {PROTOCOL_VERSION} (it supports: {supported}); a modern server is not asked for a legacy version"
        )
    } else {
        format!(
            "{label} refused the version probe: error {}: {}",
            error.code, error.message
        )
    }
}

/// Open a legacy session. Of the client capabilities only `roots` exists for legacy servers here:
/// legacy sampling and elicitation are requests the server makes inside an open call, which a
/// human or a model cannot answer there, so they stay "method not found".
async fn initialize(
    link: &Link,
    label: &str,
    roots: bool,
    client: Value,
) -> Result<Session, Failure> {
    // A legacy server may ping the client once it received `initialize`.
    link.begin_legacy(roots);
    let capabilities = if roots {
        json!({"roots": {}})
    } else {
        json!({})
    };
    let params = json!({
        "protocolVersion": LEGACY_VERSIONS[0],
        "capabilities": capabilities,
        "clientInfo": client_info(),
    });
    let Value::Object(params) = params else {
        unreachable!("a JSON object literal");
    };
    let result = match ask(link, "initialize", params).await? {
        Answer::Result(result) => result,
        Answer::Error(error) => {
            return Err(format!(
                "{label} refused initialize: error {}: {}",
                error.code, error.message
            ).into())
        }
        Answer::Malformed(reason) => {
            return Err(format!(
                "{label} answered initialize with a malformed response: {reason}"
            ).into())
        }
        Answer::Failed(message, Some(404 | 405)) if link.is_http() => {
            return Err(format!(
                "{label} {message} to initialize too: it is not a Streamable HTTP endpoint (the HTTP+SSE transport of 2024-11-05 is not supported; use stdio or Streamable HTTP)"
            ).into())
        }
        Answer::Failed(message, _) => return Err(format!("{label} {message} to initialize").into()),
    };
    let malformed = |reason: &str| {
        Failure::Failed(format!(
            "{label} answered initialize with a malformed result: {reason}"
        ))
    };
    let Value::Object(mut result) = result else {
        return Err(malformed("it is not an object"));
    };
    let Some(version) = result.get("protocolVersion").and_then(Value::as_str) else {
        return Err(malformed("protocolVersion is not a string"));
    };
    if !LEGACY_VERSIONS.contains(&version) {
        return Err(format!(
            "{label} answered initialize with the MCP version {version}, which this client does not speak (it speaks {PROTOCOL_VERSION}, {})",
            LEGACY_VERSIONS.join(", ")
        ).into());
    }
    if version == "2024-11-05" && link.is_http() {
        return Err(format!(
            "{label} answered initialize with MCP 2024-11-05: the HTTP+SSE transport of 2024-11-05 is not supported; use stdio or Streamable HTTP"
        ).into());
    }
    let version = version.to_owned();
    let capabilities = match result.remove("capabilities") {
        Some(Value::Object(capabilities)) => capabilities,
        _ => return Err(malformed("capabilities is not an object")),
    };
    link.legacy_version(&version);
    if version == "2025-03-26" {
        link.accept_batches();
    }
    link.notify("notifications/initialized", None).await;
    Ok(Session {
        era: Era::Legacy,
        version,
        server: result.remove("serverInfo"),
        instructions: result
            .get("instructions")
            .and_then(Value::as_str)
            .map(str::to_owned),
        capabilities,
        client_capabilities: client,
    })
}

/// The length of `value` serialized, without building the text.
fn serialized_len(value: &Value) -> usize {
    struct Count(usize);
    impl std::io::Write for Count {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 += bytes.len();
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut count = Count(0);
    // Writing a `Value` to a writer that never fails cannot fail.
    let _ = serde_json::to_writer(&mut count, value);
    count.0
}

/// Every tool the server lists, as the server describes them (at most [`MAX_TOOLS`] of at most
/// [`MAX_LISTING_BYTES`] in all). Empty when the server does not offer tools.
pub(crate) async fn list_tools(
    link: &Link,
    session: &Session,
    label: &str,
) -> Result<Vec<Value>, Failure> {
    if !session.has_tools() {
        return Ok(Vec::new());
    }
    let mut tools = Vec::new();
    let mut bytes = 0usize;
    let mut cursors: Vec<String> = Vec::new();
    let mut cursor: Option<String> = None;
    for _ in 0..MAX_PAGES {
        let mut params = Map::new();
        if let Some(cursor) = &cursor {
            params.insert("cursor".to_owned(), Value::String(cursor.clone()));
        }
        let result = match ask(link, "tools/list", session.params(params)).await? {
            Answer::Result(result) => result,
            Answer::Error(error) => {
                return Err(format!(
                    "{label} refused tools/list: error {}: {}",
                    error.code, error.message
                )
                .into())
            }
            Answer::Malformed(reason) => {
                return Err(format!(
                    "{label} answered tools/list with a malformed response: {reason}"
                )
                .into())
            }
            Answer::Failed(message, _) => {
                return Err(format!("{label} {message} to tools/list").into())
            }
        };
        let malformed = |reason: &str| {
            Failure::Failed(format!(
                "{label} answered tools/list with a malformed result: {reason}"
            ))
        };
        let Value::Object(mut result) = result else {
            return Err(malformed("it is not an object"));
        };
        match result.get("resultType") {
            None => {}
            Some(Value::String(kind)) if kind == "complete" => {}
            Some(other) => {
                return Err(malformed(&format!(
                    "the result type {other} is not complete"
                )))
            }
        }
        match result.remove("tools") {
            Some(Value::Array(page)) => {
                if tools.len() + page.len() > MAX_TOOLS {
                    return Err(format!(
                        "{label} lists more than {MAX_TOOLS} tools, which is more than this client accepts"
                    ).into());
                }
                for tool in &page {
                    bytes += serialized_len(tool);
                    if bytes > MAX_LISTING_BYTES {
                        return Err(format!(
                            "{label} lists tools of more than {MAX_LISTING_BYTES} bytes in all, which is more than this client accepts"
                        ).into());
                    }
                }
                tools.extend(page);
            }
            _ => return Err(malformed("tools is not an array")),
        }
        match result.remove("nextCursor") {
            None | Some(Value::Null) => return Ok(tools),
            Some(Value::String(next)) => {
                if cursors.contains(&next) {
                    return Err(malformed(&format!("the cursor {next:?} came back again")));
                }
                cursors.push(next.clone());
                cursor = Some(next);
            }
            Some(_) => return Err(malformed("nextCursor is not a string")),
        }
    }
    Err(format!("{label} lists tools on more than {MAX_PAGES} pages").into())
}
