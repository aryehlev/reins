//! Reins MCP adapter: the tools of [Model Context Protocol](https://modelcontextprotocol.io)
//! servers as Reins tools.
//!
//! An [`McpServer`] starts one MCP server as a child process and speaks JSON-RPC 2.0 with it over
//! its standard input and output (the MCP stdio transport). Each tool the server lists becomes an
//! [`McpTool`], a [`reins_core::tool::Tool`] named `mcp.<server>.<tool>` whose input schema is the
//! server's own.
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
//! result, converted (see the crate README for the shapes), and its `structuredContent` when there
//! is one. Content beyond [`McpOptions::max_inline_bytes`] is stored as an artifact of the run
//! when a store is configured ([`McpOptions::artifacts`]) and appears as an artifact reference,
//! as the large outputs of other tools do. A result with `isError` is the error `tool_failed`,
//! whose message carries the server's text so that a model can correct its call.
//!
//! # Processes
//!
//! A server is started without a shell: [`ServerConfig::command`] is the argument vector, and its
//! first item is looked up on the `PATH` of the caller's environment when it has no path
//! separator. Its environment holds only the baseline of protocol section 9
//! ([`ENV_BASELINE`]) and what [`ServerConfig::env`] adds. On Unix it runs in a process group of
//! its own, which is killed when the server is stopped or has exited. A server that exits is
//! started again at the next call.

mod config;
mod connection;
mod content;
mod jsonrpc;
mod process;
mod server;
mod session;
mod tool;

pub use crate::config::{
    ConfigError, Diagnostics, EnvironmentSource, Launcher, McpOptions, ServerConfig, ToolConfig,
};
pub use crate::server::{Era, McpServer, ServerInfo, SkippedTool, StartError};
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
