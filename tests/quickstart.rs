//! The Rust quick start and the code of `coding/README.md`.
//!
//! * `examples/quickstart/main.rs` prints what the root README shows for the Python version, and
//!   repairs the project.
//! * Every Rust block of `coding/README.md` is an excerpt of that example or of a function of this
//!   file, and the tests here run those functions, offline, with scripted models. They cannot be
//!   documentation tests: they use the facade, as a user writes them, and `reins-coding` does not
//!   depend on it. The same holds for `docs/reference/coding.md`.

use std::error::Error;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::{env, fs};

use reins::coding::{require, CodingAgent, Repair, ReviewAgent};
use reins::core::agent::{Agent, AgentConfig, AgentPolicy, Run, Task};
use reins::core::engine::Notification;
use reins::core::model::{ModelProvider, ScriptedProvider};
use reins::core::tool::{ScriptedTool, Tool, ToolOutput};
use reins::protocol::common::{EffectClass, RunStatus, WorkspaceKind};
use reins::protocol::events::Event;
use reins::protocol::host::{ApprovalResponse, ResultResult};
use reins::tools::{DirWorkspaces, VerifiedDiff};
use serde_json::{json, Value};

const FILES: [(&str, &str); 4] = [
    (
        "Cargo.toml",
        "[package]\nname = \"calc\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    ),
    (
        "Cargo.lock",
        "version = 3\n\n[[package]]\nname = \"calc\"\nversion = \"0.1.0\"\n",
    ),
    (".gitignore", "/target\n"),
    (
        "src/lib.rs",
        "pub fn add(a: i32, b: i32) -> i32 {
    a - b
}

#[test]
fn adds() {
    assert_eq!(add(2, 3), 5);
}
",
    ),
];
const PATCH: &str = "--- a/src/lib.rs
+++ b/src/lib.rs
@@ -1,3 +1,3 @@
 pub fn add(a: i32, b: i32) -> i32 {
-    a - b
+    a + b
 }
";
const NOTES: &str = "--- /dev/null
+++ b/NOTES.md
@@ -0,0 +1 @@
+add() adds.
";

// ---------------------------------------------------------------------------------------------
// The code of coding/README.md

async fn choose_the_checks(
    model: Arc<dyn ModelProvider>,
    copies: &Path,
) -> Result<CodingAgent, Box<dyn Error>> {
    use reins::tools::CheckProfile;

    let agent = CodingAgent::builder(model, copies)
        .profile(CheckProfile::new("docs", &["cargo", "doc", "--no-deps"]))
        .detect(true) // keep the checks found in the project, such as cargo.test
        .verify(require(["cargo.test", "docs"]))
        .build()
        .await?;
    Ok(agent)
}

fn choose_the_policy() -> Result<AgentPolicy, Box<dyn Error>> {
    let policy = serde_json::from_value(json!({
        "default": "deny",
        "rules": [
            {"effect": "fs.read", "decision": "allow"},
            {"effect": "exec", "decision": "allow"},
            {"effect": "fs.write", "paths": ["src/**"], "decision": "allow"},
            {"effect": "fs.write", "decision": "defer"},
        ],
    }))?;
    Ok(AgentPolicy::Rules(policy))
}

/// Only compiled: it needs a key and a live model.
#[allow(dead_code)]
mod with_a_live_model {
    use super::*;

    async fn fix_tests(_: &Path, _: Arc<dyn ModelProvider>) -> Result<(), Box<dyn Error>> {
        unimplemented!("the first block of the README has it")
    }

    use reins::models::AnthropicProvider;

    #[tokio::main]
    async fn main() -> Result<(), Box<dyn Error>> {
        let model = AnthropicProvider::new().model("MODEL"); // the key comes from ANTHROPIC_API_KEY
        fix_tests(Path::new("/path/to/project"), Arc::new(model)).await
    }
}

fn choose_the_model() -> Arc<dyn ModelProvider> {
    use reins::models::OpenAiProvider;

    let model = OpenAiProvider::new()
        .base_url("http://127.0.0.1:8000/v1")
        .api_key_env("MY_SERVER_KEY") // leave this out if the server needs no key
        .model("MODEL");
    Arc::new(model)
}

