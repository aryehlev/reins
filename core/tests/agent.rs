//! The convenience layer: an agent composed from a loop, a model, tools, a policy and a verify
//! requirement, used through `Run` handles only.

mod support;

use std::sync::Arc;

use async_trait::async_trait;
use reins_core::agent::{Agent, AgentConfig, AgentPolicy, Task};
use reins_core::call::{CancelToken, DeltaSink};
use reins_core::engine::Notification;
use reins_core::error::errors;
use reins_core::ids::SeqIds;
use reins_core::model::{ModelCall, ModelOutput, ModelProvider};
use reins_core::reference::Repair;
use reins_core::store::{MemoryStore, Store};
use reins_core::time::ManualClock;
use reins_core::tool::{ScriptedTool, ToolOutput};
use reins_core::workspace::{MemoryWorkspaces, OpenWorkspace, Workspace, WorkspaceProvider};
use reins_protocol::common::{EffectClass, IsolationLevel, RunStatus};
use reins_protocol::host::{ApprovalResponse, PendingRequest, ResolveResponse};
use reins_protocol::ErrorObject;
use serde_json::{json, Value};
use support::*;
use tokio::sync::Notify;

const FAILURE: &str = "test_empty_input: expected '' but got '!'";

fn config(store: MemoryStore, workspaces: Arc<MemoryWorkspaces>) -> AgentConfig {
    let check = ScriptedTool::with_spec(check_patch_spec())
        .when(
            json!({"patch": FIRST_PATCH}),
            ToolOutput::new(json!({"passed": false, "failure": FAILURE})).with_evidence(
                "check_patch".parse().unwrap(),
                false,
                None,
            ),
        )
        .when(
            json!({"patch": SECOND_PATCH}),
            ToolOutput::new(json!({"passed": true})).with_evidence(
                "check_patch".parse().unwrap(),
                true,
                None,
            ),
        )
        .with_paths(|args| {
            args.get("patch")
                .and_then(Value::as_str)
                .and_then(reins_core::diff::paths)
        });
    let policy = serde_json::from_value(json!({"default": "deny", "rules": [{"tool": "check_patch", "paths": ["*.py"], "decision": "defer"}]})).unwrap();
    AgentConfig {
        controller: Arc::new(Repair),
        models: [(
            "coder".to_owned(),
            provider(&[
                ("coder", json!({"patch": FIRST_PATCH})),
                ("coder", json!({"patch": SECOND_PATCH})),
            ]) as _,
        )]
        .into(),
        tools: vec![Arc::new(check)],
        verify: vec!["check_patch".to_owned()],
        policy: AgentPolicy::Rules(policy),
        grants: vec![EffectClass::FsRead, EffectClass::Exec],
        max_steps: Some(24),
        store: Some(Arc::new(store) as Arc<dyn Store>),
        workspaces: Some(workspaces as Arc<dyn WorkspaceProvider>),
        clock: Some(Arc::new(ManualClock::at_example_time())),
        ids: Some(Arc::new(SeqIds::new())),
        isolation: vec![IsolationLevel::None, IsolationLevel::Process],
        ..AgentConfig::default()
    }
}

#[tokio::test]
async fn an_agent_runs_a_task_through_its_run_handle() {
    let agent = Agent::new(config(
        MemoryStore::new(),
        Arc::new(MemoryWorkspaces::new()),
    ))
    .unwrap();
    let config = serde_json::to_value(agent.run_config()).unwrap();
    assert_eq!(
        config["controller"],
        json!({"kind": "builtin", "name": "agent"})
    );
    assert_eq!(config["models"], json!({"coder": {"provider": "coder"}}));
    assert_eq!(config["budget"], json!({"max_steps": 24}));

    let task = Task {
        goal: TASK.to_owned(),
        input: json!({"max_attempts": 2}),
        workspace: Some(shout_workspace(&all_grants())),
    };
    let run = agent.start(task).await.unwrap();
    assert_eq!(run.id().as_str(), "run_1");
    let mut subscription = run.subscribe().await.unwrap();

    // result() returns when the run waits for the host.
    let mut approvals = 0;
    let result = loop {
        let result = run.result().await.unwrap();
        if result.status.is_final() {
            break result;
        }
        assert_eq!(result.status, RunStatus::AwaitingApproval);
        let pending = run.pending().await.unwrap();
        let PendingRequest::Approval(approval) = &pending[0] else {
            panic!("an approval")
        };
        assert_eq!(approval.tool.as_str(), "check_patch");
        run.resolve(
            &approval.id,
            ResolveResponse::Approval(ApprovalResponse::allow()),
        )
        .await
        .unwrap();
        approvals += 1;
    };
    assert_eq!(approvals, 2);
    assert_eq!(result.status, RunStatus::Completed);
    assert_eq!(
        result.output,
        Some(json!({"patch": SECOND_PATCH, "attempts": 2}))
    );
    assert_eq!(result.evidence.len(), 2);

    let page = run.events(0).await.unwrap();
    assert_eq!(
        page.events
            .first()
            .map(|event| serde_json::to_value(event).unwrap()["type"].clone()),
        Some(json!("run.started"))
    );
    let mut seen = 0;
    while let Some(Notification::Event(_)) = subscription.next().await {
        seen += 1;
    }
    assert!(seen as usize >= page.events.len());
}

