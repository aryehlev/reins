# reins-sys

Safe Rust functions for Windows job objects. A job is a group of processes that Windows ends together: put your program
in one, and everything it starts ends with it. On other platforms this crate is empty.

Reins uses it to leave no commands, workers or MCP servers behind on Windows. The standard library has no such
function, and Reins allows no `unsafe` code of its own, so this wraps [`win32job`](https://crates.io/crates/win32job)
2.1 (MIT OR Apache-2.0).

```sh
cargo add --target 'cfg(windows)' reins-sys --git https://github.com/aryehlev/reins
```

```rust
fn main() -> std::io::Result<()> {
    #[cfg(windows)]
    {
        use reins_sys::job::KillOnCloseJob;
        use std::process::Command;

        let mut ping = Command::new("ping").args(["-t", "127.0.0.1"]).spawn()?;
        let job = KillOnCloseJob::new()?;
        job.assign(&ping)?;
        job.close(); // Windows ends the process and everything it has started since
        ping.wait()?; // so this does not wait for ever
    }
    Ok(())
}
```

| In `reins_sys::job` | What it does |
|---|---|
| `contain_current_process()` | Every process you start from now on ends with yours, however yours ends. |
| `KillOnCloseJob::new()` | A job with one handle, which child processes do not inherit. |
| `assign_current()`, `assign(&child)`, `assign_raw_handle(handle)` | Put a process in the job. |
| `close()`, or dropping the job | Ends every process in it, yours too if you put it there. |
| `keep_until_exit()` | Leaves the job open until your process ends. |

## Limits

- What a child starts before you assign it is not in the job. To avoid that, call `contain_current_process()` first.
- It cannot limit memory or CPU time, because `win32job` cannot. The Reins runtime therefore refuses such limits on
  Windows.
- A job inside another job needs Windows 8 or newer.

The tests, `cargo test -p reins-sys`, run on Windows only. `ci/cross-check.sh` builds them on Linux.
