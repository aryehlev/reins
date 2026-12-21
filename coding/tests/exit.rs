//! Exit test of the coding loop (offline): a tiny Python repository whose test fails, a
//! disposable workspace, the `reins-tools` toolbox with the check profile `python.test`, and a
//! scripted chat model that searches, reads, applies a wrong patch, gets the real failing test
//! output in the repair message, applies the right patch and ends with a summary. The run
//! completes with a verified diff and passing evidence bound to the candidate revision; the
//! original checkout is byte-identical until the host applies the diff, after which its tests
//! pass. Variants: a host that denies every patch (the patch tool never runs and the run's
//! workspace keeps the bug), and an approval answered by a new engine after the first one shut
//! down (the patch is applied exactly once).

mod support;

use std::fs;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use reins_coding::{require, CodingAgent, CodingAgentBuilder};
use reins_core::agent::{AgentPolicy, Task};
use reins_core::model::ModelProvider;
use reins_core::store::{MemoryStore, Store};
use reins_core::time::ManualClock;
use reins_protocol::common::RunStatus;
use reins_protocol::config::StaticPolicy;
use reins_protocol::host::{ApprovalResponse, PendingRequest};
use reins_protocol::ErrorCode;
use reins_tools::StoreArtifacts;
use serde_json::json;
use support::*;

fn defer_patches() -> AgentPolicy {
    AgentPolicy::Rules(
        serde_json::from_value::<StaticPolicy>(json!({
            "default": "allow",
            "rules": [{"tool": "workspace.apply_patch", "decision": "defer"}]
        }))
        .unwrap(),
    )
}