#[tokio::test]
async fn a_run_handle_outlives_its_agent() {
    let store = MemoryStore::new();
    let workspaces = Arc::new(MemoryWorkspaces::new());
    let first = Agent::new(config(store.clone(), workspaces.clone())).unwrap();
    let task = Task {
        goal: TASK.to_owned(),
        input: json!({"max_attempts": 1}),
        workspace: Some(shout_workspace(&all_grants())),
    };
    let run = first.start(task).await.unwrap();
    let waiting = run.result().await.unwrap();
    assert_eq!(waiting.status, RunStatus::AwaitingApproval);
    let id = run.id().clone();
    drop(run);
    drop(first);

    // Another agent over the same store takes the run over.
    let second = Agent::new(config(store, workspaces)).unwrap();
    let run = second.run(id);
    run.resolve(
        waiting.pending[0].id(),
        ResolveResponse::Approval(ApprovalResponse::deny()),
    )
    .await
    .unwrap();
    let result = run.result().await.unwrap();
    assert_eq!(result.status, RunStatus::Failed);
    assert_eq!(result.error.unwrap().code.as_str(), "blocked");
    assert!(
        run.signal(json!("hello")).await.is_err(),
        "the reference controllers do not take signals"
    );
}

#[tokio::test]
async fn an_invalid_task_input_is_rejected() {
    let agent = Agent::new(AgentConfig::default()).unwrap();
    let task = Task {
        goal: "x".into(),
        input: json!([1, 2]),
        workspace: None,
    };
    let error = agent.start(task).await.unwrap_err();
    assert_eq!(code(&error), "validation_failed");
}

/// A model that never answers (it ends only when its call is cancelled): the run stays
/// `running`, and its engine holds the lease.
#[derive(Default)]
struct Hanging {
    called: Notify,
}

#[async_trait]
impl ModelProvider for Hanging {
    async fn call(
        &self,
        _call: ModelCall,
        _deltas: DeltaSink,
        cancel: CancelToken,
    ) -> Result<ModelOutput, ErrorObject> {
        self.called.notify_one();
        cancel.cancelled().await;
        Err(errors::cancelled("the model call"))
    }
}

/// `Agent::shutdown` stops the engine and gives up the leases of its runs while `Run` handles
/// are still held: a run that was `running` (in a model call) is resumed by another agent at
/// once, without the clock moving. Afterwards the old handles and the agent fail instead of
/// taking a run back, and a second shutdown does nothing.
#[tokio::test]
async fn shutdown_releases_the_leases_while_run_handles_are_held() {
    let store = MemoryStore::new();
    let workspaces = Arc::new(MemoryWorkspaces::new());
    let clock = Arc::new(ManualClock::at_example_time());
    let hanging = Arc::new(Hanging::default());
    let first = Agent::new(AgentConfig {
        models: [(
            "coder".to_owned(),
            hanging.clone() as Arc<dyn ModelProvider>,
        )]
        .into(),
        clock: Some(clock.clone()),
        ..config(store.clone(), workspaces.clone())
    })
    .unwrap();
    let task = || Task {
        goal: TASK.to_owned(),
        input: json!({"max_attempts": 1}),
        workspace: Some(shout_workspace(&all_grants())),
    };
    let run = first.start(task()).await.unwrap();
    hanging.called.notified().await;
    let second = Agent::new(AgentConfig {
        clock: Some(clock.clone()),
        ..config(store.clone(), workspaces.clone())
    })
    .unwrap();
    // The first agent holds the lease of the running run.
    let owned = second.engine().resume(run.id()).await.unwrap_err();
    assert_eq!(code(&owned), "conflict");
    assert_eq!(owned.data_member("reason"), Some(&json!("run_owned")));

    first.shutdown().await;
    // The stopped agent does not take the run back (it would hold the lease again), and it
    // starts nothing.
    let refused = first.engine().resume(run.id()).await.unwrap_err();
    assert_eq!(code(&refused), "internal");
    assert!(
        refused.object().message.contains("shut down"),
        "{refused:?}"
    );
    let refused = first.start(task()).await.unwrap_err();
    assert!(
        refused.object().message.contains("shut down"),
        "{refused:?}"
    );
    first.shutdown().await;

    // Another agent resumes the run at once: the scripted model proposes the first patch and
    // the policy defers it.
    second.engine().resume(run.id()).await.unwrap();
    let taken = second.run(run.id().clone());
    let waiting = taken.result().await.unwrap();
    assert_eq!(waiting.status, RunStatus::AwaitingApproval, "{waiting:?}");
    // Reading through the old handle still works: it reads the store.
    assert_eq!(run.pending().await.unwrap().len(), 1);
}

