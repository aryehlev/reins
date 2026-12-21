//! `RepoContext`: the repository map and the rules files, appended to the system prompt of
//! canonical chat requests.

mod support;

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use async_trait::async_trait;

use reins_coding::context::DATA_NOTICE;
use reins_coding::{CodingAgent, RepoContext};
use reins_core::agent::Task;
use reins_core::context::{ContextBuilder, ContextRequest};
use reins_core::workspace::{Diff, Listing, MemoryWorkspace, Workspace};
use reins_protocol::common::{BaseHashes, EffectClass, EffectClasses, RunStatus, WorkspaceKind};
use reins_protocol::ident::{Id, RevisionId, WorkspaceId};
use reins_protocol::schema::Definition;
use reins_protocol::{ErrorObject, Name};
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
        deadline_ms: None,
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
    // The listing stops at max_entries, so the total is not known: the map says there is more.
    assert!(system.contains("<repository_map entries=\"10\" truncated=\"true\">"));
    assert!(
        system.contains("file_09.txt (1 bytes)\n[... more paths not shown ...]\n</repository_map>")
    );
    assert!(!system.contains("file_10.txt"));
    assert_eq!(
        assembled.items[0].reason.as_deref(),
        Some("the first 10 paths (max_entries)")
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

/// The patch the model makes first: calc.py grows by a line.
const GROW: &str = "--- a/calc.py\n+++ b/calc.py\n@@ -1,2 +1,3 @@\n def add(a, b):\n-    return a - b\n+    # The sum of the arguments.\n+    return a + b\n";

/// Its second patch: a new file.
const NOTES: &str = "--- /dev/null\n+++ b/notes.md\n@@ -0,0 +1 @@\n+add() returns the sum.\n";

/// Revision 1.4: the section describes the workspace at its base revision, so the model's own
/// edits (a file that grows, a new file) never change it, and every model call of the run sends
/// the same system prompt. Before, the map showed the files as they were at each call.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_system_prompt_is_stable_while_the_model_edits_files() {
    let repo = repo(true);
    std::fs::write(repo.original.join("AGENTS.md"), "Keep functions small.\n").unwrap();
    let provider = scripted(
        "coder",
        &[
            call("t1", "workspace.apply_patch", json!({"patch": GROW})),
            call("t2", "workspace.apply_patch", json!({"patch": NOTES})),
            call("t3", "workspace.read", json!({"path": "calc.py"})),
            out("add() returns the sum now.", &[], "end"),
        ],
    );
    let agent = CodingAgent::builder(provider.clone(), &repo.state)
        .context(Arc::new(RepoContext::new()))
        .max_steps(20)
        .build()
        .await
        .unwrap();
    let run = agent
        .start(Task::new("Fix add()."), &repo.original)
        .await
        .unwrap();
    let result = run.result().await.unwrap();
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    let requests = requests(&provider);
    assert!(requests.len() >= 4, "{}", requests.len());
    // The edits happened: the model read its own change back.
    assert!(
        last_text(&requests[3]).contains("# The sum of the arguments."),
        "{}",
        last_text(&requests[3])
    );
    let first = requests[0]["system"].as_str().unwrap();
    assert!(first.contains("calc.py (32 bytes)\n"), "{first}");
    assert!(!first.contains("notes.md"), "{first}");
    for (index, request) in requests.iter().enumerate() {
        assert_eq!(
            request["system"].as_str().unwrap(),
            first,
            "the system prompt of model call {}",
            index + 1
        );
    }
    // And so are the provenance items of every call.
    let page = agent
        .agent()
        .engine()
        .events(run.id(), 0, Some(1000), None)
        .await
        .unwrap();
    let items: Vec<Value> = page
        .events
        .iter()
        .map(|event| serde_json::to_value(event).unwrap())
        .filter(|event| event["type"] == "context.assembled")
        .map(|event| event["items"].clone())
        .collect();
    assert_eq!(items.len(), requests.len());
    assert!(items.iter().all(|call| *call == items[0]), "{items:#?}");
}

/// A workspace that counts the reads that open a file (`read`, `read_limited`) apart from the
/// listings and the reads at a revision, which it passes on.
struct Counting {
    inner: Arc<dyn Workspace>,
    opened: AtomicUsize,
    listings: AtomicUsize,
    reads_at: AtomicUsize,
}