async fn review(
    project: &Path,
    diff: &VerifiedDiff,
    model: Arc<dyn ModelProvider>,
) -> Result<Value, Box<dyn Error>> {
    let state = tempfile::tempdir()?;
    let reviewer = ReviewAgent::builder(model, state.path()).build().await?;
    let task = Task {
        input: json!({"changes": diff.text()}),
        ..Task::new("Review this change.")
    };
    let result = reviewer.start(task, project).await?.result().await?;
    match result.output {
        Some(review) => Ok(review), // {"summary": ..., "findings": [...], "unverified": [...]}
        None => Err(format!("no review: {:?}", result.error).into()),
    }
}

async fn give_the_model_the_rules(
    model: Arc<dyn ModelProvider>,
    copies: &Path,
) -> Result<CodingAgent, Box<dyn Error>> {
    use reins::coding::RepoContext;

    let agent = CodingAgent::builder(model, copies)
        .context(Arc::new(RepoContext::new()))
        .repair(Repair::new().instructions("Never change a public function's signature."))
        .build()
        .await?;
    Ok(agent)
}

fn an_agent_of_your_own(
    model: Arc<dyn ModelProvider>,
    tools: Vec<Arc<dyn Tool>>,
    workspaces: Arc<DirWorkspaces>,
    policy: AgentPolicy,
) -> Result<Agent, Box<dyn Error>> {
    let mut config = AgentConfig {
        models: [("coder".to_owned(), model)].into(),
        tools,
        workspaces: Some(workspaces),
        policy,
        grants: vec![EffectClass::FsRead, EffectClass::FsWrite, EffectClass::Exec],
        ..AgentConfig::default()
    };
    Repair::new()
        .verify(require(["parity"])) // the tool `parity` must report that it passed
        .configure(&mut config)?;
    let agent = Agent::new(config)?;
    Ok(agent)
}

// ---------------------------------------------------------------------------------------------
// The code of docs/reference/coding.md

fn decide_in_code() -> AgentPolicy {
    use reins::core::policy::FnPolicy;
    use reins::protocol::adapter::{PolicyDecision, PolicyQuery};
    use reins::protocol::common::PolicyDecisionKind;

    let policy = FnPolicy(|query: &PolicyQuery| {
        let paths = query.paths.as_deref().unwrap_or_default();
        let writes = query.effects.contains(&EffectClass::FsWrite);
        let decision = if writes && paths.iter().any(|path| path.starts_with("migrations/")) {
            PolicyDecisionKind::Deny
        } else if writes {
            PolicyDecisionKind::Defer
        } else {
            PolicyDecisionKind::Allow
        };
        PolicyDecision {
            decision,
            reason: None,
            deadline_ms: None,
        }
    });
    AgentPolicy::Host(Arc::new(policy))
}

async fn select_the_loop_by_name(model: Arc<dyn ModelProvider>) -> Result<Value, Box<dyn Error>> {
    use reins::coding::register::register_run_aware;
    use reins::core::engine::Engine;
    use reins::protocol::host::StartParams;

    let engine = register_run_aware(Engine::builder())
        .model_provider("my-model", model)
        .build()?;
    let start: StartParams = serde_json::from_value(json!({
        "task": {"input": {"task": "Say hello."}},
        "config": {
            "version": 1,
            "controller": {
                "kind": "builtin",
                "name": "coding.repair",
                "options": {"max_repairs": 1},
            },
            "models": {"coder": {"provider": "my-model"}},
            "budget": {"max_steps": 20},
        },
    }))?;
    let run = engine.start(start).await?.run;
    let result = engine.result(&run, Some(60_000)).await?; // wait up to a minute
    Ok(json!({"status": result.status, "output": result.output}))
}

// ---------------------------------------------------------------------------------------------
// The tests

