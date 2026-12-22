//! Reins MCP adapter: the tools of [Model Context Protocol](https://modelcontextprotocol.io)
//! servers as Reins tools.
//!
//! An [`McpServer`] speaks JSON-RPC 2.0 with one MCP server: a child process over its standard
//! input and output (the MCP stdio transport, [`ServerConfig::command`]), or an endpoint over
//! Streamable HTTP ([`ServerConfig::url`], feature `http`, on by default). Each tool the server
//! lists becomes an [`McpTool`], a [`reins_core::tool::Tool`] named `mcp.<server>.<tool>` whose
//! input schema is the server's own. A server whose tools may ask for input
//! ([`ServerConfig::elicitation`], [`ServerConfig::sampling`]) also has a companion tool
//! `mcp.<server>` ([`McpCompanion`]) that continues such a call with the answers.
//!
//! # Protocol revision
//!
//! The client implements MCP revision **2026-07-28** ([`PROTOCOL_VERSION`]), the current revision
//! of the specification at <https://modelcontextprotocol.io/specification/2026-07-28> (its schema
//! is `schema/2026-07-28/schema.ts` in the specification repository). It follows that revision's
//! stdio backward-compatibility rules: it probes with `server/discover`; a server that answers
//! with a `DiscoverResult` or a recognized modern error is modern, any other answer or none
//! within the probe timeout makes it legacy, and the client then falls back to the `initialize`
//! handshake of the initialization-based revisions in [`LEGACY_VERSIONS`] (`initialize`, then
//! `notifications/initialized`).
//!
//! # Transports
//!
//! * **stdio**: one process per server, one JSON-RPC message per line.
//! * **Streamable HTTP** (feature `http`): one POST per message to [`ServerConfig::url`], with
//!   the headers of 2026-07-28 (`MCP-Protocol-Version`, `Mcp-Method`, `Mcp-Name`, and
//!   `Mcp-Param-*` for the parameters a tool annotates with `x-mcp-header`); the answer is a JSON
//!   body or an SSE stream, both bounded ([`HttpOptions`]). Closing the stream cancels the call.
//!   The probe is the same `server/discover`, with the HTTP rules of the backward compatibility
//!   section; a legacy server is spoken to in the Streamable HTTP shape of 2025-03-26 to
//!   2025-11-25 (`Mcp-Session-Id`, requests of the server answered by POST, `DELETE` when the
//!   server is stopped). The HTTP+SSE transport of 2024-11-05 is not supported. Redirects are
//!   never followed, so the bearer token ([`ServerConfig::token`]) reaches only the configured
//!   URL.
//!
//! # Input requests
//!
//! A modern tool may answer with an `InputRequiredResult` (multi round-trip requests). Roots
//! requests are answered by the adapter from the call's workspace ([`ServerConfig::roots`]);
//! elicitation and sampling become the error `tool_failed` with `data.reason` `input_required`,
//! a continuation handle and the requests in the shape of the protocol's section 6.8.8,
//! which a script's `mcp_call` loop answers with `input` and `model` actions before it calls the
//! companion tool. The whole exchange is in `docs/reference/mcp.md`, "Input requests".
//!
//! # What a tool may do
//!
//! The effects of an MCP tool come from the configuration ([`ServerConfig::effects`],
//! [`ToolConfig::effects`]), never from the server. A tool whose effects are not configured
//! declares every effect class ([`EffectClass::ALL`](reins_protocol::common::EffectClass::ALL)):
//! the most restrictive classification, so a run must grant every class and its policy must allow
//! the tool explicitly. Tool annotations such as `readOnlyHint` are untrusted hints: they are kept
//! ([`McpTool::annotations`]) and never widen what is permitted. A tool is idempotent only when
//! the configuration says so.
//!
//! # Results
//!
//! A tool's value is `{"content": [...], "structured": ...}`: the content blocks of the MCP
//! result, converted (the shapes are in `docs/reference/mcp.md`, "Values"), and its
//! `structuredContent` when there is one. Content beyond [`McpOptions::max_inline_bytes`] is stored
//! as an artifact of the run through the call's artifacts handle
//! ([`ToolCall::artifacts`](reins_core::tool::ToolCall::artifacts)) and appears as an artifact
//! reference, as the large outputs of other tools do. A result with `isError` is the error
//! `tool_failed`, whose message carries the server's text so that a model can correct its call.
//!
//! # Processes
//!
//! A server is started without a shell: [`ServerConfig::command`] is the argument vector, and its
//! first item is looked up on the `PATH` of the caller's environment when it has no path
//! separator. Its environment holds only the baseline of protocol section 9
//! ([`ENV_BASELINE`]) and what [`ServerConfig::env`] adds. On Unix it runs in a process group of
//! its own, which is killed when the server is stopped or has exited. With a
//! [`McpOptions::launcher`] (the runtime's resident launcher, `--launch ... --`), the launcher
//! applies its resource limits and ends the server when the runtime dies. On Windows, a server
//! started without a launcher runs in a kill-on-close job object of its own (through `reins-sys`),
//! so stopping it ends its whole process tree. A server that exits is started again at the next
//! call.

