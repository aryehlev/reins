# reins-tools

Tools for coding agents in Rust: working copies of a project, file and git tools, commands, checks, and diffs that are
verified before they touch your files. They plug into the engine, [`reins-core`](../../core/README.md). For a ready-made
agent that uses them, see [`reins-coding`](../../coding/README.md).

## Install

Nothing is on crates.io yet. You need Rust 1.89 or newer.

```sh
cargo add reins-tools reins-core reins-protocol --git https://github.com/aryehlev/reins
cargo add serde_json
cargo add tokio --features macros,rt-multi-thread
```

The `reins` crate contains this one as `reins::tools`.

## Try a change in a copy

This program creates a crate whose `add()` subtracts. It fixes a copy, runs the tests there, and changes the original
only when they pass.

```rust
use std::{env, error::Error, fs, process, time::Duration};

use reins_core::call::CancelToken;
use reins_core::workspace::{OpenWorkspace, Workspace};
use reins_protocol::common::WorkspaceKind;
use reins_protocol::ident::{RunId, WorkspaceId};
use reins_tools::{Command, DirWorkspaces, Executor, VerifiedDiff};

const MANIFEST: &str = r#"
[package]
name = "calc"
version = "0.1.0"
edition = "2021"
"#;
const BROKEN: &str = "\
pub fn add(a: i32, b: i32) -> i32 { a - b }

#[test]
fn adds() { assert_eq!(add(2, 3), 5); }
";

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let dir = env::temp_dir().join(format!("reins-tools-{}", process::id()));
    let project = dir.join("calc");
    fs::create_dir_all(project.join("src"))?;
    fs::write(project.join("Cargo.toml"), MANIFEST)?;
    fs::write(project.join("src/lib.rs"), BROKEN)?;
    fs::write(project.join(".gitignore"), "/target\nCargo.lock\n")?;

    // The directory in which the copies live.
    let workspaces = DirWorkspaces::new(dir.join("state"))?;
    let run = RunId::new("run_1")?;
    let spec = DirWorkspaces::spec(WorkspaceKind::Disposable, &project, vec![]);
    let open = OpenWorkspace::new(run.clone(), WorkspaceId::new("ws_1")?, spec);
    let copy = workspaces.open_dir(open).await?;

    let fixed = BROKEN.replace("a - b", "a + b");
    copy.write("src/lib.rs", Some(fixed.into_bytes())).await?;

    let command = Command::new(vec!["cargo".into(), "test".into()], copy.path())
        .timeout(Duration::from_secs(300));
    let output = Executor::new()
        .run(command, &CancelToken::new())
        .await
        .map_err(|error| error.into_error())?;
    println!("tests passed: {}", output.success());

    if output.success() {
        let diff = copy.diff(&copy.base_revision()).await?;
        // Writes nothing if a file it changes is no longer what the diff was made from.
        VerifiedDiff::parse(&diff.text)?.apply_to(&project)?;
    }
    println!("{}", fs::read_to_string(project.join("src/lib.rs"))?);

    workspaces.remove_run(&run)?; // deletes the copy
    fs::remove_dir_all(dir)?;
    Ok(())
}
```

It prints `tests passed: true`, then the fixed file.

## Choose a workspace

A *workspace* is the directory in which a run works. A *run* is one task given to an agent.

| Kind | Where the work happens | Your project |
|---|---|---|
| `Disposable` | A copy, with the git history | Unchanged until you apply the diff |
| `Local` | The project itself | Every write changes it at once |
| fork | A copy of another workspace, to try an idea | Unchanged |

A copy stays on disk until you call `remove_run`. Ignored files, such as `target/`, are not copied.

## Give the tools to an agent

Here the engine calls the tools, and the run can complete only if `cargo.test` passed. The *controller* is the loop that
decides the next step.