#[test]
fn the_quick_start_prints_what_the_readme_shows() {
    let output = Command::new(quickstart_binary())
        .env_remove("ANTHROPIC_API_KEY")
        .output()
        .unwrap();
    let stdout = lines(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stdout}{stderr}");

    let (report, source) = stdout
        .split_once("\n\n")
        .expect("the source follows a blank line");
    let readme = read("README.md");
    let shown = blocks(&readme, "text")
        .into_iter()
        .find(|block| block.starts_with("check:"))
        .expect("the root README shows what the example prints");
    assert_eq!(without_times(report), without_times(shown.trim_end()));
    assert!(
        source.contains("a + b") && !source.contains("a - b"),
        "the project was not changed:\n{source}"
    );
}

#[test]
fn the_code_of_the_coding_readme_is_the_code_that_runs() {
    let readme = read("coding/README.md");
    let reference = read("docs/reference/coding.md");
    let example = read("examples/quickstart/main.rs");
    let snippets = read("tests/quickstart.rs");
    let rust = blocks(&readme, "rust");
    assert!(rust.len() >= 7, "only {} Rust blocks", rust.len());
    for block in rust.iter().chain(&blocks(&reference, "rust")) {
        assert!(
            holds(&example, block) || holds(&snippets, block),
            "not in examples/quickstart/main.rs or tests/quickstart.rs:\n{block}"
        );
    }
    // The first block is the whole agent of the example, from its imports to its last line.
    let agent = &example[example.find("use std::error::Error;").unwrap()..];
    let agent = &agent[..agent.find("\nconst CARGO_TOML").unwrap()];
    assert_eq!(rust[0].trim_end(), agent.trim_end());
}

#[tokio::test]
async fn both_required_checks_run() {
    let project = Project::new();
    let agent = choose_the_checks(script(&[patch(PATCH), done()]), &project.state)
        .await
        .unwrap();
    let run = agent.start(task(), &project.path).await.unwrap();
    let result = run.result().await.unwrap();
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    let mut passed: Vec<_> = result
        .evidence
        .iter()
        .filter(|evidence| evidence.passed && evidence.revision == Some(revision(&result)))
        .map(|evidence| evidence.name.as_str())
        .collect();
    passed.sort_unstable();
    assert_eq!(passed, ["cargo.test", "docs"]);
}

#[tokio::test]
async fn the_policy_asks_only_about_writes_outside_src() {
    let project = Project::new();
    let model = script(&[patch(PATCH), patch(NOTES), done()]);
    let agent = CodingAgent::builder(model, &project.state)
        .verify(require(["cargo.test"]))
        .policy(choose_the_policy().unwrap())
        .build()
        .await
        .unwrap();
    let run = agent.start(task(), &project.path).await.unwrap();
    assert_eq!(approve_everything(&run).await, ["NOTES.md"]);
    let result = run.result().await.unwrap();
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
}

#[tokio::test]
async fn a_reviewer_reads_the_applied_change() {
    let project = Project::new();
    let agent = CodingAgent::builder(script(&[patch(PATCH), done()]), &project.state)
        .build()
        .await
        .unwrap();
    let run = agent.start(task(), &project.path).await.unwrap();
    let result = run.result().await.unwrap();
    let diff = agent.diff(&run, &result).await.unwrap();
    diff.apply_to(&project.path).unwrap();

    let finding = json!({
        "path": "src/lib.rs", "line": 2, "severity": "minor",
        "title": "Overflow", "detail": "The sum can overflow.",
    });
    let submission = json!({"summary": "It adds now.", "findings": [finding.clone()]});
    let model = Arc::new(ScriptedProvider::new().respond_value(
        "reviewer",
        reply(
            "",
            &[json!({"id": "r1", "name": "review.submit", "args": submission})],
        ),
    ));
    let review = review(&project.path, &diff, model.clone()).await.unwrap();
    assert_eq!(
        review,
        json!({"summary": "It adds now.", "findings": [finding], "unverified": []})
    );
    let request = serde_json::to_string(&model.calls()[0].args).unwrap();
    assert!(request.contains("+    a + b"), "{request}");
}