use std::ops::RangeInclusive;

mod companion;
mod config;
mod connection;
mod content;
mod continuation;
mod headers;
#[cfg(feature = "http")]
mod http;
mod input;
mod jsonrpc;
mod link;
mod process;
mod server;
mod session;
mod tool;

pub use crate::companion::McpCompanion;
pub use crate::config::{
    ConfigError, Diagnostics, EnvironmentSource, HttpOptions, Launcher, McpOptions, SamplingConfig,
    ServerConfig, TokenSource, ToolConfig,
};
pub use crate::headers::encode_header_value;
pub use crate::server::{Era, McpServer, ServerInfo, SkippedTool, StartError, Transport};
pub use crate::tool::McpTool;

/// The MCP revision this client speaks to modern servers.
pub const PROTOCOL_VERSION: &str = "2026-07-28";

/// The initialization-based MCP revisions this client accepts from legacy servers, newest first.
/// The first is the one it asks for in `initialize`.
pub const LEGACY_VERSIONS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

/// The prefix of the Reins name of every MCP tool: `mcp.<server>.<tool>`.
pub const TOOL_PREFIX: &str = "mcp";

/// The variables a server gets from the caller's environment without asking: the worker baseline
/// of protocol section 9.
#[cfg(not(windows))]
pub const ENV_BASELINE: &[&str] = &["PATH", "HOME", "LANG", "LC_ALL", "TZ", "TMPDIR"];
/// The variables a server gets from the caller's environment without asking: the worker baseline
/// of protocol section 9.
#[cfg(windows)]
pub const ENV_BASELINE: &[&str] = &[
    "PATH",
    "HOME",
    "LANG",
    "LC_ALL",
    "TZ",
    "TMPDIR",
    "SystemRoot",
    "PATHEXT",
    "TEMP",
    "TMP",
    "USERPROFILE",
];

/// How long starting a server may take by default: the process, the version probe, the
/// handshake and the tool listing.
pub const DEFAULT_INIT_MS: u64 = 10_000;
/// How long the `server/discover` probe waits for an answer by default before the server is
/// taken to be legacy.
pub const DEFAULT_PROBE_MS: u64 = 3_000;
/// How long a server has to exit by default after its input was closed, and again after SIGTERM.
pub const DEFAULT_STOP_MS: u64 = 2_000;
/// How many bytes of content a tool's value holds inline by default; the rest goes to artifacts.
pub const DEFAULT_MAX_INLINE_BYTES: usize = 32 * 1024;

/// The longest [`ServerConfig::url`], in bytes.
pub const MAX_URL_BYTES: usize = 2048;
/// The longest token ([`ServerConfig::token`]), in characters.
pub const MAX_TOKEN_BYTES: usize = 8192;

