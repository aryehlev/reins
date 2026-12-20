//! Workspaces, tools and an executor for coding harnesses built on reins-core.
//!
//! * [`workspace`]: `local` and `disposable` workspaces on real directories, with
//!   content-addressed revisions computed incrementally, path confinement, base-hash checks and
//!   atomic writes ([`DirWorkspaces`], [`DirWorkspace`]).
//! * [`exec`]: a subprocess executor with a scrubbed environment, timeouts, output caps,
//!   cancellation and isolation levels detected at runtime ([`Executor`]).
//! * [`tools`]: core `Tool`s for the workspace (`workspace.*`), git (`git.*`), commands
//!   (`exec.run`) and checks (`check`), built together by [`Toolbox`].
//! * [`profiles`]: check profiles detected from project files or configured.
//! * [`vdiff`]: the verified diff format: a git-compatible unified diff with per-file base and
//!   result hashes; [`verified`] reads it on the host side and applies it to a directory after
//!   checking every base hash.
//!
//! See `README.md` for the design and its limits.

pub mod artifacts;
pub mod exec;
pub mod filter;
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

pub use artifacts::{ArtifactSink, StoreArtifacts};
pub use exec::{Command, ExecConfig, ExecError, Executor, Output};
pub use fsutil::base64_decode;
pub use profiles::{CheckProfile, Counts, Detection, PassRule};
pub use tools::{CheckTool, ExecRule, ExecTool, Toolbox};
pub use verified::{fetch, VerifiedDiff, VerifiedFile};
pub use workspace::{
    DirWorkspace, DirWorkspaces, DirWorkspacesBuilder, GcReport, GitMode, WorkspaceOptions,
};
