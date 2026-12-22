//! Reins core: the engine of the Reins protocol, as a library.
//!
//! `reins-core` implements the runtime side of the three contracts of `protocol/README.md` for
//! runs that execute in-process: the host API of section 8 ([`engine::Engine`]), the semantics of
//! section 10 (decisions and effects, policy and approvals, signals, cancellation, budgets,
//! evidence and the verification gate, durability and recovery) and the extension points through
//! which an application supplies controllers, models, tools, policies, context, workspaces, a store
//! and observers. It does no I/O of its own: the store, the workspaces and every adapter are traits,
//! and the implementations in this crate ([`store::MemoryStore`], [`workspace::MemoryWorkspace`],
//! [`model::ScriptedProvider`], [`tool::ScriptedTool`]) are in memory.
//!
//! # Two ways to write a harness
//!
//! * **Compose a loop** with [`agent::Agent`]: pick a controller (for example the reference
//!   [`reference::Repair`]), models, tools, a policy and verification requirements, then start
//!   tasks and use the [`agent::Run`] handle.
//! * **Write the loop** as a [`controller::Controller`] (a decide function), or as straight-line
//!   async code with [`script::controller`], and run it on an [`engine::Engine`].
//!
//! Neither path has privileges the other lacks: both reach the engine through the same contract.
//!
//! # Modules
//!
//! | Module | What it holds |
//! |---|---|
//! | [`engine`] | The host API ([`engine::Engine`], [`engine::EngineBuilder`], [`engine::Subscription`]) and the drivers that execute runs. |
//! | [`agent`] | The convenience layer: [`agent::Agent`], [`agent::AgentConfig`], [`agent::Task`], [`agent::Run`]. |
//! | [`controller`] | [`controller::Controller`], [`controller::DecideCall`], [`controller::Decision`], `FnController`, `ScriptedController`. |
//! | [`script`] | Controllers written as async code, run by deterministic journal replay. |
//! | [`reference`](mod@reference) | The reference controllers `one-pass` and `repair` of section 6.7. |
//! | [`model`] | [`model::ModelProvider`], its call and output, and the scripted provider. |
//! | [`tool`] | [`tool::Tool`], its call and output, reconciliation, forks, `ScriptedTool` and `FnTool`. |
//! | [`artifacts`] | [`artifacts::Artifacts`], the artifact handle of one call, and its bounds ([`artifacts::ArtifactLimits`]). |
//! | [`policy`] | [`policy::Policy`] for host policies and the static rules of section 10.4. |
//! | [`context`] | [`context::ContextBuilder`] and a builder that adds workspace files. |
//! | [`workspace`] | [`workspace::Workspace`], [`workspace::WorkspaceProvider`] and the in-memory implementations. |
//! | [`store`] | [`store::Store`], commits, leases, effect and artifact records, [`store::MemoryStore`]. |
//! | [`observer`] | [`observer::Observer`] and the redaction every observer's events go through. |
//! | [`record`] | The run record: the serialisable state of one run. |
//! | [`reducer`] | The pure session reducer that turns facts into state, events and effect records. |
//! | [`call`] | Cancellation tokens and delta sinks handed to adapters. |
//! | [`time`] | [`time::Clock`], the system clock and a manual clock for tests. |
//! | [`ids`] | [`ids::IdSource`] and the identifier schemes. |
//! | [`hash`] | SHA-256 digests and RFC 8785 canonical JSON for argument hashes. |
//! | [`diff`] | Unified diffs: parse, apply, reverse, produce. |
//! | [`wire`] | A tap on every message the engine produces, and a schema check built on it. |
//! | [`testing`] | Failure injection for stores, and a conformance suite for store implementations ([`testing::store_suite`]). |
//! | [`error`] | [`Error`], the structured error objects of the specification. |
//!
//! The crate's `README.md` is the way in. `docs/reference/core.md` of the repository describes the
//! host API, the durability model, child runs and every limit in prose.

pub mod agent;
pub mod artifacts;
pub mod call;
pub mod context;
pub mod controller;
pub mod diff;
pub mod engine;
pub mod error;
pub mod extensions;
pub mod hash;
pub mod ids;
pub mod model;
pub mod observer;
pub mod policy;
pub mod record;
pub mod reducer;
pub mod reference;
pub mod script;
pub mod store;
pub mod testing;
pub mod time;
pub mod tool;
pub mod wire;
pub mod workspace;

pub use crate::agent::{Agent, AgentConfig, Run};
pub use crate::engine::{Engine, EngineBuilder};
pub use crate::error::{Error, Result};

/// The examples of the README.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct Readme;