```rust,no_run
use std::path::{self, Path};
use std::{env, error::Error, fs, sync::Arc};

use reins_core::agent::{Agent, AgentConfig, AgentPolicy, Task};
use reins_core::script::{self, ScriptContext};
use reins_protocol::common::{EffectClass, RunStatus, WorkspaceKind};
use reins_tools::{fetch, DirWorkspaces, Executor, Toolbox};
use serde_json::{from_value, json};

/// Applies `patch` to a copy of `project`, and to `project` itself only if `cargo test` passes
/// in the copy. The copy lives in the directory `state`.
pub async fn apply_if_tests_pass(
    project: &Path,
    patch: &str,
    state: &Path,
) -> Result<bool, Box<dyn Error>> {
    let executor = Arc::new(Executor::new());
    let workspaces = Arc::new(DirWorkspaces::new(state)?);
    let grants = vec![EffectClass::FsRead, EffectClass::FsWrite, EffectClass::Exec];
    let agent = Agent::new(AgentConfig {
        // The loop. A real agent asks a model what to do; this one only applies the patch.
        controller: Arc::new(script::controller(|ctx: ScriptContext| async move {
            let patch = json!({"patch": ctx.task()["patch"]});
            ctx.tool("workspace.apply_patch", patch).await?;
            ctx.tool("check", json!({"name": "cargo.test"})).await?;
            ctx.success(json!("applied"))
        })),
        tools: Toolbox::new(executor.clone()).tools(),
        verify: vec!["cargo.test".to_owned()], // the run cannot complete unless this passed
        grants: grants.clone(),
        policy: AgentPolicy::Rules(from_value(json!({"default": "allow"}))?),
        isolation: executor.available().await,
        workspaces: Some(workspaces.clone()),
        ..AgentConfig::default()
    })?;

    let mut task = Task::new("Apply the patch.");
    task.input = json!({"patch": patch});
    task.workspace = Some(DirWorkspaces::spec(
        WorkspaceKind::Disposable,
        project,
        grants,
    ));
    let run = agent.start(task).await?;
    let result = run.result().await?;
    let passed = result.status == RunStatus::Completed;
    if passed {
        let diff = fetch(agent.engine(), run.id(), &result.diffs[0]).await?;
        diff.apply_to(project)?; // only now does the project change
    } else {
        println!("{}: {:?}", result.status, result.error);
    }
    agent.shutdown().await;
    workspaces.remove_run(run.id())?; // deletes the copy
    Ok(passed)
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<String> = env::args().collect();
    let [_, project, patch] = args.as_slice() else {
        return Err("usage: patch_gate PROJECT PATCH_FILE".into());
    };
    let project = path::absolute(project)?;
    let patch = fs::read_to_string(patch)?;
    let state = env::temp_dir().join("patch-gate");
    let applied = apply_if_tests_pass(&project, &patch, &state).await?;
    println!("applied: {applied}");
    Ok(())
}
```

To try it on a crate of yours: `cargo run -p reins-tools --example patch_gate -- PROJECT PATCH_FILE`. The crate needs a
`Cargo.lock`: `cargo test` creates a missing one, and a check that changes a file which is not ignored does not count.

## Tools

An *effect* is what a tool can do. To call a tool, a run needs all its effects in its `grants`.

| Tool | What it does | Effects |
|---|---|---|
| `workspace.read`, `.list`, `.search`, `.diff` | Read, list and search files, show what changed | `fs.read` |
| `workspace.write`, `.apply_patch` | Write or delete a file, apply a unified diff | `fs.write` |
| `workspace.fork` | Copy the workspace | `fs.read` |
| `workspace.discard` | Delete a fork | `fs.write` |
| `git.status`, `.diff`, `.log`, `.show` | Read the repository through `git` | `fs.read`, `exec` |
| `check` | Run a named check | `fs.read`, `exec` |
| `check.list` | List the checks | `fs.read` |
| `exec.run` | Run a command you allowed | `fs.read`, `fs.write`, `exec` |

`Toolbox::tools()` returns them all, but `exec.run` only if you gave it rules. `fs_read_tools()` returns the first row.

## Define checks and allow commands

