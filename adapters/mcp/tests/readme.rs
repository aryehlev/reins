//! The examples of `README.md` and `docs/reference/mcp.md` do what the pages say: the first
//! program of the README is `examples/search.rs` and its loops run here against
//! `examples/tracker.py`; the settings are accepted; the declared output schema and the
//! `input_required` error of the reference page are what the client makes. That the Rust blocks of
//! the README compile on their own is checked as documentation tests (`src/lib.rs`).

mod support;

use std::path::Path;
use std::sync::Arc;

use reins_core::agent::{Agent, AgentConfig, AgentPolicy, Task};
use reins_core::script::ScriptController;
use reins_core::tool::Tool;
use reins_mcp::{ConfigError, McpOptions, McpServer, ServerConfig, Transport};
use reins_protocol::common::{EffectClass, PolicyDecisionKind, RunStatus};
use reins_protocol::config::StaticPolicy;
use reins_protocol::host::{InputResponse, PendingRequest, ResultResult};
use reins_protocol::ErrorObject;
use serde_json::{json, Value};
use support::*;

const README: &str = include_str!("../README.md");
const TRACKER: &str = "adapters/mcp/examples/tracker.py";

/// The loop of the README that answers a server's questions.
mod asking {
    use reins_core::script::{self, ScriptContext, ScriptController};
    use serde_json::json;

    pub fn create() -> ScriptController {
        script::controller(|ctx: ScriptContext| async move {
            let args = json!({"title": ctx.task()["task"]});
            let created = ctx.mcp_call("tracker", "create_issue", args).await?;
            ctx.success(created.value["content"][0]["text"].clone())
        })
    }
}

/// The loop of the first program.
mod searching {
    use reins_core::script::{self, ScriptContext, ScriptController};
    use serde_json::json;

    pub fn search() -> ScriptController {
        script::controller(|ctx: ScriptContext| async move {
            let args = json!({"query": ctx.task()["task"]});
            let found = ctx.tool("mcp.tracker.search", args).await?;
            ctx.success(found.value["content"][0]["text"].clone())
        })
    }
}

fn root() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn reference() -> String {
    std::fs::read_to_string(root().join("docs/reference/mcp.md")).unwrap()
}

/// The blocks of `page` fenced as `language`, without the indentation of their lines.
fn blocks(page: &str, language: &str) -> Vec<String> {
    let mut found = Vec::new();
    let mut block: Option<Vec<&str>> = None;
    for line in page.lines() {
        match &mut block {
            None if line.starts_with("```") && line[3..].split(',').next() == Some(language) => {
                block = Some(Vec::new());
            }
            None => {}
            Some(lines) if line == "```" => {
                found.push(flat(&lines.join("\n")));
                block = None;
            }
            Some(lines) => lines.push(line),
        }
    }
    assert!(block.is_none(), "a block does not end");
    found
}

/// `text` without the indentation of its lines (and without `\r`, which a checkout may add).
fn flat(text: &str) -> String {
    text.lines()
        .map(str::trim_start)
        .collect::<Vec<_>>()
        .join("\n")
}

fn json_blocks(page: &str) -> Vec<Value> {
    blocks(page, "json")
        .iter()
        .map(|text| serde_json::from_str(text).unwrap_or_else(|error| panic!("{error}: {text}")))
        .collect()
}

/// A server with this configuration. The variables that the pages name are set, and the server
/// script is found from the root of the repository.
fn server(mut config: Value) -> Result<Arc<McpServer>, ConfigError> {
    if let Some(Value::Array(command)) = config.get_mut("command") {
        for item in command.iter_mut().filter(|item| **item == TRACKER) {
            *item = json!(root().join(TRACKER));
        }
    }
    let config: ServerConfig = serde_json::from_value(config).unwrap();
    let options = McpOptions::default().with_environment(|name| match name {
        "TRACKER_TOKEN" | "TRACKER_MCP_TOKEN" => Some("a-token".into()),
        name => std::env::var_os(name),
    });
    McpServer::new("tracker", config, options)
}

fn allow() -> AgentPolicy {
    AgentPolicy::Rules(StaticPolicy {
        default: PolicyDecisionKind::Allow,
        rules: None,
    })
}

/// An agent with the tools of `server`, the grant that the README gives it, and `controller`.
fn agent(server: &Arc<McpServer>, controller: ScriptController) -> Agent {
    let mut config = AgentConfig {
        controller: Arc::new(controller),
        grants: vec![EffectClass::Net],
        policy: allow(),
        max_steps: Some(4),
        ..AgentConfig::default()
    };
    for tool in server.tools() {
        config.tools.push(tool);
    }
    if let Some(companion) = server.companion() {
        config.tools.push(companion);
    }
    Agent::new(config).unwrap()
}

fn completed(result: &ResultResult) -> &str {
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    result.output.as_ref().unwrap().as_str().unwrap()
}

