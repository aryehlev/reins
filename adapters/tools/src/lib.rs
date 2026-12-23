//! Workspaces, tools and an executor for coding harnesses built on reins-core.
//!
//! * [`workspace`]: `local` and `disposable` workspaces on real directories, with
//!   content-addressed revisions computed incrementally, path confinement, base-hash checks and
//!   atomic writes ([`DirWorkspaces`], [`DirWorkspace`]).
//! * [`exec`]: a subprocess executor with a scrubbed environment, timeouts, output caps,
//!   cancellation and isolation levels detected at runtime ([`Executor`]).
//! * [`launch`]: the resident launcher every process of the runtime and of the executor starts
//!   through: it ends with its parent, runs under [`Limits`](launch::Limits) and, on Linux, in
//!   the sandbox (`--sandbox-exec`); [`launch::dispatch`] makes a binary its own launcher.
//! * [`tools`]: core `Tool`s for the workspace (`workspace.*`), git (`git.*`), commands
//!   (`exec.run`) and checks (`check`), built together by [`Toolbox`].
//! * [`profiles`]: check profiles detected from project files or configured.
//! * [`vdiff`]: the verified diff format: a git-compatible unified diff with per-file base and
//!   result hashes; [`verified`] reads it on the host side and applies it to a directory after
//!   checking every base hash.
//!
//! # With an `EngineBuilder`
//!
//! `README.md` shows the tools in an `Agent`. The same parts in an engine you build yourself:
//!
//! ```
//! use std::path::Path;
//! use std::sync::Arc;
//!
//! use reins_core::engine::Engine;
//! use reins_core::store::{MemoryStore, Store};
//! use reins_tools::{DirWorkspaces, Executor, StoreArtifacts, Toolbox};
//!
//! async fn engine(state: &Path) -> Result<Engine, Box<dyn std::error::Error>> {
//!     let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
//!     let executor = Arc::new(Executor::new());
//!     let workspaces = DirWorkspaces::builder(state)
//!         .executor(executor.clone())
//!         .build()?;
//!     let toolbox =
//!         Toolbox::new(executor.clone()).artifacts(StoreArtifacts::new(store.clone()));
//!
//!     let mut builder = Engine::builder()
//!         .store(store)
//!         .workspaces(Arc::new(workspaces))
//!         .isolation(&executor.available().await);
//!     for tool in toolbox.tools() {
//!         builder = builder.tool(tool);
//!     }
//!     Ok(builder.build()?) // add your controllers and models before this
//! }
//! ```
//!
//! What each part does, its options and its limits: `docs/reference/tools.md` in the repository.

pub mod artifacts;
pub mod exec;
pub mod filter;
pub mod launch;
pub mod objects;
pub mod path;
pub mod profiles;
pub mod tools;
pub mod vdiff;
pub mod verified;
pub mod workspace;

mod error;
mod fsutil;
mod retention;
#[cfg(target_os = "linux")]
mod sandbox;

pub use artifacts::{ArtifactSink, JoinedDiff, StoreArtifacts};
pub use exec::{Command, ExecConfig, ExecError, Executor, Output, Process};
pub use fsutil::base64_decode;
pub use profiles::{CheckProfile, Counts, Detection, PassRule};
pub use tools::{CheckTool, ExecRule, ExecTool, Toolbox};
pub use verified::{fetch, VerifiedDiff, VerifiedFile};
pub use workspace::{
    DirWorkspace, DirWorkspaces, DirWorkspacesBuilder, GcReport, GitMode, WorkspaceOptions,
};

/// The examples of the README.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct Readme;
