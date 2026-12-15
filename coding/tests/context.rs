//! `RepoContext`: the repository map and the rules files, appended to the system prompt of
//! canonical chat requests.

mod support;

use std::collections::HashMap;
use std::sync::Arc;

use reins_coding::context::DATA_NOTICE;
use reins_coding::{CodingAgent, RepoContext};
use reins_core::agent::Task;
use reins_core::context::{ContextBuilder, ContextRequest};
use reins_core::workspace::{MemoryWorkspace, Workspace};
use reins_protocol::common::{EffectClass, RunStatus};
use reins_protocol::ident::Id;
use reins_protocol::schema::Definition;
use reins_protocol::Name;
use serde_json::{json, Map, Value};
use support::*;

fn workspace(files: &[(&str, &str)]) -> Arc<dyn Workspace> {
    MemoryWorkspace::new(Id::new("ws_1").unwrap(), files, vec![EffectClass::FsRead])
}

fn chat() -> Map<String, Value> {
    match json!({
        "system": "You are a coder.",
        "messages": [{"role": "user", "content": "Fix it."}],
        "max_tokens": 100
    }) {
        Value::Object(args) => args,
        _ => unreachable!(),
    }
}

fn request(
    args: Map<String, Value>,
    workspace: Option<Arc<dyn Workspace>>,
    max_bytes: Option<u64>,
    options: Option<Value>,
) -> ContextRequest {
    ContextRequest {
        run: Id::new("run_1").unwrap(),
        effect: Id::new("run_1/3").unwrap(),
        role: Name::new("coder").unwrap(),
        args,
        workspace,
        workspaces: HashMap::new(),
        max_tokens: None,
        max_bytes,
        options: options.map(|value| match value {
            Value::Object(members) => members,
            _ => unreachable!(),
        }),
    }
}

const FILES: &[(&str, &str)] = &[
    ("src/calc.py", "def add(a, b):\n    return a - b\n"),
    ("AGENTS.md", "Run the tests with python3 -m unittest.\n"),
    (".reins/rules.md", "Never edit generated files.\n"),
    ("README.md", "A calculator.\n"),
];

#[tokio::test]
async fn the_map_and_the_rules_are_appended_to_the_system_prompt() {
    let assembled = RepoContext::new()
        .assemble(request(chat(), Some(workspace(FILES)), None, None))
        .await
        .unwrap();
    Definition::CHAT_REQUEST
        .validate(&Value::Object(assembled.args.clone()))
        .unwrap();
    let system = assembled.args["system"].as_str().unwrap();
    let expected = format!(
        "You are a coder.\n\n<repository_context>\n{DATA_NOTICE}\n\
         <repository_map entries=\"4\" total=\"4\">\n\
         .reins/rules.md (28 bytes)\nAGENTS.md (40 bytes)\nREADME.md (14 bytes)\nsrc/calc.py (32 bytes)\n\
         </repository_map>\n\
         <project_rules path=\"AGENTS.md\">\nRun the tests with python3 -m unittest.\n</project_rules>\n\
         <project_rules path=\".reins/rules.md\">\nNever edit generated files.\n</project_rules>\n\
         </repository_context>"
    );
    assert_eq!(system, expected);
    // The messages are untouched.
    assert_eq!(assembled.args["messages"], chat()["messages"]);

    let items: Vec<Value> = assembled
        .items
        .iter()
        .map(|item| serde_json::to_value(item).unwrap())
        .collect();
    assert_eq!(items.len(), 3);
    assert_eq!(items[0]["source"], "map");
    assert_eq!(items[0]["selected"], true);
    assert!(items[0].get("ref").is_none());
    assert_eq!(items[1]["source"], "rule");
    assert_eq!(items[1]["ref"], "AGENTS.md");
    assert_eq!(items[2]["ref"], ".reins/rules.md");
    let bytes: u64 = assembled.items.iter().map(|item| item.bytes).sum();
    assert_eq!(assembled.bytes(), bytes);
}

#[tokio::test]
async fn the_map_is_bounded_and_says_so() {
    let names: Vec<String> = (0..50)
        .map(|index| format!("file_{index:02}.txt"))
        .collect();
    let files: Vec<(&str, &str)> = names.iter().map(|name| (name.as_str(), "x")).collect();
    let assembled = RepoContext::new()
        .max_entries(10)
        .assemble(request(chat(), Some(workspace(&files)), None, None))
        .await
        .unwrap();
    let system = assembled.args["system"].as_str().unwrap();
    assert!(system.contains("<repository_map entries=\"10\" total=\"50\">"));
    assert!(system
        .contains("file_09.txt (1 bytes)\n[... 40 more paths not shown ...]\n</repository_map>"));
    assert!(!system.contains("file_10.txt"));
    assert_eq!(
        assembled.items[0].reason.as_deref(),
        Some("10 of 50 paths (max_entries)")
    );

    let assembled = RepoContext::new()
        .max_map_bytes(60)
        .assemble(request(chat(), Some(workspace(&files)), None, None))
        .await
        .unwrap();
    assert_eq!(
        assembled.items[0].reason.as_deref(),
        Some("2 of 50 paths (max_map_bytes)")
    );
}