/// The default of [`HttpOptions::max_response_bytes`]: the stdio line bound.
pub const DEFAULT_HTTP_MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
/// The range of [`HttpOptions::max_response_bytes`] (`mcp.http.max_response_bytes`).
pub const HTTP_MAX_RESPONSE_BYTES: RangeInclusive<usize> = 1024..=268_435_456;
/// The default of [`HttpOptions::max_notifications`].
pub const DEFAULT_HTTP_MAX_NOTIFICATIONS: usize = 10_000;
/// The range of [`HttpOptions::max_notifications`] (`mcp.http.max_notifications`).
pub const HTTP_MAX_NOTIFICATIONS: RangeInclusive<usize> = 0..=1_000_000;
/// The default of [`HttpOptions::max_concurrent`].
pub const DEFAULT_HTTP_MAX_CONCURRENT: usize = 16;
/// The range of [`HttpOptions::max_concurrent`] (`mcp.http.max_concurrent`).
pub const HTTP_MAX_CONCURRENT: RangeInclusive<usize> = 1..=256;
/// The default of [`HttpOptions::connect_ms`].
pub const DEFAULT_HTTP_CONNECT_MS: u64 = 10_000;
/// The range of [`HttpOptions::connect_ms`] (`mcp.http.connect_ms`).
pub const HTTP_CONNECT_MS: RangeInclusive<u64> = 100..=120_000;

/// The default of [`ServerConfig::input_rounds`].
pub const DEFAULT_INPUT_ROUNDS: u32 = 8;
/// The range of [`ServerConfig::input_rounds`] (`mcp.servers.<s>.input_rounds`).
pub const INPUT_ROUNDS: RangeInclusive<u32> = 1..=64;
/// The default of [`SamplingConfig::max_tokens`].
pub const DEFAULT_SAMPLING_MAX_TOKENS: u64 = 4096;
/// The range of [`SamplingConfig::max_tokens`] (`mcp.servers.<s>.sampling.max_tokens`).
pub const SAMPLING_MAX_TOKENS: RangeInclusive<u64> = 1..=1_000_000;
/// The default of [`McpOptions::continuations`].
pub const DEFAULT_CONTINUATIONS: usize = 1024;
/// The range of [`McpOptions::continuations`] (`mcp.continuations`).
pub const CONTINUATIONS: RangeInclusive<usize> = 1..=65_536;
/// The default of [`McpOptions::continuation_ms`]: a day.
pub const DEFAULT_CONTINUATION_MS: u64 = 86_400_000;
/// The range of [`McpOptions::continuation_ms`] (`mcp.continuation_ms`).
pub const CONTINUATION_MS: RangeInclusive<u64> = 1000..=604_800_000;

/// The Reins tool name of the MCP tool `tool` of the server `server`, when it is a valid name.
pub fn tool_name(server: &str, tool: &str) -> Option<reins_protocol::ident::Name> {
    if config::check_server_name(server).is_err() || !config::is_tool_name(tool) {
        return None;
    }
    reins_protocol::ident::Name::new(format!("{TOOL_PREFIX}.{server}.{tool}")).ok()
}

/// The server and MCP tool names of a Reins tool name `mcp.<server>.<tool>`.
pub fn split_tool_name(name: &str) -> Option<(&str, &str)> {
    let rest = name.strip_prefix(TOOL_PREFIX)?.strip_prefix('.')?;
    let (server, tool) = rest.split_once('.')?;
    (!server.is_empty() && !tool.is_empty()).then_some((server, tool))
}

/// The Reins name of the companion tool of the server `server`, `mcp.<server>`, when `server`
/// is a valid server name.
pub fn companion_name(server: &str) -> Option<reins_protocol::ident::Name> {
    config::check_server_name(server).ok()?;
    reins_protocol::ident::Name::new(format!("{TOOL_PREFIX}.{server}")).ok()
}

/// The server of a companion tool name `mcp.<server>` (two components, so it never collides with
/// `mcp.<server>.<tool>`), when `name` is one.
pub fn companion_server(name: &str) -> Option<&str> {
    let server = name.strip_prefix(TOOL_PREFIX)?.strip_prefix('.')?;
    config::check_server_name(server).ok()?;
    Some(server)
}

/// The examples of the README.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct Readme;
