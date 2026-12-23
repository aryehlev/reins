//! Reins: a headless SDK for building coding harnesses.
//!
//! This crate is the facade of the workspace. It has no code of its own: it re-exports the
//! member crates under one name, each behind a feature of the same name, so that a program can
//! depend on `reins` alone.
//!
//! | Module | Crate | Feature | What it is |
//! |---|---|---|---|
//! | [`protocol`] | `reins-protocol` | `protocol` (default) | The wire protocol: typed messages, embedded JSON Schemas, validation, the line codec and capability negotiation. |
//! | [`core`] | `reins-core` | `core` (default) | The engine: the host API, run semantics, policy and approvals, durability and recovery, the extension traits, the script controller and the `Agent` convenience layer. |
//! | [`models`] | `reins-models` | `models` (default) | Live model adapters: Anthropic Messages and OpenAI-compatible chat completions, a router that binds roles to providers, recording and replay. |
//! | [`tools`] | `reins-tools` | `tools` (default) | Repository tools: local and disposable workspaces, file tools, controlled execution, git tools, checks and verified diffs. |
//! | [`coding`] | `reins-coding` | `coding` (default) | The default coding loop (repair), the read-only reviewer, a repository context builder and verification presets, built on the public API of `core` alone; with `tools` as well, `CodingAgent` and `ReviewAgent` over the repository tools. |
//! | `sqlite` | `reins-sqlite` | `sqlite` | The durable store on SQLite: runs, events, effects, artifacts and leases in one file that several processes share, so that a run suspended in one process is resumed in another. Not a default feature: it compiles SQLite from C source. |
//! | `mcp` | `reins-mcp` | `mcp` | An MCP client over stdio (revision 2026-07-28, with a fallback for earlier ones): the tools of Model Context Protocol servers as reins tools named `mcp.<server>.<tool>`, with effects taken from configuration (every class by default), deadlines, cancellation and large content stored as artifacts. Not a default feature. |
//! | `lsp` | `reins-lsp` | `lsp` | Language servers as read-only reins tools: `code.definition`, `code.references`, `code.symbols` and `code.diagnostics`, about the files as they are now, each answer saying whether it is complete. Not a default feature. |
//!
//! Without default features nothing is re-exported; `default-features = false, features =
//! ["core"]` keeps the engine without the HTTP client and the repository tools, and `features =
//! ["coding"]` the loop and the reviewer without the repository tools.
//!
//! The protocol itself is specified, independently of any language, in `protocol/README.md` of
//! the repository.

#[cfg(feature = "protocol")]
#[doc(inline)]
pub use reins_protocol as protocol;

#[cfg(feature = "core")]
#[doc(inline)]
pub use reins_core as core;

#[cfg(feature = "models")]
#[doc(inline)]
pub use reins_models as models;

#[cfg(feature = "tools")]
#[doc(inline)]
pub use reins_tools as tools;

#[cfg(feature = "coding")]
#[doc(inline)]
pub use reins_coding as coding;

#[cfg(feature = "sqlite")]
#[doc(inline)]
pub use reins_sqlite as sqlite;

#[cfg(feature = "mcp")]
#[doc(inline)]
pub use reins_mcp as mcp;

#[cfg(feature = "lsp")]
#[doc(inline)]
pub use reins_lsp as lsp;