#[async_trait]
impl Workspace for Counting {
    fn id(&self) -> &WorkspaceId {
        self.inner.id()
    }
    fn kind(&self) -> WorkspaceKind {
        self.inner.kind()
    }
    fn grants(&self) -> EffectClasses {
        self.inner.grants()
    }
    fn base_revision(&self) -> RevisionId {
        self.inner.base_revision()
    }
    async fn revision(&self) -> Result<RevisionId, ErrorObject> {
        self.inner.revision().await
    }
    async fn read(&self, path: &str) -> Result<Option<Vec<u8>>, ErrorObject> {
        self.opened.fetch_add(1, Ordering::SeqCst);
        self.inner.read(path).await
    }
    async fn read_limited(
        &self,
        path: &str,
        limit: u64,
    ) -> Result<Option<(Vec<u8>, u64)>, ErrorObject> {
        self.opened.fetch_add(1, Ordering::SeqCst);
        self.inner.read_limited(path, limit).await
    }
    async fn list(&self) -> Result<Vec<String>, ErrorObject> {
        self.inner.list().await
    }
    async fn list_entries(
        &self,
        at: Option<&RevisionId>,
        prefix: &str,
        limit: usize,
    ) -> Result<Listing, ErrorObject> {
        self.listings.fetch_add(1, Ordering::SeqCst);
        self.inner.list_entries(at, prefix, limit).await
    }
    async fn read_at(
        &self,
        revision: &RevisionId,
        path: &str,
        limit: usize,
    ) -> Result<Option<(Vec<u8>, u64)>, ErrorObject> {
        self.reads_at.fetch_add(1, Ordering::SeqCst);
        self.inner.read_at(revision, path, limit).await
    }
    async fn write(&self, path: &str, content: Option<Vec<u8>>) -> Result<RevisionId, ErrorObject> {
        self.inner.write(path, content).await
    }
    async fn apply_diff(
        &self,
        diff: &str,
        expected: &BaseHashes,
    ) -> Result<RevisionId, ErrorObject> {
        self.inner.apply_diff(diff, expected).await
    }
    async fn revert(&self, diff: &str, expected: &BaseHashes) -> Result<RevisionId, ErrorObject> {
        self.inner.revert(diff, expected).await
    }
    async fn diff(&self, from: &RevisionId) -> Result<Diff, ErrorObject> {
        self.inner.diff(from).await
    }
    async fn fork(&self, id: WorkspaceId) -> Result<Arc<dyn Workspace>, ErrorObject> {
        self.inner.fork(id).await
    }
}

/// Revision 1.4: the map comes from one listing with metadata; no file is opened for it (before,
/// every listed path was read for its size). The rules files are read at the base revision.
#[tokio::test]
async fn the_map_does_not_open_files() {
    let names: Vec<String> = (0..300)
        .map(|index| format!("src/m{index:03}.py"))
        .collect();
    let mut files: Vec<(&str, &str)> = names
        .iter()
        .map(|name| (name.as_str(), "x = 1\n"))
        .collect();
    files.extend(FILES);
    let counting = Arc::new(Counting {
        inner: workspace(&files),
        opened: AtomicUsize::new(0),
        listings: AtomicUsize::new(0),
        reads_at: AtomicUsize::new(0),
    });
    let assembled = RepoContext::new()
        .assemble(request(chat(), Some(counting.clone()), None, None))
        .await
        .unwrap();
    let system = assembled.args["system"].as_str().unwrap();
    assert!(
        system.contains("<repository_map entries=\"304\" total=\"304\">"),
        "{system}"
    );
    assert!(system.contains("src/m299.py (6 bytes)\n"));
    assert!(system.contains("<project_rules path=\"AGENTS.md\">"));
    assert_eq!(
        counting.opened.load(Ordering::SeqCst),
        0,
        "no file was opened"
    );
    // One listing for the map, one per rules file to learn what it is.
    assert_eq!(counting.listings.load(Ordering::SeqCst), 1 + 3);
    // The two rules files that exist, read at the base revision.
    assert_eq!(counting.reads_at.load(Ordering::SeqCst), 2);
}