#[tokio::test]
async fn long_rules_are_cut_and_max_bytes_drops_what_does_not_fit() {
    let rules = "rule\n".repeat(100);
    let files = [("AGENTS.md", rules.as_str()), ("a.py", "pass\n")];
    let assembled = RepoContext::new()
        .max_rule_bytes(20)
        .assemble(request(chat(), Some(workspace(&files)), None, None))
        .await
        .unwrap();
    let system = assembled.args["system"].as_str().unwrap();
    assert!(system.contains("<project_rules path=\"AGENTS.md\">\nrule\nrule\nrule\nrule\n[... 480 bytes truncated ...]\n</project_rules>"));
    assert_eq!(
        assembled.items[1].reason.as_deref(),
        Some("first 20 of 500 bytes (max_rule_bytes)")
    );

    // context.max_bytes: the map fits, the rules file does not.
    let assembled = RepoContext::new()
        .assemble(request(chat(), Some(workspace(&files)), Some(120), None))
        .await
        .unwrap();
    assert!(assembled.items[0].selected);
    assert!(!assembled.items[1].selected);
    assert_eq!(assembled.items[1].reason.as_deref(), Some("over max_bytes"));
    assert!(!assembled.args["system"]
        .as_str()
        .unwrap()
        .contains("project_rules"));
}

#[tokio::test]
async fn run_options_override_the_builder() {
    let options = json!({"repo_context": {"max_entries": 0, "rules": ["README.md"]}});
    let assembled = RepoContext::new()
        .assemble(request(chat(), Some(workspace(FILES)), None, Some(options)))
        .await
        .unwrap();
    assert_eq!(assembled.items.len(), 1);
    assert_eq!(assembled.items[0].reference.as_deref(), Some("README.md"));
    let system = assembled.args["system"].as_str().unwrap();
    assert!(!system.contains("repository_map"));
    assert!(system.contains("<project_rules path=\"README.md\">\nA calculator.\n</project_rules>"));
}

#[tokio::test]
async fn other_requests_pass_unchanged() {
    let mut args = Map::new();
    args.insert("prompt".into(), json!("Write a poem."));
    let assembled = RepoContext::new()
        .assemble(request(args.clone(), Some(workspace(FILES)), None, None))
        .await
        .unwrap();
    assert_eq!(assembled.args, args);
    assert!(assembled.items.is_empty());

    // No workspace: unchanged too.
    let assembled = RepoContext::new()
        .assemble(request(chat(), None, None, None))
        .await
        .unwrap();
    assert_eq!(assembled.args, chat());
    assert!(assembled.items.is_empty());

    // A chat request without a system prompt gets the section as its system prompt.
    let mut bare = chat();
    bare.remove("system");
    let assembled = RepoContext::new()
        .assemble(request(bare, Some(workspace(FILES)), None, None))
        .await
        .unwrap();
    assert!(assembled.args["system"]
        .as_str()
        .unwrap()
        .starts_with("<repository_context>\n"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_builder_works_through_the_coding_agent() {
    let repo = repo(true);
    std::fs::write(repo.original.join("AGENTS.md"), "Keep functions small.\n").unwrap();
    let provider = scripted("coder", &[out("Nothing to change.", &[], "end")]);
    let agent = CodingAgent::builder(provider.clone(), &repo.state)
        .context(Arc::new(RepoContext::new()))
        .max_steps(10)
        .build()
        .await
        .unwrap();
    let run = agent
        .start(Task::new("Look at the repository."), &repo.original)
        .await
        .unwrap();
    let result = run.result().await.unwrap();
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    let requests = requests(&provider);
    let system = requests[0]["system"].as_str().unwrap();
    // The directory workspace's listing: .git is not part of it.
    assert!(
        system.contains(
            "AGENTS.md (22 bytes)\nREADME.md (14 bytes)\ncalc.py (32 bytes)\ntest_calc.py ("
        ),
        "{system}"
    );
    assert!(!system.contains(".git/"));
    assert!(system
        .contains("<project_rules path=\"AGENTS.md\">\nKeep functions small.\n</project_rules>"));
    let page = agent
        .agent()
        .engine()
        .events(run.id(), 0, Some(1000), None)
        .await
        .unwrap();
    let assembled: Vec<Value> = page
        .events
        .iter()
        .map(|event| serde_json::to_value(event).unwrap())
        .filter(|event| event["type"] == "context.assembled")
        .collect();
    assert_eq!(assembled.len(), 1);
    let sources: Vec<&str> = assembled[0]["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["source"].as_str().unwrap())
        .collect();
    assert_eq!(sources, ["map", "rule"]);
}