Checks for Cargo, Go, Python and npm projects are [detected](../../docs/reference/tools.md#checks), with names such as
`cargo.test`. Add your own, and list the commands that `exec.run` accepts:

```rust
use std::sync::Arc;

use reins_protocol::ErrorObject;
use reins_tools::{CheckProfile, CheckTool, Counts, ExecRule, Executor, Toolbox};

fn toolbox(executor: Arc<Executor>) -> Result<Toolbox, ErrorObject> {
    let unit = CheckProfile::new("unit", &["python3", "-m", "unittest", "-q"])
        .counts(Counts::Unittest) // reads the number of tests from the output
        .timeout_ms(120_000);
    Ok(Toolbox::new(executor.clone())
        .checks(CheckTool::new(executor).profile(unit)?)
        .exec_rules(vec![
            ExecRule::exact(&["cargo", "tree"]),
            ExecRule::prefix(&["cargo", "doc"]), // any further arguments
        ]))
}
```

A command is a list of arguments, never a shell line.

## Know what a command can do

**By default, commands are not isolated.** Checks, git and `exec.run` start programs as your user, and a check runs code
the model wrote. That code can use the network, and it can read and change every file you can: your keys, and also the
original of a disposable copy. All you get is:

- An environment of `PATH`, `HOME` and a few others, without variables whose names look like credentials.
- No standard input, a time limit and an output limit.
- Its process group is killed when it exits or runs out of time, but not when your own program is killed.

On Linux you can require the sandbox. It needs a *launcher*: a program that calls `launch::dispatch()` first in `main`,
and that starts each command. Here the program is its own launcher.

```rust
use std::{env, error::Error, sync::Arc};

use reins_protocol::common::IsolationLevel;
use reins_tools::{launch, CheckTool, ExecConfig, ExecRule, ExecTool, Executor, Toolbox};

fn main() -> Result<(), Box<dyn Error>> {
    launch::dispatch(); // before anything else
    run()
}

#[tokio::main]
async fn run() -> Result<(), Box<dyn Error>> {
    let executor = Arc::new(Executor::with_config(ExecConfig {
        launcher: Some(env::current_exe()?),
        ..ExecConfig::default()
    })?);
    if let Some(problem) = executor.sandbox_problem().await {
        println!("no sandbox on this machine: {problem}");
        return Ok(());
    }
    let checks = CheckTool::new(executor.clone()).isolation(IsolationLevel::Sandbox);
    let rules = vec![ExecRule::prefix(&["make"])];
    let exec = ExecTool::new(executor.clone(), rules).isolation(IsolationLevel::Sandbox);
    let mut tools = Toolbox::new(executor.clone()).checks(checks).tools();
    tools.push(Arc::new(exec));
    // Give `tools` to `AgentConfig::tools`, and this to `AgentConfig::isolation`.
    println!(
        "{} tools, isolation: {:?}",
        tools.len(),
        executor.available().await
    );
    Ok(())
}
```

A sandboxed command has no network, writes only to the workspace and to private temporary directories, and cannot see
your home directory or `/run`. What remains:

- **It can still read every other file you can read**, and it shares your kernel.
- It has no memory or CPU limit unless you set `ExecConfig::limits`.
- It cannot run programs from your home directory, such as `~/.cargo/bin/cargo`.
- The `git.*` tools never use it.

For code you do not trust, run your whole program in a container or a virtual machine.

## Apply a diff

`VerifiedDiff::apply_to` fails with `stale_revision`, and writes nothing, unless each file is still what the diff was
made from. `check` only compares the files, and `revert_from` undoes the diff. Files are replaced one by one, so a
crash or a full disk can leave it partly applied.

The diff holds every changed file that is not ignored, also those a command created, such as `Cargo.lock`.

## Platforms

| | Linux | macOS | Windows |
|---|---|---|---|
| Workspaces, tools, checks, diffs | yes | yes | yes, but no new symbolic links |
| Sandbox | yes, with user namespaces | no | no |
| Limits, with a launcher | all | all but memory | none |

On Windows the detected npm checks do not run, because `npm` is a batch file. Define your own.

## More

- [Reference](../../docs/reference/tools.md): options, limits and errors
- [Runtime](../../docs/reference/runtime.md#isolation-and-limits): isolation when you use Reins from another language
- Tests: `cargo test -p reins-tools`, with `git`, `python3` and Go installed
