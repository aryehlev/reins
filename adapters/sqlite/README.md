# reins-sqlite

Keeps the runs of a Reins agent in one SQLite file, so that they survive the process. A *run* is one task that an agent
works on: when its process ends or crashes, another one on the same machine continues it from the last finished step.

## Install

Nothing is published to crates.io yet, so install from the repository. You need Rust 1.89+ and a C compiler: SQLite is
built into the crate.

```sh
cargo add reins-sqlite reins-core reins-protocol --git https://github.com/aryehlev/reins
cargo add tokio --features macros,rt-multi-thread
cargo add serde_json
```

With the `reins` crate, turn on its feature `sqlite`; this crate is then the module `reins::sqlite`.

## A run that survives its process

This agent asks a question and ends. When you start the program again, it finds the run and answers it.

```rust,no_run
use std::error::Error;
use std::sync::Arc;

use reins_core::agent::{Agent, AgentConfig, Task};
use reins_core::script::{self, ScriptContext};
use reins_core::store::Store;
use reins_protocol::host::InputResponse;
use reins_sqlite::SqliteStore;
use serde_json::json;

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let store = Arc::new(SqliteStore::open("runs.db").await?); // created when it is missing

    // What a run does: ask a question, then finish with the answer.
    let controller = script::controller(|ctx: ScriptContext| async move {
        let version = ctx.input("Which version do we release?").await?;
        ctx.success(version)
    });
    let agent = Agent::new(AgentConfig {
        controller: Arc::new(controller),
        store: Some(store.clone()),
        ..AgentConfig::default()
    })?;

    match store.active_runs().await?.pop() {
        // The first process.
        None => {
            let run = agent.start(Task::new("Release the project.")).await?;
            println!("started:  {}", run.result().await?.status);
        }
        // The second process: the run waits where the first one left it.
        Some(id) => {
            let run = agent.run(id);
            let question = run.pending().await?.remove(0);
            let answer = InputResponse::new(json!("2.0"));
            run.resolve(question.id(), answer.into()).await?;
            let result = run.result().await?;
            println!("answered: {} {}", result.status, json!(result.output));
        }
    }
    Ok(())
}
```

The program is in this repository. Run it twice; it keeps its file in the current directory.

```sh
cargo run -p reins-sqlite --example two_processes
cargo run -p reins-sqlite --example two_processes
rm -r runs.db*
```

```text
started:  awaiting_input
answered: completed "2.0"
```

To continue runs that a crash interrupted, call `agent.engine().recover_all()` when your program starts. A coding agent
also needs the same state directory each time: its copies of the project are there, not in the SQLite file.

## Turn it on in the runtime

From another language, give `reins-runtime` the file and a fixed state directory. The file's directory must exist.

```sh
reins-runtime --store sqlite:/var/lib/reins/runs.db --state-dir /var/lib/reins/state --recover
```

In a settings file these are `store`, `state_dir` and `recover` ([runtime settings](../../docs/reference/runtime.md)).

## Share the file between processes

Several processes may open the file at once. Each active run belongs to one of them, and when that process ends,
another one can take the run over at once.

- **One machine only.** To serve several machines, run one runtime next to the file and connect to it over HTTP.
- **Local disks only.** Network and FUSE file systems are refused, also `/mnt/c` in WSL 2: SQLite is unsafe there.
- **Update all processes together.** A newer release may change the layout; older ones then refuse the file.

## Choose speed or safety

By default each step is on disk before the run goes on: it survives a power cut. `Durability::Normal` is faster, but a
power cut can lose the last steps. Tools that ran in them can then run a second time.

```rust
use reins_protocol::ErrorObject;
use reins_sqlite::{Durability, SqliteOptions, SqliteStore};

pub async fn open_fast(path: &str) -> Result<SqliteStore, ErrorObject> {
    let options = SqliteOptions::default().with_durability(Durability::Normal);
    SqliteStore::open_with(path, options).await
}
```

## Keep the file small

Nothing is deleted unless you ask for it. The runtime does it with the settings `retention.runs_after_ms` and
`retention.workspaces_after_ms`. In Rust:

```rust
use reins_core::store::{Store, StoreError};
use reins_sqlite::SqliteStore;

/// Delete the runs that ended before `time` (milliseconds since 1970).
pub async fn delete_old_runs(store: &SqliteStore, time: u64) -> Result<(), StoreError> {
    loop {
        let old = store.final_runs(time, None, 100).await?.runs;
        if old.is_empty() {
            break;
        }
        for run in old {
            store.delete_run(&run).await?;
        }
    }
    store.reclaim(u32::MAX).await?; // give the free space back to the file system
    Ok(())
}
```

## Good to know

- The file holds prompts, tool output and patches in plain text. Protect it like the project itself.
- To back it up while it is open, use SQLite's backup command. A plain copy of `runs.db` misses the latest changes.

## More

- [Reference](../../docs/reference/sqlite.md): every option, error and limit, the tables of the file, durability
- The [engine](../../core/README.md), and the [coding agent](../../coding/README.md), whose builder has `.store(..)`
- Tests: `cargo test -p reins-sqlite`
