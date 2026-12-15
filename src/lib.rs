//! Reins: a headless SDK for building coding harnesses.
//!
//! This crate is the facade of the workspace. It has no code of its own: it re-exports the
//! member crates under one name, each behind a feature of the same name, so that a program can
//! depend on `reins` alone.
//!
//! | Module | Crate | Feature | What it is |
//! |---|---|---|---|
//! | [`protocol`] | `reins-protocol` | `protocol` (default) | The wire protocol: typed messages, embedded JSON Schemas, validation, the line codec and capability negotiation. |
//!
//! The protocol itself is specified, independently of any language, in `protocol/README.md` of
//! the repository.

#[cfg(feature = "protocol")]
#[doc(inline)]
pub use reins_protocol as protocol;
