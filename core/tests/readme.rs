//! The examples of `README.md` do what it says. Every Rust block of the page is an excerpt of
//! `examples/pull_request.rs` or of this file, and the tests here run that code. That each block
//! also compiles on its own is checked as a documentation test (`src/lib.rs`).

use std::process::Command;
use std::sync::Arc;

use reins_core::agent::{Agent, AgentConfig, AgentPolicy, Task};
use reins_core::controller::Controller;
use reins_core::model::{ScriptedProvider, ScriptedResponse};
use reins_core::store::MemoryStore;
use reins_core::tool::{ScriptedTool, ToolOutput};
use reins_protocol::common::{PolicyDecisionKind, RunStatus};
use reins_protocol::config::StaticPolicy;
use reins_protocol::host::ResultResult;
use serde_json::{json, Value};

const README: &str = include_str!("../README.md");

#[path = "../examples/pull_request.rs"]
mod example;

mod straight_line {
    use reins_core::script::{self, ScriptContext, ScriptController};
    use serde_json::{json, Value};

    /// Ask the model for a patch and try it. If it fails, say why and ask again.
    pub fn fix() -> ScriptController {
        script::controller(|ctx: ScriptContext| async move {
            let mut failure = Value::Null;
            for _ in 0..3 {
                let request = json!({"task": ctx.task()["task"], "failure": failure});
                let patch = ctx.model("coder", request).await?;
                let tried = ctx.tool("try_patch", patch).await?.value;
                if tried["passed"] == true {
                    return ctx.success(tried);
                }
                failure = tried["failure"].clone();
            }
            ctx.blocked("no patch passed", failure)
        })
    }
}

mod decisions {
    use async_trait::async_trait;
    use reins_core::controller::{Controller, DecideCall, Decision};
    use reins_protocol::controller::ControllerEvent;
    use reins_protocol::{ErrorCode, ErrorObject};
    use serde_json::{from_value, json, Value};

    /// The same loop, one decision at a time.
    pub struct Fix;

    #[async_trait]
    impl Controller for Fix {
        async fn decide(&self, call: DecideCall) -> Result<Decision, ErrorObject> {
            let internal = |message: String| ErrorObject::new(ErrorCode::Internal, message);
            let mut state = call.state; // what the last decision kept: empty at first
            let tries = state.get("tries").and_then(Value::as_u64).unwrap_or(0);
            let ask = |failure: &Value| {
                let request = json!({"task": call.input["task"], "failure": failure});
                json!({"type": "model", "name": "coder", "args": request})
            };
            let action = match call.event {
                ControllerEvent::Start => ask(&Value::Null),
                ControllerEvent::Model { result, .. } => {
                    state.insert("tries".to_owned(), json!(tries + 1));
                    json!({"type": "tool", "name": "try_patch", "args": result?})
                }
                ControllerEvent::Tool { result, .. } => match result?.value {
                    tried if tried["passed"] == true => json!({"type": "finish", "output": tried}),
                    tried if tries < 3 => ask(&tried["failure"]),
                    _ => {
                        json!({"type": "fail", "error": {"code": "blocked", "message": "no patch passed"}})
                    }
                },
                _ => return Err(internal("unexpected event".to_owned())),
            };
            let action = from_value(action).map_err(|error| internal(error.to_string()))?;
            Ok(Decision::new(state, action))
        }
    }
}

mod restart {
    use reins_core::agent::Agent;
    use reins_core::error::Result;

    /// Call this when your program starts.
    pub async fn continue_runs(agent: &Agent) -> Result<()> {
        for run in agent.engine().recover_all().await? {
            println!("continuing {run}");
        }
        Ok(())
    }
}

mod split {
    use reins_core::script::{self, ScriptContext, ScriptController};
    use serde_json::{from_value, json};

    /// Review two files at the same time, each in a child run.
    pub fn review() -> ScriptController {
        script::controller(|ctx: ScriptContext| async move {
            if ctx.task()["file"].is_string() {
                // A child: its task is the `input` below.
                let notes = ctx.model("reviewer", ctx.task().clone()).await?;
                return ctx.success(notes);
            }
            let children = from_value(json!([
                {"key": "lexer", "input": {"file": "src/lexer.rs"}},
                {"key": "parser", "input": {"file": "src/parser.rs"}}
            ]));
            ctx.spawn(children.expect("a list of children")).await?;
            let ended = ctx.join(None).await?; // waits for both
            let notes: Vec<_> = ended.iter().map(|child| &child.output).collect();
            ctx.success(json!(notes))
        })
    }
}

/// The blocks of the README fenced as `language`, without their indentation.
fn blocks(language: &str) -> Vec<String> {
    let mut found = Vec::new();
    let mut block: Option<Vec<&str>> = None;
    for line in README.lines() {
        match &mut block {
            None if line == format!("```{language}") => block = Some(Vec::new()),
            None => {}
            Some(lines) if line == "```" => {
                found.push(flat(&lines.join("\n")));
                block = None;
            }
            Some(lines) => lines.push(line),
        }
    }
    assert!(block.is_none(), "a block of the README does not end");
    found
}