fn builder(model: Arc<dyn ModelProvider>, repo: &Repo) -> CodingAgentBuilder {
    CodingAgent::builder(model, &repo.state)
        .profile(profile())
        .verify(require(["python.test"]))
        .max_steps(80)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn the_loop_fixes_a_failing_test_after_one_repair() {
    if !python() {
        return;
    }
    let repo = repo(true);
    let before = snapshot(&repo.original);
    assert!(!tests_pass(&repo.original), "the fixture's test must fail");
    let provider = scripted("coder", &fix_script());
    let agent = builder(provider.clone(), &repo).build().await.unwrap();
    assert_eq!(
        agent
            .agent()
            .run_config()
            .verify
            .as_ref()
            .map(|verify| verify
                .require
                .iter()
                .map(|name| name.to_string())
                .collect::<Vec<_>>()),
        Some(vec!["python.test".to_owned()])
    );

    let run = agent.start(Task::new(TASK), &repo.original).await.unwrap();
    let result = run.result().await.unwrap();
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    let output = result.output.clone().unwrap();
    assert_eq!(output["summary"], "Fixed add() to return a + b.");
    assert_eq!(output["attempts"], 2);
    assert_eq!(output["checks"][0]["name"], "python.test");
    assert_eq!(output["checks"][0]["passed"], true);

    // The verified diff and the evidence for exactly its revision.
    assert_eq!(result.diffs.len(), 1);
    let diff = &result.diffs[0];
    let evidence = result
        .evidence
        .iter()
        .filter(|item| item.name.as_str() == "python.test" && item.passed)
        .find(|item| item.revision.as_ref() == Some(&diff.revision));
    assert!(
        evidence.is_some(),
        "passing python.test evidence at the candidate revision {}: {:?}",
        diff.revision,
        result.evidence
    );

    // What the model saw: the baseline failure first, the real failure of the wrong patch in
    // the repair message.
    let requests = requests(&provider);
    assert_eq!(requests.len(), 6);
    let first = last_text(&requests[0]);
    assert!(first.starts_with(TASK));
    assert!(first.contains("AssertionError: -1 != 5"), "{first}");
    let repair = last_text(&requests[4]);
    assert!(repair.contains("attempt 2 of 3"), "{repair}");
    assert!(repair.contains("AssertionError: 6 != 5"), "{repair}");
    assert!(repair.contains("FAIL: test_adds"), "{repair}");
    // The search and the read reached the real workspace.
    let after_search = serde_json::to_string(&requests[1]["messages"]).unwrap();
    assert!(after_search.contains("calc.py"));
    let after_read = serde_json::to_string(&requests[2]["messages"]).unwrap();
    assert!(after_read.contains("return a - b"));

    // The original is unchanged until the host applies the verified diff.
    assert_eq!(snapshot(&repo.original), before);
    let verified = agent.diff(&run, &result).await.unwrap();
    assert_eq!(verified.revision(), Some(diff.revision.as_str()));
    let files: Vec<String> = verified.files().into_iter().map(|file| file.path).collect();
    assert_eq!(files, ["calc.py"]);
    verified.apply_to(&repo.original).unwrap();
    assert_eq!(
        fs::read_to_string(repo.original.join("calc.py")).unwrap(),
        FIXED
    );
    assert!(tests_pass(&repo.original));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn a_host_that_denies_every_patch_changes_nothing() {
    if !python() {
        return;
    }
    let repo = repo(false);
    let before = snapshot(&repo.original);
    let provider = scripted(
        "coder",
        &[
            call("toolu_01", "workspace.apply_patch", json!({"patch": PATCH})),
            // A different patch: an identical call would be refused without asking the host.
            call(
                "toolu_02",
                "workspace.apply_patch",
                json!({"patch": PATCH.replace("a + b", "b + a")}),
            ),
            out("I could not apply the patch.", &[], "end"),
        ],
    );
    // The patch tool counts its executions: a denied call must never reach it.
    let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let executions = Arc::new(AtomicUsize::new(0));
    let agent = builder(provider.clone(), &repo)
        .store(store.clone())
        .policy(defer_patches())
        .tool(Arc::new(Counted::new(
            StoreArtifacts::new(store.clone()),
            executions.clone(),
        )))
        .build()
        .await
        .unwrap();
    let run = agent.start(Task::new(TASK), &repo.original).await.unwrap();
    let mut denied = 0;
    let mut workspace = None;
    let result = loop {
        let result = run.result().await.unwrap();
        if result.status != RunStatus::AwaitingApproval {
            break result;
        }
        for request in &result.pending {
            let PendingRequest::Approval(approval) = request else {
                panic!("only approvals are expected: {request:?}");
            };
            let id = approval
                .workspace
                .as_ref()
                .expect("the patch names its workspace");
            workspace = agent.workspaces().get(run.id(), id);
            run.resolve(
                request.id(),
                ApprovalResponse {
                    reason: Some("not now".into()),
                    ..ApprovalResponse::deny()
                }
                .into(),
            )
            .await
            .unwrap();
            denied += 1;
        }
    };
    assert_eq!(denied, 2);
    assert_eq!(result.status, RunStatus::Failed, "{result:?}");
    let error = result.error.clone().unwrap();
    assert_eq!(error.code, ErrorCode::Blocked);
    assert_eq!(error.data_member("reason"), Some(&json!("denied")));
    assert_eq!(error.data_member("denials"), Some(&json!(2)));
    // The denial reached the model as an error result.
    let requests = requests(&provider);
    assert_eq!(requests.len(), 2);
    assert!(last_text(&requests[1]).contains("error denied"));
    // Nothing changed: the patch never ran, the run's own workspace still has the bug, no diff
    // has content and the original is byte-identical.
    assert_eq!(executions.load(Ordering::SeqCst), 0);
    let workspace = workspace.expect("the run's workspace was open while it waited");
    assert_eq!(
        fs::read_to_string(workspace.path().join("calc.py")).unwrap(),
        fs::read_to_string(repo.original.join("calc.py")).unwrap()
    );
    assert!(fs::read_to_string(workspace.path().join("calc.py"))
        .unwrap()
        .contains("return a - b"));
    for diff in &result.diffs {
        let verified = reins_tools::fetch(agent.agent().engine(), run.id(), diff)
            .await
            .unwrap();
        assert!(verified.files().is_empty(), "{}", verified.text());
    }
    assert_eq!(snapshot(&repo.original), before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn an_approval_answered_after_a_restart_applies_the_patch_once() {
    if !python() {
        return;
    }
    let repo = repo(true);
    let before = snapshot(&repo.original);
    let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let clock = Arc::new(ManualClock::at_example_time());
    let executions = Arc::new(AtomicUsize::new(0));
    let process = |provider: Arc<dyn ModelProvider>| {
        builder(provider, &repo)
            .store(store.clone())
            .clock(clock.clone())
            .policy(defer_patches())
            .tool(Arc::new(Counted::new(
                StoreArtifacts::new(store.clone()),
                executions.clone(),
            )))
    };

    // The first process: baseline check, the model proposes the patch, the policy defers it.
    let first_model = scripted(
        "coder",
        &[call(
            "toolu_01",
            "workspace.apply_patch",
            json!({"patch": PATCH}),
        )],
    );
    let first = process(first_model.clone()).build().await.unwrap();
    let run = first.start(Task::new(TASK), &repo.original).await.unwrap();
    let waiting = run.result().await.unwrap();
    assert_eq!(waiting.status, RunStatus::AwaitingApproval, "{waiting:?}");
    let request = waiting.pending[0].id().clone();
    let id = run.id().clone();
    assert_eq!(executions.load(Ordering::SeqCst), 0);
    // The process stops: its agent shuts down while the run's handle is still held. A run that
    // waits for the host holds no lease, so a second process can take the answer at once: the
    // clock does not move. The stopped process takes no answer any more (it would hold the
    // lease again); nothing ran.
    first.agent().shutdown().await;
    let refused = run
        .resolve(&request, ApprovalResponse::allow().into())
        .await
        .unwrap_err();
    assert_eq!(refused.code(), &ErrorCode::Internal, "{refused:?}");
    assert_eq!(executions.load(Ordering::SeqCst), 0);
    drop((run, first));

    // The second process, over the same store and state directory, receives the answer.
    let second_model = scripted("coder", &[out("Applied the fix.", &[], "end")]);
    let second = process(second_model.clone()).build().await.unwrap();
    let run = second.agent().run(id);
    assert_eq!(
        run.pending().await.unwrap().len(),
        1,
        "the request is durable"
    );
    run.resolve(&request, ApprovalResponse::allow().into())
        .await
        .unwrap();
    let result = run.result().await.unwrap();
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    assert_eq!(
        executions.load(Ordering::SeqCst),
        1,
        "the patch ran exactly once"
    );
    assert_eq!(first_model.calls().len(), 1);
    assert_eq!(second_model.calls().len(), 1);
    assert_eq!(result.output.as_ref().unwrap()["attempts"], 1);

    assert_eq!(snapshot(&repo.original), before);
    let verified = second.diff(&run, &result).await.unwrap();
    verified.apply_to(&repo.original).unwrap();
    assert!(tests_pass(&repo.original));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn detected_tests_choose_the_checks_per_repository() {
    let repo = detectable_repo();
    let check = scripted_python_check();
    let provider = scripted(
        "coder",
        &[
            call("toolu_01", "workspace.apply_patch", json!({"patch": PATCH})),
            out("Fixed.", &[], "end"),
        ],
    );
    let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let agent = CodingAgent::builder(provider.clone(), &repo.state)
        .verify(reins_coding::Verify::detected_tests())
        .tool(Arc::new(check))
        .store(store.clone())
        .max_steps(40)
        .build()
        .await
        .unwrap();
    assert_eq!(
        agent.verify_for(&repo.original).unwrap().names(),
        ["python.test"]
    );
    // No checks are configured on the agent itself: they come with each task.
    assert!(agent.agent().run_config().verify.is_none());
    let run = agent.start(Task::new(TASK), &repo.original).await.unwrap();
    let result = run.result().await.unwrap();
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    assert_eq!(
        result.output.as_ref().unwrap()["checks"][0]["name"],
        "python.test"
    );
    assert!(last_text(&requests(&provider)[0]).contains("1 failed"));
    // The run's configuration requires the detected evidence, and the check travels as the
    // run's controller options (revision 1.4), not in its input.
    let stored = store.load(run.id()).await.unwrap().unwrap();
    assert_eq!(
        stored.record["config"]["verify"]["require"],
        json!(["python.test"])
    );
    assert_eq!(
        stored.record["config"]["controller"]["options"]["checks"],
        json!(["python.test"])
    );
    assert!(stored.record["task"]["input"].get("checks").is_none());
    // The agent's own options are unchanged: the next task starts from them.
    assert_eq!(
        agent
            .agent()
            .run_config()
            .controller
            .options
            .as_ref()
            .unwrap()["checks"],
        json!([])
    );
}

/// A run started before revision 1.4 carried its checks in `input.checks` and had no controller
/// options: the agent's factory falls back to the agent's own options, and the loop still runs
/// the input's checks.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn old_runs_with_input_checks_still_work() {
    let repo = detectable_repo();
    let provider = scripted(
        "coder",
        &[
            call("toolu_01", "workspace.apply_patch", json!({"patch": PATCH})),
            out("Fixed.", &[], "end"),
        ],
    );
    let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let agent = CodingAgent::builder(provider.clone(), &repo.state)
        .verify(reins_coding::Verify::detected_tests())
        .tool(Arc::new(scripted_python_check()))
        .store(store.clone())
        .max_steps(40)
        .build()
        .await
        .unwrap();
    // The configuration and the task as the agent wrote them before revision 1.4.
    let mut config = agent.agent().run_config().clone();
    config.controller.options = None;
    config.verify = Some(reins_protocol::config::Verify {
        require: vec![reins_protocol::Name::new("python.test").unwrap()],
    });
    let mut task = Task::new(TASK);
    task.input = json!({"checks": ["python.test"]});
    task.workspace = Some(reins_tools::DirWorkspaces::spec(
        reins_protocol::common::WorkspaceKind::Disposable,
        &repo.original,
        vec![
            reins_protocol::common::EffectClass::FsRead,
            reins_protocol::common::EffectClass::FsWrite,
            reins_protocol::common::EffectClass::Exec,
        ],
    ));
    let run = agent
        .agent()
        .start_config(task, config, None)
        .await
        .unwrap();
    let result = run.result().await.unwrap();
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    assert_eq!(
        result.output.as_ref().unwrap()["checks"][0]["name"],
        "python.test"
    );
    // The baseline ran the input's check before the first model call.
    assert!(last_text(&requests(&provider)[0]).contains("1 failed"));
    let stored = store.load(run.id()).await.unwrap().unwrap();
    assert!(stored.record["config"]["controller"]
        .get("options")
        .is_none());
}

/// A repository whose marker file makes reins-tools detect the Python project (`python.test`).
fn detectable_repo() -> Repo {
    let repo = repo(false);
    fs::write(
        repo.original.join("pyproject.toml"),
        "[project]\nname = \"calc\"\n",
    )
    .unwrap();
    repo
}

/// A `check` of our own with the real tool's specification: the baseline fails, the check after
/// the attempt passes (no test runner needed).
fn scripted_python_check() -> reins_core::tool::ScriptedTool {
    use reins_core::tool::{ScriptedTool, Tool, ToolOutput};
    use reins_protocol::Name;
    use reins_tools::{CheckTool, Executor};

    let mut spec = CheckTool::new(Arc::new(Executor::new())).spec();
    spec.output_schema = None;
    let name = Name::new("python.test").unwrap();
    ScriptedTool::with_spec(spec)
        .then(ToolOutput::new(json!({"passed": false})).with_evidence(
            name.clone(),
            false,
            Some("1 failed"),
        ))
        .then(ToolOutput::new(json!({"passed": true})).with_evidence(name, true, Some("2 passed")))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_detecting_preset_given_to_the_loop_moves_to_the_agent() {
    // Repair::verify(Verify::detected_tests()) alone cannot build a loop (the loop does not know
    // the task's repository); given to the agent's loop it works as if given to the agent.
    let repo = detectable_repo();
    let provider = scripted(
        "coder",
        &[
            call("toolu_01", "workspace.apply_patch", json!({"patch": PATCH})),
            out("Fixed.", &[], "end"),
        ],
    );
    let agent = CodingAgent::builder(provider.clone(), &repo.state)
        .repair(reins_coding::Repair::new().verify(reins_coding::Verify::detected_tests()))
        .tool(Arc::new(scripted_python_check()))
        .max_steps(40)
        .build()
        .await
        .unwrap();
    assert_eq!(
        agent.verify_for(&repo.original).unwrap().names(),
        ["python.test"]
    );
    let run = agent.start(Task::new(TASK), &repo.original).await.unwrap();
    let result = run.result().await.unwrap();
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    assert_eq!(
        result.output.as_ref().unwrap()["checks"][0]["name"],
        "python.test"
    );
    assert!(last_text(&requests(&provider)[0]).contains("1 failed"));

    // The checks of the loop add to the agent's preset, whatever the order of the calls.
    let agent = CodingAgent::builder(provider, &repo.state)
        .repair(reins_coding::Repair::new().verify(reins_coding::Verify::detected_tests()))
        .verify(reins_coding::require(["lint"]))
        .tool(Arc::new(scripted_python_check()))
        .build()
        .await
        .unwrap();
    assert_eq!(
        agent.verify_for(&repo.original).unwrap().names(),
        ["lint", "python.test"]
    );
}
