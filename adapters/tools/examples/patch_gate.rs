//! The second example of `README.md`: an agent that applies a patch to a copy of a Rust
//! project, and to the project itself only when the tests pass there. `tests/readme.rs` runs it
//! and checks that the README shows this code.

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
