# reins-sys

Operating-system support for Reins that neither the standard library nor `rustix` offers, in safe code only.
Today that is **Windows job objects**, through the [`win32job`](https://crates.io/crates/win32job) crate (2.1,
MIT OR Apache-2.0), a safe wrapper over the Win32 job API. This crate adds no `unsafe` code: it inherits the
workspace's `unsafe_code = "forbid"`. On every platform other than Windows it is empty and depends on nothing.

## API (Windows)

| Item | What it does |
|---|---|
| `job::KillOnCloseJob::new()` | An anonymous job with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`. Its handle is not inheritable, so the value is the only handle. |
| `KillOnCloseJob::assign_current()` | Puts the current process in the job; every process it starts afterwards starts in it too. Windows 8 and later nest jobs. |
| `KillOnCloseJob::assign(&child)` | Puts a process the current one holds a handle to (`std::process::Child`, anything `AsRawHandle`) in the job. |
| `KillOnCloseJob::assign_raw_handle(handle)` | The same for a raw process handle (`tokio::process::Child::raw_handle`). |
| `KillOnCloseJob::close()` / drop | Closes the handle: Windows ends every process in the job. |
| `KillOnCloseJob::keep_until_exit()` | Keeps the handle open until the current process ends (Windows closes it then). |
| `job::contain_current_process()` | A new kill-on-close job, the current process assigned, the handle kept until exit. |

## How Reins uses it

* The runtime calls `contain_current_process()` at start, before it starts anything. When it ends, however it
  ends, Windows ends every worker, MCP server and command it started, and everything those started.
* The resident launcher of `reins-tools` (`reins_tools::launch`) creates a nested `KillOnCloseJob`, assigns
  itself, and only then starts its program, so the program is in the job from its first instruction. Ending the
  launcher (`TerminateProcess`, which is what `Child::start_kill` does) closes the job and ends the program's
  whole tree; when the program exits, the launcher exits with its code and the job ends whatever is left.
* Without a launcher, the executor assigns each command to a job of its own right after it starts and closes the
  job when the command ends, is cancelled or times out. A process the command starts in the moment between its
  start and the assignment escapes the job; the launcher has no such window.

## What it does not do

`win32job` 2.1 offers no way to limit a job's committed memory (`JOB_OBJECT_LIMIT_PROCESS_MEMORY`) or CPU time
(`PerProcessUserTimeLimit`), no `TerminateJobObject`, no `IsProcessInJob` and no
`JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION`. Reins therefore enforces no resource limits on Windows: the
runtime refuses `workers.limits` and `tools.limits` there when it loads its settings, naming the member, and
`reins_tools::launch::Limits` reports every member as unenforceable on Windows. A job is ended by closing its
last handle rather than by terminating it.

## Tests

`tests/job.rs` (processes end when the job's handle closes, a raw handle can be assigned, a grandchild started
after the assignment ends with the job, closing one job leaves another's processes running) compiles only for
Windows. `ci/cross-check.sh` builds and links it for `x86_64-pc-windows-gnu` and runs clippy over it; Wine does
not start on the release machine, so the tests run on a Windows host as a release step (`docs/releasing.md`).
The rules that decide which limits Windows can enforce are pure functions in `reins-tools` and are tested on
Linux.

## Licence

Apache-2.0 (`LICENSE`). `win32job` is MIT OR Apache-2.0.
