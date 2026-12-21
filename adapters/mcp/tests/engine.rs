//! MCP tools inside the engine: what they may do comes from the configuration, never from the
//! server; policy must allow a tool whose effects are not configured explicitly; results and
//! errors reach the controller; large content is readable through `Engine::artifact`.

mod support;

use std::sync::Arc;

use reins_core::controller::{DecideCall, Decision, FnController};
use reins_core::engine::Engine;
use reins_core::store::{MemoryStore, Store};
use reins_core::tool::Tool;
use reins_core::wire::SchemaCheck;
use reins_core::workspace::{MemoryWorkspaces, WorkspaceProvider};
use reins_protocol::common::{EffectClass, RunStatus};
use reins_protocol::config::RunConfig;
use reins_protocol::controller::{Action, ControllerEvent};
use reins_protocol::host::{StartParams, Task};
use reins_protocol::ident::{ArtifactId, RunId};
use reins_protocol::ErrorObject;
use serde_json::{json, Value};
use support::*;

/// Perform `actions` in order, recording the outcome of each; then finish with the outcomes.
fn sequence(actions: Vec<Value>) -> FnController {
    FnController::new(move |call: DecideCall| -> Result<Decision, ErrorObject> {
        let mut state = call.state.clone();
        let mut outcomes = state.get("outcomes").cloned().unwrap_or_else(|| json!([]));
        match &call.event {
            ControllerEvent::Start => {}
            ControllerEvent::Tool {
                result: Ok(output), ..
            } => outcomes
                .as_array_mut()
                .unwrap()
                .push(json!({"value": output.value})),
            ControllerEvent::Tool {
                result: Err(error), ..
            } => outcomes.as_array_mut().unwrap().push(json!({
                "code": error.code.as_str(),
                "source": error.data_member("source").cloned().unwrap_or(Value::Null),
                "message": error.message,
            })),
            other => outcomes
                .as_array_mut()
                .unwrap()
                .push(json!({"event": other.event_type()})),
        }
        let done = outcomes.as_array().unwrap().len();
        state.insert("outcomes".into(), outcomes.clone());
        let next = actions
            .get(done)
            .cloned()
            .unwrap_or_else(|| json!({"type": "finish", "output": {"outcomes": outcomes}}));
        Ok(Decision::new(
            state,
            serde_json::from_value::<Action>(next).unwrap(),
        ))
    })
}

fn tool(name: &str, args: Value) -> Value {
    json!({"type": "tool", "name": name, "args": args})
}

struct Setup {
    fx: Fx,
    engine: Engine,
}

/// The fixture `fx` with `config`, its tools in an engine over one store, and a controller
/// performing `actions`.
async fn setup(config: Value, actions: Vec<Value>) -> Setup {
    let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    // No `McpOptions::artifacts`: large content goes through the artifacts handle the engine
    // gives each call (revision 1.4).
    let fx = server_with(&[], config, |options| {
        options.max_inline_bytes = 2048;
    });
    fx.server.start().await.unwrap();
    let mut builder = Engine::builder()
        .store(store)
        .workspaces(Arc::new(MemoryWorkspaces::new()) as Arc<dyn WorkspaceProvider>)
        .tap(Arc::new(SchemaCheck::new()))
        .controller("seq", Arc::new(sequence(actions)));
    for tool in fx.server.tools() {
        builder = builder.tool(tool);
    }
    Setup {
        engine: builder.build().unwrap(),
        fx,
    }
}

/// Run to the end with `grants`, a workspace granting `workspace_grants` (none without), and
/// `policy`; the outcomes of the actions.
async fn outcomes(
    setup: &Setup,
    run: &str,
    tools: &[&str],
    grants: &[&str],
    workspace_grants: Option<&[EffectClass]>,
    policy: Value,
) -> Vec<Value> {
    let config: RunConfig = serde_json::from_value(json!({
        "version": 1,
        "controller": {"kind": "builtin", "name": "seq"},
        "tools": tools,
        "grants": grants,
        "policy": policy,
        "budget": {"max_steps": 20}
    }))
    .unwrap();
    let mut task = Task::new(json!({}));
    task.workspace = workspace_grants
        .map(|grants| MemoryWorkspaces::spec(&[("README.md", "hello\n")], grants.to_vec()));
    let run = RunId::new(run).unwrap();
    setup
        .engine
        .start(StartParams {
            task,
            config,
            run: Some(run.clone()),
        })
        .await
        .unwrap();
    for _ in 0..400 {
        let result = setup.engine.result(&run, Some(50)).await.unwrap();
        if result.status.is_final() {
            assert_eq!(result.status, RunStatus::Completed, "{result:#?}");
            return result.output.unwrap()["outcomes"]
                .as_array()
                .unwrap()
                .clone();
        }
    }
    panic!("the run {run} did not end");
}