/// Workspaces whose `open` waits until the test lets it go: a `start` held after its first
/// checks and before its run is created.
struct Held {
    inner: Arc<MemoryWorkspaces>,
    entered: Notify,
    release: Notify,
}

#[async_trait]
impl WorkspaceProvider for Held {
    async fn open(&self, request: OpenWorkspace) -> Result<Arc<dyn Workspace>, ErrorObject> {
        self.entered.notify_one();
        self.release.notified().await;
        self.inner.open(request).await
    }
}

/// A `start` in progress when its agent shuts down creates the run but does not keep it: the
/// host is told, the run is left in the store without a lease, and another agent resumes it at
/// once.
#[tokio::test]
async fn a_start_in_progress_at_shutdown_leaves_its_run_to_be_resumed() {
    let store = MemoryStore::new();
    let workspaces = Arc::new(MemoryWorkspaces::new());
    let clock = Arc::new(ManualClock::at_example_time());
    let held = Arc::new(Held {
        inner: workspaces.clone(),
        entered: Notify::new(),
        release: Notify::new(),
    });
    let first = Agent::new(AgentConfig {
        workspaces: Some(held.clone() as Arc<dyn WorkspaceProvider>),
        clock: Some(clock.clone()),
        ..config(store.clone(), workspaces.clone())
    })
    .unwrap();
    let task = Task {
        goal: TASK.to_owned(),
        input: json!({"max_attempts": 1}),
        workspace: Some(shout_workspace(&all_grants())),
    };
    let (started, ()) = tokio::join!(first.start(task), async {
        held.entered.notified().await;
        first.shutdown().await;
        held.release.notify_one();
    });
    let refused = started.unwrap_err();
    assert_eq!(code(&refused), "internal");
    assert!(
        refused.object().message.contains("shut down"),
        "{refused:?}"
    );
    let runs = store.active_runs().await.unwrap();
    assert_eq!(runs.len(), 1, "the run was created");

    let second = Agent::new(AgentConfig {
        clock: Some(clock.clone()),
        ..config(store.clone(), workspaces.clone())
    })
    .unwrap();
    second.engine().resume(&runs[0]).await.unwrap();
    let waiting = second.run(runs[0].clone()).result().await.unwrap();
    assert_eq!(waiting.status, RunStatus::AwaitingApproval, "{waiting:?}");
}

// ---------------------------------------------------------------------------------------------
// Per-run options (revision 1.4)

/// What a run-aware factory was given, per run.
type Setups = Arc<std::sync::Mutex<Vec<(String, Option<Value>, Vec<String>)>>>;

/// An agent whose controller is built per run by a factory that records its setup; the
/// controller finishes at once with its options.
fn per_run_agent(store: MemoryStore, setups: Setups, options: Option<Value>) -> Agent {
    let factory: Arc<reins_core::controller::RunControllerFactory> =
        Arc::new(move |setup: reins_core::controller::ControllerSetup<'_>| {
            let options = setup.options.cloned().map(Value::Object);
            setups.lock().unwrap().push((
                setup.run.run.to_string(),
                options.clone(),
                setup
                    .verify_require()
                    .iter()
                    .map(ToString::to_string)
                    .collect(),
            ));
            let finish = json!({"type": "finish", "output": {"options": options}});
            let controller = reins_core::controller::FnController::new(move |_call| {
                Ok(reins_core::controller::Decision::new(
                    serde_json::Map::new(),
                    serde_json::from_value(finish.clone()).unwrap(),
                ))
            });
            Ok(Arc::new(controller) as Arc<dyn reins_core::controller::Controller>)
        });
    Agent::new(AgentConfig {
        controller_factory: Some(factory),
        controller_options: options.map(|options| options.as_object().unwrap().clone()),
        verify: vec!["lint".to_owned()],
        store: Some(Arc::new(store) as Arc<dyn Store>),
        clock: Some(Arc::new(ManualClock::at_example_time())),
        ids: Some(Arc::new(SeqIds::new())),
        ..AgentConfig::default()
    })
    .unwrap()
}

