//! A link to a server: a process over stdio, or an endpoint over Streamable HTTP. The session and
//! the server code use one interface for both.

use std::process::ExitStatus;
use std::sync::Arc;
use std::time::Duration;

use reins_core::call::DeltaSink;
use serde_json::{Map, Value};

use crate::connection::{Call, Connection, Ended};
#[cfg(feature = "http")]
use crate::http::HttpLink;

/// A request that failed at the HTTP level (Streamable HTTP only).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct HttpFailure {
    /// `data.reason` of the error: `unauthorized`, `http_status`, `response_too_large` or
    /// `invalid_message`.
    pub reason: &'static str,
    /// What happened; it completes "<the server> ...".
    pub message: String,
    /// The HTTP status of the response, when one arrived.
    pub status: Option<u16>,
    /// The bound that was exceeded (`response_too_large`).
    pub limit: Option<usize>,
    /// Whether the same request may succeed later (a 5xx status).
    pub retryable: bool,
}

/// What a call carries besides its JSON-RPC request.
#[derive(Clone, Debug, Default)]
pub(crate) struct Extras {
    /// `Mcp-Param-*` headers (Streamable HTTP; stdio ignores them).
    pub headers: Vec<(String, String)>,
    /// The roots of the call (`{"uri", "name"}`), for a legacy server's `roots/list` request made
    /// while it is in flight. `None` when roots are not answered.
    pub roots: Option<Vec<Value>>,
}

/// A link to a server.
#[derive(Clone)]
pub(crate) enum Link {
    /// A process over stdio.
    Stdio(Arc<Connection>),
    /// An endpoint over Streamable HTTP.
    #[cfg(feature = "http")]
    Http(Arc<HttpLink>),
}

impl Link {
    /// Send a request; see [`Connection::call`].
    pub fn call(
        &self,
        method: &str,
        params: Map<String, Value>,
        progress: Option<DeltaSink>,
        extras: Extras,
    ) -> Result<Call, Ended> {
        match self {
            Link::Stdio(connection) => connection.call(method, params, progress, extras.roots),
            #[cfg(feature = "http")]
            Link::Http(link) => link.call(method, params, progress, extras),
        }
    }

    /// Send a notification. Over HTTP it is posted before this returns (best effort).
    pub async fn notify(&self, method: &str, params: Option<Map<String, Value>>) {
        match self {
            Link::Stdio(connection) => connection.notify(method, params),
            #[cfg(feature = "http")]
            Link::Http(link) => link.notify(method, params).await,
        }
    }

    /// Give up on the request `id` and tell the server: `notifications/cancelled` on stdio and
    /// to a legacy HTTP server; closing the response stream to a modern HTTP server.
    pub fn cancel(&self, id: u64, reason: &str) {
        match self {
            Link::Stdio(connection) => connection.cancel(id, reason),
            #[cfg(feature = "http")]
            Link::Http(link) => link.cancel(id, reason),
        }
    }

    /// Give up on the request `id` without telling the server (over HTTP the response stream is
    /// closed all the same).
    pub fn forget(&self, id: u64) {
        match self {
            Link::Stdio(connection) => connection.forget(id),
            #[cfg(feature = "http")]
            Link::Http(link) => link.forget(id),
        }
    }

    /// End the link the way its transport prescribes; see [`Connection::stop`]. Over HTTP the
    /// requests in flight end and a legacy session is ended with `DELETE`, within `grace`.
    pub async fn stop(&self, grace: Duration) {
        match self {
            Link::Stdio(connection) => connection.stop(grace).await,
            #[cfg(feature = "http")]
            Link::Http(link) => link.stop(grace).await,
        }
    }

    /// How a stdio server exited; see [`Connection::exit_status`]. `None` over HTTP.
    pub async fn exit_status(&self, within: Duration) -> Option<ExitStatus> {
        match self {
            Link::Stdio(connection) => connection.exit_status(within).await,
            #[cfg(feature = "http")]
            Link::Http(_) => None,
        }
    }

    /// End the link at once.
    pub async fn kill(&self) {
        match self {
            Link::Stdio(connection) => connection.kill().await,
            #[cfg(feature = "http")]
            Link::Http(link) => link.kill(),
        }
    }

    /// Why the link ended, once it has.
    pub fn ended(&self) -> Option<Ended> {
        match self {
            Link::Stdio(connection) => connection.ended(),
            #[cfg(feature = "http")]
            Link::Http(link) => link.ended(),
        }
    }

    /// The process ID of a stdio server (or of its launcher); `None` over HTTP.
    pub fn pid(&self) -> Option<u32> {
        match self {
            Link::Stdio(connection) => connection.pid(),
            #[cfg(feature = "http")]
            Link::Http(_) => None,
        }
    }

    /// Accept JSON arrays of messages (a session of MCP 2025-03-26).
    pub fn accept_batches(&self) {
        match self {
            Link::Stdio(connection) => connection.accept_batches(),
            #[cfg(feature = "http")]
            Link::Http(link) => link.accept_batches(),
        }
    }

    /// The session is legacy (initialization-based): answer the server's requests from now on
    /// (`ping`, and `roots/list` when `roots`; anything else -32601). Over HTTP the requests from
    /// now on are legacy requests.
    pub fn begin_legacy(&self, roots: bool) {
        match self {
            Link::Stdio(connection) => connection.answer_requests(roots),
            #[cfg(feature = "http")]
            Link::Http(link) => link.begin_legacy(roots),
        }
    }

    /// The legacy session speaks `version`: over HTTP it is sent as `MCP-Protocol-Version`.
    #[cfg_attr(not(feature = "http"), allow(unused_variables))]
    pub fn legacy_version(&self, version: &str) {
        match self {
            Link::Stdio(_) => {}
            #[cfg(feature = "http")]
            Link::Http(link) => link.legacy_version(version),
        }
    }

    /// Whether the link is an HTTP link.
    pub fn is_http(&self) -> bool {
        match self {
            Link::Stdio(_) => false,
            #[cfg(feature = "http")]
            Link::Http(_) => true,
        }
    }
}