const ALL: &[&str] = &["fs.read", "fs.write", "exec", "net", "model"];
const WORKSPACE: &[EffectClass] = &[EffectClass::FsRead, EffectClass::FsWrite, EffectClass::Exec];

#[tokio::test]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn a_tool_without_configured_effects_needs_every_grant_and_an_explicit_policy() {
    if !python() {
        return;
    }
    let setup = setup(
        json!({}),
        vec![
            tool("mcp.fx.echo", json!({"text": "hi"})),
            tool("mcp.fx.peek", json!({})),
        ],
    )
    .await;
    let tools = ["mcp.fx.echo", "mcp.fx.peek"];

    // A policy rule naming the tools allows them.
    let allowed = outcomes(
        &setup,
        "run_allowed",
        &tools,
        ALL,
        Some(WORKSPACE),
        json!({"default": "deny", "rules": [{"tool": "mcp.fx.*", "decision": "allow"}]}),
    )
    .await;
    assert_eq!(
        allowed[0],
        json!({"value": {"content": [{"type": "text", "text": "hi"}], "structured": {"echo": "hi"}}})
    );
    assert_eq!(allowed[1]["value"]["content"][0]["text"], "peek");

    // Allowing reads does not allow a tool that claims to be read-only: its effects are every
    // class, and the most restrictive decision wins.
    let reads = outcomes(
        &setup,
        "run_reads",
        &tools,
        ALL,
        Some(WORKSPACE),
        json!({"default": "deny", "rules": [{"effect": "fs.read", "decision": "allow"}]}),
    )
    .await;
    for outcome in &reads {
        assert_eq!(outcome["code"], "denied", "{outcome}");
        assert_eq!(outcome["source"], "policy", "{outcome}");
    }

    // Grants that do not cover every class deny before policy is asked.
    let narrow = outcomes(
        &setup,
        "run_narrow",
        &tools,
        &["net"],
        None,
        json!({"default": "allow"}),
    )
    .await;
    for outcome in &narrow {
        assert_eq!(outcome["code"], "denied", "{outcome}");
        assert_eq!(outcome["source"], "grants", "{outcome}");
    }
    // Every class granted to the run, but no workspace grants fs.read, fs.write and exec.
    let no_workspace = outcomes(
        &setup,
        "run_no_ws",
        &tools,
        ALL,
        None,
        json!({"default": "allow"}),
    )
    .await;
    assert_eq!(no_workspace[0]["source"], "grants");
    assert_eq!(
        setup.fx.requests("tools/call").len(),
        2,
        "only the allowed run called the server"
    );
    setup.fx.server.stop().await;
}

#[tokio::test]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn configured_effects_are_what_policy_reasons_about() {
    if !python() {
        return;
    }
    let setup = setup(
        json!({"effects": ["net"], "tools": {"fail": {"effects": ["net", "fs.write"]}}}),
        vec![
            tool("mcp.fx.echo", json!({"text": "net only"})),
            tool("mcp.fx.fail", json!({})),
        ],
    )
    .await;
    let results = outcomes(
        &setup,
        "run_net",
        &["mcp.fx.echo", "mcp.fx.fail"],
        &["net"],
        None,
        json!({"default": "deny", "rules": [{"effect": "net", "decision": "allow"}]}),
    )
    .await;
    assert_eq!(
        results[0]["value"]["structured"],
        json!({"echo": "net only"})
    );
    assert_eq!(results[1]["code"], "denied", "fs.write is not granted");
    assert_eq!(results[1]["source"], "grants");
    setup.fx.server.stop().await;
}

