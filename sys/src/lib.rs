//! Operating-system support for Reins that neither the standard library nor `rustix` offers, in
//! safe code only.
//!
//! Today that is one thing: **Windows job objects** (`job`, Windows only), through the
//! [`win32job`](https://crates.io/crates/win32job) crate, a safe wrapper over the Win32 job API.
//! This crate adds no `unsafe` code of its own: it inherits the workspace's
//! `unsafe_code = "forbid"`. On every other platform the crate is empty and depends on nothing.
//!
//! What it is for (protocol section 10.12, the `process` level on Windows):
//!
//! * the runtime puts itself in a `job::KillOnCloseJob` at start and keeps the handle for its
//!   whole life (`job::contain_current_process`): when the runtime ends, however it ends,
//!   Windows ends every process it started and everything those started;
//! * the resident launcher of `reins-tools` (`reins_tools::launch`) puts itself in a nested job
//!   of its own *before* it starts its program, so the program is in the job from its first
//!   instruction; ending the launcher ends the program's whole tree;
//! * without a launcher, a process is assigned to a job of its own right after it starts
//!   (`job::KillOnCloseJob::assign_raw_handle`); closing the job ends its tree, except what the
//!   process started in the moment before the assignment.
//!
//! What `win32job` 2.1 does not offer, and this crate therefore does not do: limits on a job's
//! committed memory or CPU time (`JOB_OBJECT_LIMIT_PROCESS_MEMORY`, `PerProcessUserTimeLimit`),
//! `TerminateJobObject` (closing the last handle of a kill-on-close job ends its processes
//! instead), `IsProcessInJob` and `JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION`. The Reins
//! runtime refuses resource limits on Windows for that reason (`workers.limits`, `tools.limits`).

#[cfg(windows)]
pub mod job;

/// The examples of the README.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct Readme;
