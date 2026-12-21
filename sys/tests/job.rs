//! Job objects on Windows. These tests compile on every platform's Windows cross build
//! (`ci/cross-check.sh` builds and links them for `x86_64-pc-windows-gnu`) and run only on a
//! Windows host: Wine does not start on the release machine, so running them is a release step
//! (`docs/releasing.md`). On other platforms this file is empty.

#![cfg(windows)]

use std::io::Read;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use reins_sys::job::KillOnCloseJob;

/// A process that runs for ten minutes unless it is ended: `ping` waits a second per echo.
fn long_running() -> Command {
    let mut command = Command::new("ping");
    command
        .args(["-n", "600", "127.0.0.1"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command
}

/// Wait at most `limit` for `child` to exit.
fn exits_within(child: &mut Child, limit: Duration) -> bool {
    let start = Instant::now();
    while start.elapsed() < limit {
        if child.try_wait().expect("try_wait").is_some() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    false
}

#[test]
fn processes_in_a_job_end_when_its_handle_closes() {
    let job = KillOnCloseJob::new().expect("a job");
    let mut child = long_running().spawn().expect("ping starts");
    job.assign(&child).expect("assigned");
    assert!(!exits_within(&mut child, Duration::from_millis(500)));
    job.close();
    assert!(exits_within(&mut child, Duration::from_secs(10)));
}

#[test]
fn a_raw_handle_can_be_assigned() {
    use std::os::windows::io::AsRawHandle;
    let job = KillOnCloseJob::new().expect("a job");
    let mut child = long_running().spawn().expect("ping starts");
    job.assign_raw_handle(child.as_raw_handle())
        .expect("assigned");
    drop(job);
    assert!(exits_within(&mut child, Duration::from_secs(10)));
}

/// A process the assigned child starts after the assignment is in the job too. The child and
/// its grandchild share the child's standard output: the pipe reaches end of file only when
/// both have ended.
#[test]
fn a_grandchild_ends_with_the_job() {
    let job = KillOnCloseJob::new().expect("a job");
    // The second ping starts a second after the first, well after the assignment.
    let mut child = Command::new("cmd")
        .args(["/C", "ping -n 2 127.0.0.1 >NUL & ping -n 600 127.0.0.1"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("cmd starts");
    job.assign(&child).expect("assigned");
    let mut stdout = child.stdout.take().expect("piped");
    std::thread::sleep(Duration::from_secs(3));
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let mut sink = Vec::new();
        let _ = stdout.read_to_end(&mut sink);
        let _ = sender.send(());
    });
    assert!(
        receiver.recv_timeout(Duration::from_millis(500)).is_err(),
        "the grandchild still holds the pipe while the job is open"
    );
    job.close();
    assert!(
        receiver.recv_timeout(Duration::from_secs(10)).is_ok(),
        "the grandchild ended with the job"
    );
    assert!(exits_within(&mut child, Duration::from_secs(10)));
}

#[test]
fn closing_a_job_ends_only_its_own_processes() {
    let first = KillOnCloseJob::new().expect("a job");
    let second = KillOnCloseJob::new().expect("a job");
    let mut one = long_running().spawn().expect("ping starts");
    let mut two = long_running().spawn().expect("ping starts");
    first.assign(&one).expect("assigned");
    second.assign(&two).expect("assigned");
    second.close();
    assert!(exits_within(&mut two, Duration::from_secs(10)));
    assert!(!exits_within(&mut one, Duration::from_millis(500)));
    first.close();
    assert!(exits_within(&mut one, Duration::from_secs(10)));
}