#[tokio::test]
async fn the_model_gets_the_rules_and_the_instructions() {
    let project = Project::new();
    fs::write(project.path.join("AGENTS.md"), "Use British spelling.\n").unwrap();
    let model = Arc::new(ScriptedProvider::new().respond_value("coder", done()));
    let agent = give_the_model_the_rules(model.clone(), &project.state)
        .await
        .unwrap();
    let run = agent.start(task(), &project.path).await.unwrap();
    let result = run.result().await.unwrap();
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    let system = model.calls()[0].args["system"].as_str().unwrap().to_owned();
    for part in [
        "Never change a public function's signature.",
        "src/lib.rs (",
        "<project_rules path=\"AGENTS.md\">\nUse British spelling.",
    ] {
        assert!(system.contains(part), "{part:?} is not in:\n{system}");
    }
}

#[tokio::test]
async fn the_loop_works_in_another_agent() {
    let project = Project::new();
    let parity =
        |passed| ToolOutput::new(json!({})).with_evidence("parity".parse().unwrap(), passed, None);
    let tool = ScriptedTool::new("parity", vec![EffectClass::Exec], true)
        .then(parity(false))
        .then(parity(true));
    let policy = serde_json::from_value(json!({"default": "allow"})).unwrap();
    let agent = an_agent_of_your_own(
        script(&[done()]),
        vec![Arc::new(tool)],
        Arc::new(DirWorkspaces::new(&project.state).unwrap()),
        AgentPolicy::Rules(policy),
    )
    .unwrap();
    let task = Task {
        workspace: Some(DirWorkspaces::spec(
            WorkspaceKind::Disposable,
            &project.path,
            vec![EffectClass::FsRead, EffectClass::Exec],
        )),
        ..task()
    };
    let result = agent.start(task).await.unwrap().result().await.unwrap();
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    assert_eq!(result.output.unwrap()["checks"][0]["name"], "parity");
}

#[tokio::test]
async fn a_policy_in_code_decides_each_call() {
    let AgentPolicy::Host(policy) = decide_in_code() else {
        panic!("a policy of the program");
    };
    for (effect, path, decision) in [
        ("fs.write", "migrations/1.sql", "deny"),
        ("fs.write", "src/lib.rs", "defer"),
        ("fs.read", "migrations/1.sql", "allow"),
    ] {
        let query = serde_json::from_value(json!({
            "effect": "eff_1",
            "tool": "workspace.apply_patch",
            "args": {},
            "args_hash": format!("sha256:{}", "0".repeat(64)),
            "effects": [effect],
            "paths": [path],
        }))
        .unwrap();
        let decided = policy.decide(query).await.decision;
        assert_eq!(decided.to_string(), decision, "{effect} {path}");
    }
}

#[tokio::test]
async fn an_engine_offers_the_loop_by_name() {
    let result = select_the_loop_by_name(script(&[done()])).await.unwrap();
    let output = json!({"summary": "Done.", "checks": [], "attempts": 1});
    assert_eq!(result, json!({"status": "completed", "output": output}));
}

#[test]
fn another_model_needs_no_key_to_be_configured() {
    choose_the_model();
}

// ---------------------------------------------------------------------------------------------
// Helpers

/// The broken crate of the quick start and a directory for the agent's state.
struct Project {
    _directory: tempfile::TempDir,
    path: PathBuf,
    state: PathBuf,
}

impl Project {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("calc");
        fs::create_dir_all(path.join("src")).unwrap();
        for (name, text) in FILES {
            fs::write(path.join(name), text).unwrap();
        }
        Self {
            path,
            state: directory.path().join("state"),
            _directory: directory,
        }
    }
}

fn task() -> Task {
    Task::new("Make the tests pass.")
}

fn reply(text: &str, tool_calls: &[Value]) -> Value {
    json!({
        "text": text,
        "tool_calls": tool_calls,
        "stop": if tool_calls.is_empty() { "end" } else { "tool_calls" },
        "usage": {"input_tokens": 0, "output_tokens": 0},
    })
}

fn patch(patch: &str) -> Value {
    let args = json!({"patch": patch});
    reply(
        "",
        &[json!({"id": "p1", "name": "workspace.apply_patch", "args": args})],
    )
}

