//! Windows job objects that end every process in them when their last handle closes.
//!
//! A [`KillOnCloseJob`] is created with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` and no security
//! attributes, so its handle is not inherited by the processes the current one starts: the value
//! holds the only handle. Dropping it (or [`KillOnCloseJob::close`]) closes that handle, and
//! Windows then ends every process in the job, with everything those processes started after
//! they were assigned (a child process starts in the jobs of its parent). Windows 8 and later
//! nest jobs, so a process that is already in a job (the runtime's) can be assigned to another
//! one (the launcher's).
//!
//! Everything here wraps the `win32job` crate: no `unsafe` code is added.

use std::io;
use std::os::windows::io::{AsRawHandle, RawHandle};

use win32job::{ExtendedLimitInfo, Job};

/// A job object that ends every process in it when its handle is closed
/// (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`). The handle is not inheritable, so this value is the
/// only handle there is: dropping it ends every process in the job, the current process
/// included when it is in the job.
#[derive(Debug)]
pub struct KillOnCloseJob {
    job: Job,
}

impl KillOnCloseJob {
    /// Create an anonymous kill-on-close job with no other limit.
    pub fn new() -> io::Result<Self> {
        let mut info = ExtendedLimitInfo::new();
        info.limit_kill_on_job_close();
        let job = Job::create_with_limit_info(&info).map_err(io::Error::from)?;
        Ok(Self { job })
    }

    /// Assign the current process to the job. Every process it starts afterwards starts in the
    /// job too. Fails when Windows refuses to nest the job in one the process is already in
    /// (an outer job that forbids it, or Windows before 8).
    pub fn assign_current(&self) -> io::Result<()> {
        self.job.assign_current_process().map_err(io::Error::from)
    }

    /// Assign a process the current one holds a handle to (a [`std::process::Child`]): from now
    /// on, closing the job ends it and every process it starts afterwards. Processes it started
    /// before the assignment are not in the job.
    pub fn assign<P: AsRawHandle + ?Sized>(&self, process: &P) -> io::Result<()> {
        self.assign_raw_handle(process.as_raw_handle())
    }

    /// [`assign`](Self::assign) for a raw process handle, such as the one
    /// `tokio::process::Child::raw_handle` gives. The handle must stay open for the duration of
    /// the call (the child that owns it must not have been dropped); a value that is not a
    /// process handle makes the call fail with the operating system's error.
    pub fn assign_raw_handle(&self, process: RawHandle) -> io::Result<()> {
        // The Win32 handle value as win32job takes it; no pointer is dereferenced here.
        self.job
            .assign_process(process as isize)
            .map_err(io::Error::from)
    }

    /// Close the job's handle: Windows ends every process in the job. The same as dropping the
    /// value; named for call sites where ending the tree is the point.
    pub fn close(self) {
        drop(self);
    }

    /// Keep the job's handle open until the current process ends, without holding the value:
    /// the handle is closed by Windows when the process exits, which then ends every other
    /// process in the job.
    pub fn keep_until_exit(self) {
        std::mem::forget(self);
    }
}

/// Put the current process in a new [`KillOnCloseJob`] and keep the job's handle until the
/// process ends ([`KillOnCloseJob::keep_until_exit`]). From then on every process it starts is
/// in the job, and all of them are ended when the current process ends, however it ends. This
/// is what a runtime calls at start, before it starts anything.
pub fn contain_current_process() -> io::Result<()> {
    let job = KillOnCloseJob::new()?;
    job.assign_current()?;
    job.keep_until_exit();
    Ok(())
}
