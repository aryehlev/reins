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

use std::time::Duration;

use serde_json::{json, Map, Value};

use crate::connection::{Connection, Ended, Reply};
use crate::jsonrpc::{self, RpcError};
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
}

/// Why a handshake failed.
#[derive(Debug)]
pub(crate) enum Failure {
    /// The connection ended during the `server/discover` probe: some legacy servers exit on a
    /// request before `initialize`.
    EndedDuringProbe(Ended),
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

/// The `_meta` of a modern request.
fn modern_meta() -> Map<String, Value> {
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
        json!({}),
    );
    meta
}

impl Session {
    /// The parameters of a request in this session: `params` and, for a modern server, the
    /// protocol metadata in `_meta`.
    pub fn params(&self, mut params: Map<String, Value>) -> Map<String, Value> {
        if self.era == Era::Modern {
            params.insert("_meta".to_owned(), Value::Object(modern_meta()));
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
}

async fn ask(
    connection: &Connection,
    method: &str,
    params: Map<String, Value>,
) -> Result<Answer, Ended> {
    let call = connection.call(method, params, None)?;
    match call.reply.await {
        Ok(Reply::Result(result)) => Ok(Answer::Result(result)),
        Ok(Reply::Error(error)) => Ok(Answer::Error(error)),
        Ok(Reply::Malformed(reason)) => Ok(Answer::Malformed(reason)),
        Ok(Reply::Gone(ended)) => Err(ended),
        Err(_) => Err(Ended::Exited),
    }
}

fn ended(label: &str, during: &str, how: &Ended) -> String {
    format!("{} during {during}", how.describe(label))
}

/// Find out the server's era and open a session. With `legacy`, skip the probe.
pub(crate) async fn open(
    connection: &Connection,
    label: &str,
    probe: Duration,
    legacy: bool,
    say: &(dyn Fn(&str) + Send + Sync),
) -> Result<Session, Failure> {
    if !legacy {
        let mut params = Map::new();
        params.insert("_meta".to_owned(), Value::Object(modern_meta()));
        let call = connection
            .call("server/discover", params, None)
            .map_err(Failure::EndedDuringProbe)?;
        let id = call.id;
        let legacy_because = match tokio::time::timeout(probe, call.reply).await {
            // No answer: a legacy server that ignores requests before `initialize`. The probe
            // is forgotten (a late answer is discarded), and not cancelled: a legacy server
            // expects nothing but `initialize` first.
            Err(_) => {
                connection.forget(id);
                format!("no answer within {} ms", probe.as_millis())
            }
            Ok(Ok(Reply::Result(result))) => {
                return discovered(result, label).map_err(Failure::from)
            }
            Ok(Ok(Reply::Error(error))) if error.is_modern() => {
                return Err(Failure::Failed(modern_refusal(label, &error)))
            }
            Ok(Ok(Reply::Error(error))) => format!("error {}: {}", error.code, error.message),
            Ok(Ok(Reply::Malformed(reason))) => reason,
            Ok(Ok(Reply::Gone(how))) => return Err(Failure::EndedDuringProbe(how)),
            Ok(Err(_)) => return Err(Failure::EndedDuringProbe(Ended::Exited)),
        };
        say(&format!(
            "the version probe server/discover failed ({legacy_because}): a legacy server; sending initialize"
        ));
    }
    initialize(connection, label).await.map_err(Failure::from)
}

fn discovered(result: Value, label: &str) -> Result<Session, String> {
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

async fn initialize(connection: &Connection, label: &str) -> Result<Session, String> {
    // A legacy server may ping the client once it received `initialize`.
    connection.answer_requests();
    let params = json!({
        "protocolVersion": LEGACY_VERSIONS[0],
        "capabilities": {},
        "clientInfo": client_info(),
    });
    let Value::Object(params) = params else {
        unreachable!("a JSON object literal");
    };
    let result = match ask(connection, "initialize", params).await {
        Ok(Answer::Result(result)) => result,
        Ok(Answer::Error(error)) => {
            return Err(format!(
                "{label} refused initialize: error {}: {}",
                error.code, error.message
            ))
        }
        Ok(Answer::Malformed(reason)) => {
            return Err(format!(
                "{label} answered initialize with a malformed response: {reason}"
            ))
        }
        Err(how) => return Err(ended(label, "initialize", &how)),
    };
    let malformed =
        |reason: &str| format!("{label} answered initialize with a malformed result: {reason}");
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
        ));
    }
    let version = version.to_owned();
    let capabilities = match result.remove("capabilities") {
        Some(Value::Object(capabilities)) => capabilities,
        _ => return Err(malformed("capabilities is not an object")),
    };
    if version == "2025-03-26" {
        connection.accept_batches();
    }
    connection.notify("notifications/initialized", None);
    Ok(Session {
        era: Era::Legacy,
        version,
        server: result.remove("serverInfo"),
        instructions: result
            .get("instructions")
            .and_then(Value::as_str)
            .map(str::to_owned),
        capabilities,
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
    connection: &Connection,
    session: &Session,
    label: &str,
) -> Result<Vec<Value>, String> {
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
        let result = match ask(connection, "tools/list", session.params(params)).await {
            Ok(Answer::Result(result)) => result,
            Ok(Answer::Error(error)) => {
                return Err(format!(
                    "{label} refused tools/list: error {}: {}",
                    error.code, error.message
                ))
            }
            Ok(Answer::Malformed(reason)) => {
                return Err(format!(
                    "{label} answered tools/list with a malformed response: {reason}"
                ))
            }
            Err(how) => return Err(ended(label, "tools/list", &how)),
        };
        let malformed =
            |reason: &str| format!("{label} answered tools/list with a malformed result: {reason}");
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
                    ));
                }
                for tool in &page {
                    bytes += serialized_len(tool);
                    if bytes > MAX_LISTING_BYTES {
                        return Err(format!(
                            "{label} lists tools of more than {MAX_LISTING_BYTES} bytes in all, which is more than this client accepts"
                        ));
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
    Err(format!(
        "{label} lists tools on more than {MAX_PAGES} pages"
    ))
}