/// `text` without the indentation of its lines (and without `\r`, which a checkout may add).
fn flat(text: &str) -> String {
    text.lines()
        .map(str::trim_start)
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn every_rust_block_is_code_that_the_tests_run() {
    let example = flat(include_str!("../examples/pull_request.rs"));
    // The modules make their items public, which a snippet for a reader does not need.
    let here = flat(include_str!("readme.rs")).replace("\npub ", "\n");
    let blocks = blocks("rust");
    assert!(blocks.len() > 4, "only {} blocks", blocks.len());
    assert!(
        example.contains(&blocks[0]),
        "the first block is not the example"
    );
    for block in &blocks[1..] {
        assert!(here.contains(block), "not in this file:\n{block}");
    }
}

#[test]
fn the_example_prints_what_the_readme_says() {
    let run = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "--nocapture"])
        .arg("example::prints_what_the_readme_says")
        .output()
        .unwrap();
    let printed = String::from_utf8(run.stdout).unwrap();
    assert!(run.status.success(), "{printed}");
    let expected = &blocks("text")[0];
    assert!(
        flat(&printed).contains(expected),
        "the README says:\n{expected}\nand the example prints:\n{printed}"
    );
}

fn allow() -> AgentPolicy {
    AgentPolicy::Rules(StaticPolicy {
        default: PolicyDecisionKind::Allow,
        rules: None,
    })
}

async fn finished(agent: &Agent, task: Task) -> ResultResult {
    let run = agent.start(task).await.unwrap();
    let result = run.result().await.unwrap();
    assert!(result.status.is_final(), "{result:?}");
    result
}

/// A loop that asks `coder` for patches and tries them: three patches, of which `passing` (from
/// 1) is the first that passes.
async fn repair(controller: Arc<dyn Controller>, passing: usize) -> (ResultResult, Vec<Value>) {
    let mut coder = ScriptedProvider::new();
    let mut try_patch = ScriptedTool::new("try_patch", vec![], true);
    for attempt in 1..=3 {
        coder = coder.respond_value("coder", json!({"patch": attempt}));
        let tried = json!({"passed": attempt == passing, "failure": format!("test {attempt}")});
        try_patch = try_patch.when(json!({"patch": attempt}), ToolOutput::new(tried));
    }
    let coder = Arc::new(coder);
    let agent = Agent::new(AgentConfig {
        controller,
        models: [("coder".to_owned(), coder.clone() as _)].into(),
        tools: vec![Arc::new(try_patch)],
        policy: allow(),
        ..AgentConfig::default()
    })
    .unwrap();
    let result = finished(&agent, Task::new("Accept empty files.")).await;
    let asked = coder.calls().iter().map(|call| json!(call.args)).collect();
    (result, asked)
}

#[tokio::test]
async fn both_loops_repair_what_fails() {
    let loops: [fn() -> Arc<dyn Controller>; 2] = [
        || Arc::new(straight_line::fix()),
        || Arc::new(decisions::Fix),
    ];
    for controller in loops {
        let (result, asked) = repair(controller(), 2).await;
        assert_eq!(result.status, RunStatus::Completed, "{result:?}");
        assert_eq!(result.output.unwrap()["passed"], true);
        assert_eq!(
            asked,
            [
                json!({"task": "Accept empty files.", "failure": null}),
                json!({"task": "Accept empty files.", "failure": "test 1"}),
            ]
        );

        let (result, asked) = repair(controller(), 4).await;
        assert_eq!(result.status, RunStatus::Failed, "{result:?}");
        assert_eq!(result.error.unwrap().message, "no patch passed");
        assert_eq!(asked.len(), 3);
    }
}

#[tokio::test]
async fn another_agent_with_the_same_store_continues_a_run() {
    let store = MemoryStore::new();
    let agent = |model: ScriptedProvider| {
        Agent::new(AgentConfig {
            controller: Arc::new(straight_line::fix()),
            models: [("coder".to_owned(), Arc::new(model) as _)].into(),
            tools: vec![Arc::new(
                ScriptedTool::new("try_patch", vec![], true)
                    .then(ToolOutput::new(json!({"passed": true}))),
            )],
            policy: allow(),
            store: Some(Arc::new(store.clone())),
            ..AgentConfig::default()
        })
        .unwrap()
    };
    let first = agent(ScriptedProvider::always(ScriptedResponse::hang(vec![])));
    let run = first.start(Task::new("Accept empty files.")).await.unwrap();
    first.shutdown().await;

    let second = agent(ScriptedProvider::new().respond_value("coder", json!({"patch": 1})));
    restart::continue_runs(&second).await.unwrap();
    let result = second.run(run.id().clone()).result().await.unwrap();
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
}

#[tokio::test]
async fn a_run_splits_its_work() {
    let notes = json!({"notes": "fine"});
    let agent = Agent::new(AgentConfig {
        controller: Arc::new(split::review()),
        models: [(
            "reviewer".to_owned(),
            Arc::new(ScriptedProvider::always(ScriptedResponse::value(
                notes.clone(),
            ))) as _,
        )]
        .into(),
        ..AgentConfig::default()
    })
    .unwrap();
    let result = finished(&agent, Task::new("Review the crate.")).await;
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    assert_eq!(result.output, Some(json!([notes, notes])));
}