#[test]
fn every_rust_block_is_code_that_the_tests_run() {
    let example = flat(include_str!("../examples/search.rs"));
    let here = flat(include_str!("readme.rs")).replace("\npub ", "\n");
    let blocks = blocks(README, "rust");
    let [first, asking] = &blocks[..] else {
        panic!("{} blocks", blocks.len());
    };
    assert!(
        example.ends_with(first),
        "the first block is not the example"
    );
    assert!(here.contains(asking), "not in this file:\n{asking}");
    // The loop of the example is the one that runs here.
    let lines = flat(include_str!("readme.rs"));
    let searching = lines
        .split("pub fn search() -> ScriptController {\nscript::controller(")
        .nth(1)
        .and_then(|rest| rest.split("\n})\n").next())
        .unwrap();
    assert!(
        example.contains(searching),
        "not in the example:\n{searching}"
    );
}

#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
#[tokio::test]
async fn the_first_program_finds_the_issues() {
    if !python() {
        return;
    }
    let server = server(json!({"command": ["python3", TRACKER], "effects": ["net"]})).unwrap();
    server.start().await.unwrap();
    let run = agent(&server, searching::search())
        .start(Task::new("parser"))
        .await
        .unwrap();
    let result = run.result().await.unwrap();
    assert_eq!(
        completed(&result),
        "The parser fails on an empty file\nThe parser is slow on long lines"
    );
    server.stop().await;
}

#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
#[tokio::test]
async fn a_question_of_the_server_reaches_the_host_and_its_answer_the_server() {
    if !python() {
        return;
    }
    let server = server(json!({
        "command": ["python3", TRACKER], "effects": ["net"], "elicitation": true
    }))
    .unwrap();
    server.start().await.unwrap();
    let run = agent(&server, asking::create())
        .start(Task::new("Say hello"))
        .await
        .unwrap();
    let waiting = run.result().await.unwrap();
    assert_eq!(waiting.status, RunStatus::AwaitingInput, "{waiting:?}");
    let PendingRequest::Input(request) = &waiting.pending[0] else {
        panic!("{waiting:?}");
    };
    // The form and the prompt of the reference page are the ones the client makes.
    let error = input_required(&reference());
    let shown = &error.data.as_ref().unwrap()["input_requests"]["project"];
    assert_eq!(shown["prompt"], json!(request.prompt));
    assert_eq!(shown["schema"], json!(request.schema));

    let answer = json!({"action": "accept", "content": {"project": "docs"}});
    run.resolve(&request.id, InputResponse::new(answer).into())
        .await
        .unwrap();
    let result = run.result().await.unwrap();
    assert_eq!(completed(&result), "created 'Say hello' in docs");
    server.stop().await;
}

#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
#[test]
fn the_settings_of_the_pages_are_accepted() {
    let mut configs = Vec::new();
    for block in json_blocks(README)
        .into_iter()
        .chain(json_blocks(&reference()))
    {
        match block.pointer("/mcp/servers").and_then(Value::as_object) {
            Some(servers) => configs.extend(servers.values().cloned()),
            None if block.get("command").is_some() || block.get("url").is_some() => {
                configs.push(block);
            }
            None => {}
        }
    }
    assert_eq!(configs.len(), 5);
    if !python() {
        return;
    }
    let mut http = 0;
    for config in configs {
        // Without the feature `http`, a `url` is refused.
        let url = config.get("url").is_some();
        match server(config) {
            Ok(server) => http += usize::from(server.transport() == Transport::StreamableHttp),
            Err(error) => assert!(url && !cfg!(feature = "http"), "{error}"),
        }
    }
    assert_eq!(http, if cfg!(feature = "http") { 2 } else { 0 });
}

/// The `input_required` error of the reference page.
fn input_required(page: &str) -> ErrorObject {
    let block = json_blocks(page)
        .into_iter()
        .find(|block| block["data"]["reason"] == "input_required")
        .unwrap();
    serde_json::from_value(block).unwrap()
}

#[test]
fn the_input_required_error_has_the_published_shape() {
    let data = Value::Object(input_required(&reference()).data.unwrap());
    let schema: Value =
        serde_json::from_str(include_str!("../schema/input-required.schema.json")).unwrap();
    let schema = reins_protocol::schema::CompiledSchema::compile(&schema).unwrap();
    if let Err(issues) = schema.validate(&data) {
        panic!("{issues:?}");
    }
}

#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
#[tokio::test]
async fn the_declared_output_schema_is_the_one_of_the_page() {
    if !python() {
        return;
    }
    let shown = json_blocks(&reference())
        .into_iter()
        .find(|block| block.get("$defs").is_some())
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let tools = json!([{
        "name": "create",
        "inputSchema": {"type": "object"},
        "outputSchema": shown["$defs"]["mcp_output"]
    }]);
    let fx = hostile(&["--tools", &listing(dir.path(), &tools)]);
    fx.server.start().await.unwrap();
    let spec = fx.server.tools()[0].spec();
    assert_eq!(json!(spec.output_schema), shown);
    fx.server.stop().await;
}
