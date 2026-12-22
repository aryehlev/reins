//! The Reins default coding loop and read-only reviewer, built on the public API alone.
//!
//! This crate is a *normal consumer* of `reins-core`: the loop and the reviewer are ordinary
//! [`Controller`](reins_core::controller::Controller)s whose whole state lives in the JSON
//! controller state, and the engine treats them exactly like a worker's controller (capability
//! checks and reply-schema validation apply). Nothing here needs a privileged engine call; every
//! public primitive the crate missed is recorded in `docs/missing-primitives.md` of the
//! repository. `docs/reference/coding.md` there describes everything in detail.
//!
//! | Item | What it is |
//! |---|---|
//! | [`Repair`], [`RepairLoop`] | The default coding loop: search, read, edit, run checks, repair failures, finish with evidence for the candidate revision. Built-in name [`REPAIR`]. |
//! | [`Review`], [`ReviewLoop`] | The read-only reviewer: inspect changes, submit structured findings whose locations are checked against the workspace. Built-in name [`REVIEW`]. |
//! | [`require`], [`Verify`], [`Check`] | Verification presets: the evidence the loop produces after each attempt, which is also the engine's `verify.require`. |
//! | [`RepoContext`] | A context builder: a repository map and the project rules files, appended to the system prompt as data. |
//! | [`register::register_run_aware`] | Registers `coding.repair` and `coding.review` on an engine builder, for programs that offer them as built-in controllers. Each run's controller is built from the tools and the gate of that run. |
//! | [`register()`], [`register::builtin`] | Older ways to do the same: factories over the engine's static tools, and one controller for a run whose tools come from an `Extensions` resolver. |
//! | `CodingAgent`, `ReviewAgent` (module `agent`) | (feature `tools`) An `Agent` from parts: a model provider, directory workspaces, the toolbox, the loop, the preset and the policy. |
//! | [`chat`] | History helpers: assistant messages with `raw` passed through, tool results, truncation, tool specifications as `ChatTool`s. |
//! | [`options`] | Option types and the embedded JSON Schemas (`coding/schema/`). |
//! | [`prompts`] | The default system prompts. |
//!
//! ```
//! use reins_coding::{require, Repair};
//! use reins_core::tool::{ScriptedTool, Tool};
//! use reins_protocol::common::EffectClass;
//!
//! let check = ScriptedTool::new("check", vec![EffectClass::FsRead, EffectClass::Exec], true);
//! let repair = Repair::new()          // model role "coder"
//!     .max_repairs(2)
//!     .verify(require(["python.test"])) // checks after each attempt; also verify.require
//!     .tools(&[check.spec()])          // specifications of the run's tools
//!     .build()
//!     .unwrap();                       // Arc<dyn Controller>
//! # let _ = repair;
//! ```

pub mod chat;
pub mod checks;
pub mod context;
pub mod options;
pub mod prompts;
pub mod repair;
pub mod review;

#[cfg(feature = "tools")]
pub mod agent;

pub mod register;

pub use checks::{require, Check, CheckResult, ResolvedCheck, Verify};
pub use context::RepoContext;
pub use options::{RepairOptions, ReviewOptions, Schema};
pub use register::register;
pub use repair::{Repair, RepairLoop, REPAIR};
pub use review::{Review, ReviewLoop, REVIEW, SUBMIT};

#[cfg(feature = "tools")]
pub use agent::{CodingAgent, CodingAgentBuilder, ReviewAgent, ReviewAgentBuilder};