fn plain_task() -> Task {
    Task {
        goal: "say what you were given".to_owned(),
        input: json!({}),
        workspace: None,
    }
}

async fn stored_config(store: &MemoryStore, run: &reins_protocol::ident::RunId) -> Value {
    store.load(run).await.unwrap().unwrap().record["config"].clone()
}

#[tokio::test]
async fn start_with_passes_per_run_options_to_the_factory() {
    use reins_core::agent::StartOptions;
    let store = MemoryStore::new();
    let setups = Setups::default();
    let agent = per_run_agent(
        store.clone(),
        setups.clone(),
        Some(json!({"style": "agent"})),
    );
    assert_eq!(
        serde_json::to_value(agent.run_config()).unwrap()["controller"],
        json!({"kind": "builtin", "name": "agent", "options": {"style": "agent"}})
    );

    let first = agent
        .start_with(
            plain_task(),
            StartOptions::new()
                .with_run(run_id("first"))
                .with_controller_options(json!({"style": "terse"}).as_object().unwrap().clone()),
        )
        .await
        .unwrap();
    let second = agent
        .start_with(
            plain_task(),
            StartOptions::new()
                .with_run(run_id("second"))
                .with_controller_options(json!({"style": "chatty"}).as_object().unwrap().clone()),
        )
        .await
        .unwrap();
    let third = agent.start(plain_task()).await.unwrap();
    for (run, style) in [(&first, "terse"), (&second, "chatty"), (&third, "agent")] {
        assert_eq!(
            stored_config(&store, run.id()).await["controller"]["options"],
            json!({"style": style})
        );
    }
    let seen: Vec<(String, Option<Value>)> = setups
        .lock()
        .unwrap()
        .iter()
        .map(|(run, options, _)| (run.clone(), options.clone()))
        .collect();
    assert_eq!(
        seen,
        [
            ("first".to_owned(), Some(json!({"style": "terse"}))),
            ("second".to_owned(), Some(json!({"style": "chatty"}))),
            (third.id().to_string(), Some(json!({"style": "agent"}))),
        ]
    );
}

#[tokio::test]
async fn start_with_require_extends_the_gate() {
    use reins_core::agent::StartOptions;
    let store = MemoryStore::new();
    let setups = Setups::default();
    let agent = per_run_agent(store.clone(), setups.clone(), None);
    let run = agent
        .start_with(
            plain_task(),
            StartOptions::new().with_run(run_id("gated")).with_require([
                "python.test",
                "lint",
                "python.test",
            ]),
        )
        .await
        .unwrap();
    assert_eq!(
        stored_config(&store, run.id()).await["verify"],
        json!({"require": ["lint", "python.test"]})
    );
    assert_eq!(setups.lock().unwrap()[0].2, ["lint", "python.test"]);
    // The agent's own configuration is unchanged.
    assert_eq!(
        serde_json::to_value(agent.run_config()).unwrap()["verify"],
        json!({"require": ["lint"]})
    );
    // A name that is not an evidence name is refused before anything starts.
    let error = agent
        .start_with(
            plain_task(),
            StartOptions::new()
                .with_run(run_id("bad"))
                .with_require(["not a name"]),
        )
        .await
        .unwrap_err();
    assert_eq!(code(&error), "validation_failed");
    assert_eq!(
        error.object().data_member("path").unwrap(),
        "/verify/require"
    );
    assert!(store.load(&run_id("bad")).await.unwrap().is_none());
}

#[tokio::test]
async fn start_config_refuses_another_controller() {
    let store = MemoryStore::new();
    let setups = Setups::default();
    let agent = per_run_agent(store.clone(), setups.clone(), None);
    let mut other = agent.run_config().clone();
    other.controller =
        serde_json::from_value(json!({"kind": "builtin", "name": "repair"})).unwrap();
    let error = agent
        .start_config(plain_task(), other, Some(run_id("other")))
        .await
        .unwrap_err();
    assert_eq!(code(&error), "validation_failed");
    assert_eq!(
        error.object().data_member("path").unwrap(),
        "/config/controller"
    );
    assert!(store.load(&run_id("other")).await.unwrap().is_none());
    assert!(setups.lock().unwrap().is_empty());

    // The agent's own controller with other settings is started as given.
    let mut own = agent.run_config().clone();
    own.verify = None;
    own.controller.options = Some(json!({"style": "given"}).as_object().unwrap().clone());
    let run = agent
        .start_config(plain_task(), own, Some(run_id("own")))
        .await
        .unwrap();
    let result = run.result().await.unwrap();
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    assert_eq!(result.output.unwrap()["options"], json!({"style": "given"}));
}