fn done() -> Value {
    reply("Done.", &[])
}

/// A model that gives the role `coder` these replies, in order.
fn script(replies: &[Value]) -> Arc<dyn ModelProvider> {
    let model = ScriptedProvider::new();
    Arc::new(replies.iter().fold(model, |model, reply| {
        model.respond_value("coder", reply.clone())
    }))
}

/// Approve every request of a run until it ends; the paths they were about.
async fn approve_everything(run: &Run) -> Vec<String> {
    let mut asked = Vec::new();
    let mut events = run.subscribe().await.unwrap();
    while let Some(Notification::Event(event)) = events.next().await {
        if let Some(Event::ApprovalRequested(event)) = event.into_known() {
            asked.extend(event.paths.unwrap_or_default());
            let answer = ApprovalResponse::allow();
            run.resolve(&event.id, answer.into()).await.unwrap();
        }
    }
    asked
}

fn revision(result: &ResultResult) -> reins::protocol::ident::RevisionId {
    result.diffs[0].revision.clone()
}

/// The program of `examples/quickstart/main.rs`. `cargo test` builds it into `<target>/<profile>/examples`, and
/// this test somewhere below `<target>/<profile>`. `cargo test --test quickstart` builds no examples; then, or
/// when the example is newer than the program, cargo builds it here.
fn quickstart_binary() -> PathBuf {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let test = env::current_exe().unwrap();
    let name = format!("quickstart{}", env::consts::EXE_SUFFIX);
    let modified = |path: &Path| fs::metadata(path).and_then(|file| file.modified()).ok();
    let source = modified(&root.join("examples/quickstart/main.rs"));
    let built = || {
        test.ancestors()
            .map(|directory| directory.join("examples").join(&name))
            .find(|program| modified(program) >= source)
    };
    built().unwrap_or_else(|| {
        let profile = if cfg!(debug_assertions) {
            "dev"
        } else {
            "release"
        };
        let status = Command::new(env!("CARGO"))
            .args([
                "build",
                "--quiet",
                "--example",
                "quickstart",
                "--profile",
                profile,
            ])
            .current_dir(root)
            .status()
            .unwrap();
        assert!(status.success(), "the example does not build");
        built().expect("the example is in the target directory of this test")
    })
}

fn read(path: &str) -> String {
    lines(&fs::read(Path::new(env!("CARGO_MANIFEST_DIR")).join(path)).unwrap())
}

/// Text with the line ends of Unix.
fn lines(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).replace("\r\n", "\n")
}

/// The content of the fenced blocks of a page in one language.
fn blocks(page: &str, language: &str) -> Vec<String> {
    let mut blocks = Vec::new();
    let mut lines = page.lines();
    while let Some(line) = lines.next() {
        if let Some(info) = line.strip_prefix("```") {
            let body: String = lines
                .by_ref()
                .take_while(|line| *line != "```")
                .flat_map(|line| [line, "\n"])
                .collect();
            if info.split(',').next() == Some(language) {
                blocks.push(body);
            }
        }
    }
    blocks
}

/// Whether the lines of `block` are in `source` as they are, indented by any amount.
fn holds(source: &str, block: &str) -> bool {
    let source: Vec<&str> = source.lines().collect();
    let block: Vec<&str> = block.lines().collect();
    source.windows(block.len()).any(|lines| {
        let indentation = lines[0].len() - lines[0].trim_start().len();
        lines.iter().zip(&block).all(|(line, wanted)| {
            line.get(indentation..).unwrap_or_default() == *wanted
                && line.chars().take(indentation).all(|space| space == ' ')
        })
    })
}

/// `text` with every time (`in 0.2 s`) written as `in _ s`.
fn without_times(text: &str) -> String {
    let mut parts = text.split(" in ");
    let mut result = parts.next().unwrap_or_default().to_owned();
    for part in parts {
        let rest = part.trim_start_matches(|c: char| c.is_ascii_digit() || c == '.');
        result.push_str(" in ");
        result.push_str(if rest.len() < part.len() { "_" } else { "" });
        result.push_str(rest);
    }
    result
}
