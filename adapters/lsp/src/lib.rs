//! Code navigation and diagnostics from language servers, as tools of the Reins engine.
//!
//! The operator configures the servers; [`LanguageServers`] starts one when a tool needs it, for
//! each workspace directory, keeps it told of every change of the files, and stops it. The tools
//! are read-only: `code.definition`, `code.references`, `code.symbols` and `code.diagnostics`.
//!
//! Two promises: an answer is complete or says that it is not (`complete`, `note`), and it is
//! about the files as they are when it is asked for (`revision`). Diagnostics are a hint for the
//! agent, not evidence: only checks prove something.

mod answer;
mod ask;
mod check;
mod config;
mod connection;
mod events;
mod frame;
mod installed;
mod names;
mod pool;
mod preset;
mod projects;
mod session;
mod spec;
mod sync;
mod text;
mod tools;
mod uri;

pub use config::{ConfigError, Options, ServerConfig, MAX_MS, MAX_RUNNING};
pub use pool::LanguageServers;
pub use preset::Preset;

/// Where the end of a server's standard error goes.
type Log = std::sync::Arc<dyn Fn(&str) + Send + Sync>;

/// The example of the README.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct Readme;