#[tokio::test]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn errors_and_artifacts_reach_the_controller_and_the_host() {
    if !python() {
        return;
    }
    let setup = setup(
        json!({"effects": []}),
        vec![
            tool("mcp.fx.fail", json!({"path": "/etc/missing"})),
            tool("mcp.fx.crash", json!({})),
            tool("mcp.fx.big", json!({"bytes": 50000})),
            tool("mcp.fx.echo", json!({"wrong": 1})),
        ],
    )
    .await;
    let results = outcomes(
        &setup,
        "run_errors",
        &["mcp.fx.fail", "mcp.fx.crash", "mcp.fx.big", "mcp.fx.echo"],
        &[],
        None,
        json!({"default": "allow"}),
    )
    .await;
    assert_eq!(results[0]["code"], "tool_failed");
    assert!(results[0]["message"]
        .as_str()
        .unwrap()
        .contains("the file does not exist: /etc/missing"));
    // Passed through as it is: the adapter restricts its own errors.
    assert_eq!(results[1]["code"], "unknown_outcome");
    let block = &results[2]["value"]["content"][0];
    assert_eq!(block["truncated"], true);
    let reference = ArtifactId::new(block["artifact"]["ref"].as_str().unwrap()).unwrap();
    let artifact = setup
        .engine
        .artifact(
            &RunId::new("run_errors").unwrap(),
            &reference,
            None,
            Some(1_000_000),
        )
        .await
        .unwrap();
    assert_eq!(artifact.artifact.bytes, 50_000);
    assert!(artifact.eof);
    // Arguments that fail the server's input schema are refused by the engine; the server
    // never sees them.
    assert_eq!(results[3]["code"], "validation_failed");
    assert!(setup
        .fx
        .requests("tools/call")
        .iter()
        .all(|request| request["params"]["name"] != "echo"));
    setup.fx.server.stop().await;
}

/// Every durable event of `run`, as JSON.
async fn events(engine: &Engine, run: &RunId) -> Vec<Value> {
    let mut events = Vec::new();
    let mut after = 0;
    loop {
        let page = engine.events(run, after, Some(1000), None).await.unwrap();
        if page.events.is_empty() {
            return events;
        }
        after = page.next;
        events.extend(
            page.events
                .iter()
                .map(|event| serde_json::to_value(event).unwrap()),
        );
    }
}

/// R3 (revision 1.4): a server that dies during a call of a tool that is not idempotent leaves
/// the outcome unknown, and the engine reconciles at once, as after a restart. An MCP tool cannot
/// tell what happened (`reconcile` answers unknown), so the run sees `effect.reconciled` with
/// `outcome: unknown`, then `tool.failed` with `unknown_outcome`: `data.effect` names the effect,
/// `data.cause` keeps the adapter's own error. The call is not sent again.
#[tokio::test]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn a_server_that_dies_during_a_call_is_reconciled_as_unknown() {
    if !python() {
        return;
    }
    let setup = setup(
        json!({"effects": ["net"]}),
        vec![tool("mcp.fx.crash", json!({}))],
    )
    .await;
    assert!(!setup.fx.tool("crash").spec().idempotent);
    let results = outcomes(
        &setup,
        "run_crash",
        &["mcp.fx.crash"],
        &["net"],
        None,
        json!({"default": "allow"}),
    )
    .await;
    assert_eq!(results[0]["code"], "unknown_outcome", "{results:?}");

    let events = events(&setup.engine, &RunId::new("run_crash").unwrap()).await;
    let types: Vec<&str> = events
        .iter()
        .map(|event| event["type"].as_str().unwrap())
        .collect();
    let at = |kind: &str| {
        types
            .iter()
            .position(|seen| *seen == kind)
            .unwrap_or_else(|| panic!("no {kind} in {types:?}"))
    };
    assert!(at("tool.started") < at("effect.reconciled"), "{types:?}");
    assert!(at("effect.reconciled") < at("tool.failed"), "{types:?}");
    let effect = &events[at("tool.started")]["effect"];
    let reconciled = &events[at("effect.reconciled")];
    assert_eq!(reconciled["outcome"], "unknown");
    assert_eq!(&reconciled["effect"], effect);

    let error: ErrorObject =
        serde_json::from_value(events[at("tool.failed")]["error"].clone()).unwrap();
    assert_eq!(error.code.as_str(), "unknown_outcome");
    assert_eq!(error.data_member("effect"), Some(effect));
    let cause = error.cause().expect("the adapter's error is data.cause");
    assert_eq!(cause.code.as_str(), "unknown_outcome");
    assert!(cause.message.contains("exited"), "{}", cause.message);
    // Executed once: neither the adapter nor the engine sent the call again.
    let calls = setup.fx.requests("tools/call");
    assert_eq!(calls.len(), 1, "{calls:?}");
    assert_eq!(
        types.iter().filter(|kind| **kind == "tool.started").count(),
        1
    );
    setup.fx.server.stop().await;
}
