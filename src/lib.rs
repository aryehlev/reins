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
//!
//! The protocol itself is specified, independently of any language, in `protocol/README.md` of
//! the repository.

#[cfg(feature = "protocol")]
#[doc(inline)]
pub use reins_protocol as protocol;

#[cfg(feature = "core")]
#[doc(inline)]
pub use reins_core as core;
