//! The read-only reviewer: through the same Agent/Engine API and toolbox as the coding loop
//! (a planted bug and its diff; a submission with a wrong line, corrected; a review `from` a
//! revision of another run, which fails), and as a pure state machine through direct decide
//! calls (every other branch).

mod support;

use std::sync::Arc;

use reins_coding::review::{submission_schema, MAX_REMINDERS, REMINDER};
use reins_coding::{Review, ReviewAgent, ReviewLoop, Schema, SUBMIT};
use reins_core::agent::{AgentPolicy, Task};
use reins_core::controller::DecideCall;
use reins_core::tool::{ScriptedTool, Tool};
use reins_protocol::common::{EffectClass, RunStatus, ToolSpec};
use reins_protocol::config::StaticPolicy;
use reins_protocol::controller::{Action, ControllerEvent, ToolOutput};
use reins_protocol::ident::Id;
use reins_protocol::schema::{CompiledSchema, Definition};
use reins_protocol::{ErrorCode, ErrorObject, Name};
use reins_tools::tools::ApplyPatch;
use serde_json::{json, Map, Value};
use support::*;

/// The diff under review: it introduced the bug.
const CHANGES: &str = "--- a/calc.py\n+++ b/calc.py\n@@ -1,2 +1,2 @@\n def add(a, b):\n-    return a + b\n+    return a - b\n";

fn finding(line: u64) -> Value {
    json!({
        "path": "calc.py",
        "line": line,
        "severity": "major",
        "title": "add() subtracts",
        "detail": "add(2, 3) returns -1: the change replaced + with -.",
        "suggestion": "Return a + b."
    })
}

fn submit(id: &str, findings: Vec<Value>) -> Value {
    call(
        id,
        SUBMIT,
        json!({"summary": "The change breaks add().", "findings": findings}),
    )
}

fn started_tools(events: &[Value]) -> Vec<String> {
    events
        .iter()
        .filter(|event| event["type"] == "tool.started")
        .map(|event| event["tool"].as_str().unwrap_or_default().to_owned())
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_reviewer_reports_a_planted_bug_with_a_corrected_location() {
    let repo = repo(true);
    let before = snapshot(&repo.original);
    let provider = scripted(
        "reviewer",
        &[
            call("r1", "workspace.read", json!({"path": "calc.py"})),
            call("r2", "workspace.apply_patch", json!({"patch": PATCH})),
            submit("r3", vec![finding(7)]),
            submit("r4", vec![finding(2)]),
        ],
    );
    let agent = ReviewAgent::builder(provider.clone(), &repo.state)
        .max_steps(40)
        .build()
        .await
        .unwrap();
    let config = agent.agent().run_config();
    assert_eq!(config.grants, Some(vec![EffectClass::FsRead]));
    let offered: Vec<String> = config
        .tools
        .as_ref()
        .unwrap()
        .iter()
        .map(|name| name.to_string())
        .collect();
    assert_eq!(
        offered,
        [
            "workspace.read",
            "workspace.list",
            "workspace.search",
            "workspace.diff"
        ]
    );

    let task = Task {
        input: json!({"changes": CHANGES}),
        ..Task::new("Review this change to calc.py.")
    };
    let run = agent.start(task, &repo.original).await.unwrap();
    let result = run.result().await.unwrap();
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    let output = result.output.clone().unwrap();
    Schema::ReviewOutput.validate(&output, "output").unwrap();
    assert_eq!(output["findings"], json!([finding(2)]));
    assert_eq!(output["unverified"], json!([]));
    assert_eq!(output["summary"], "The change breaks add().");

    let requests = requests(&provider);
    assert_eq!(requests.len(), 4);
    let first = last_text(&requests[0]);
    assert!(first.contains("<changes>\n--- a/calc.py"), "{first}");
    let tools: Vec<&str> = requests[0]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        tools,
        [
            "workspace.read",
            "workspace.list",
            "workspace.search",
            "workspace.diff",
            SUBMIT
        ]
    );
    // The patch the model proposed was answered locally.
    let refused = last_text(&requests[2]);
    assert!(
        refused.contains(
            "there is no tool named \"workspace.apply_patch\" here; this reviewer is read-only"
        ),
        "{refused}"
    );
    // The wrong line came back as an error to correct.
    let correction = last_text(&requests[3]);
    assert!(
        correction.contains("line 7 is past the end of the file (2 lines)"),
        "{correction}"
    );

    // Only fs.read tools ran: the model's read and one location check per submission.
    let events = events(agent.agent().engine(), run.id()).await;
    assert_eq!(
        started_tools(&events),
        ["workspace.read", "workspace.read", "workspace.read"]
    );
    assert!(events
        .iter()
        .all(|event| event["tool"] != "workspace.apply_patch"));
    assert_eq!(snapshot(&repo.original), before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_reviewer_allowed_to_write_is_still_stopped_by_the_grants() {
    let repo = repo(false);
    let before = snapshot(&repo.original);
    let provider = scripted(
        "reviewer",
        &[
            call("r1", "workspace.apply_patch", json!({"patch": PATCH})),
            submit("r2", vec![]),
        ],
    );
    let allow_all = AgentPolicy::Rules(
        serde_json::from_value::<StaticPolicy>(json!({"default": "allow"})).unwrap(),
    );
    let agent = ReviewAgent::builder(provider.clone(), &repo.state)
        .tool(Arc::new(ApplyPatch::new(None)))
        // Unsafe on purpose: the controller offers a writing tool and the policy allows all.
        .review(
            Review::new()
                .offer(["workspace.read", "workspace.apply_patch"])
                .allow_effects(&[EffectClass::FsWrite]),
        )
        .policy(allow_all)
        .max_steps(20)
        .build()
        .await
        .unwrap();
    let run = agent
        .start(Task::new("Review calc.py."), &repo.original)
        .await
        .unwrap();
    let result = run.result().await.unwrap();
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    let denied = last_text(&requests(&provider)[1]);
    assert!(denied.contains("error denied"), "{denied}");
    assert!(
        denied.contains("grants"),
        "the grants stop it, not the policy: {denied}"
    );
    let events = events(agent.agent().engine(), run.id()).await;
    assert!(started_tools(&events).is_empty(), "nothing ran: {events:?}");
    assert_eq!(snapshot(&repo.original), before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_review_from_the_base_revision_of_another_run_shows_its_change() {
    // The host applies the coding run's verified diff and asks for a review of what changed
    // since the coding run's base. Since revision 1.4 the runs of one state directory over the
    // same root share their revisions, so the reviewer's run reaches the coding run's base and
    // shows the change (before, this failed with not_found: revisions were stored per run).
    let repo = repo(false);
    let coder = scripted(
        "coder",
        &[
            call("c1", "workspace.apply_patch", json!({"patch": PATCH})),
            out("Fixed.", &[], "end"),
        ],
    );
    let coding = reins_coding::CodingAgent::builder(coder, &repo.state)
        .max_steps(20)
        .build()
        .await
        .unwrap();
    let run = coding
        .start(Task::new("Fix add()."), &repo.original)
        .await
        .unwrap();
    let result = run.result().await.unwrap();
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    let base = result.diffs[0].base_revision.to_string();
    coding
        .diff(&run, &result)
        .await
        .unwrap()
        .apply_to(&repo.original)
        .unwrap();

    let provider = scripted("reviewer", &[submit("r1", vec![finding(2)])]);
    let agent = ReviewAgent::builder(provider.clone(), &repo.state)
        .max_steps(20)
        .build()
        .await
        .unwrap();
    let task = Task {
        input: json!({"from": base}),
        ..Task::new("Review the fix.")
    };
    let run = agent.start(task, &repo.original).await.unwrap();
    let result = run.result().await.unwrap();
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    assert_eq!(result.output.unwrap()["findings"], json!([finding(2)]));
    // The first request holds the change since the coding run's base: the applied patch.
    let sent = requests(&provider);
    assert_eq!(sent.len(), 1);
    let first = last_text(&sent[0]);
    assert!(first.contains("--- a/calc.py"), "{first}");
    assert!(
        first.contains("-    return a - b\n+    return a + b"),
        "{first}"
    );
    // A revision of no run over this root still fails before the model is called.
    let provider = scripted("reviewer", &[submit("r1", vec![])]);
    let agent = ReviewAgent::builder(provider.clone(), &repo.state)
        .max_steps(20)
        .build()
        .await
        .unwrap();
    let unknown = reins_core::testing::revision_of_files(&[("calc.py", "unrelated\n")]);
    let task = Task {
        input: json!({"from": unknown.as_str()}),
        ..Task::new("Review the fix.")
    };
    let run = agent.start(task, &repo.original).await.unwrap();
    let result = run.result().await.unwrap();
    assert_eq!(result.status, RunStatus::Failed, "{result:?}");
    let error = result.error.unwrap();
    assert_eq!(error.code, ErrorCode::NotFound, "{error:?}");
    assert_eq!(error.data_member("path"), Some(&json!("/from")));
    assert!(
        error.message.contains(unknown.as_str()),
        "{}",
        error.message
    );
    assert!(requests(&provider).is_empty(), "the model was never called");
}

// ---------------------------------------------------------------------------------------------
// Direct decide calls

fn spec(name: &str, effects: Vec<EffectClass>) -> ToolSpec {
    ScriptedTool::new(name, effects, true).spec()
}

fn read_only_specs() -> Vec<ToolSpec> {
    vec![
        spec("workspace.read", vec![EffectClass::FsRead]),
        spec("workspace.list", vec![EffectClass::FsRead]),
        spec("workspace.diff", vec![EffectClass::FsRead]),
    ]
}

struct Driver {
    lp: ReviewLoop,
    input: Value,
    state: Map<String, Value>,
    revision: u64,
}

impl Driver {
    fn new(review: Review, input: Value) -> Self {
        Self {
            lp: review.build_loop().unwrap(),
            input,
            state: Map::new(),
            revision: 0,
        }
    }

    fn step(&mut self, event: ControllerEvent) -> Action {
        let call = DecideCall {
            id: Id::new(format!("run_1/{}", self.revision)).unwrap(),
            run: Id::new("run_1").unwrap(),
            revision: self.revision,
            controller: None,
            input: self.input.clone(),
            state: self.state.clone(),
            event,
            signals: None,
            budget: None,
        };
        let decision = self.lp.decide_now(&call).unwrap();
        match &decision.action {
            Action::Model { args, .. } => {
                Definition::CHAT_REQUEST
                    .validate(&Value::Object(args.clone()))
                    .unwrap();
            }
            Action::Finish {
                output: Some(output),
                ..
            } => Schema::ReviewOutput.validate(output, "output").unwrap(),
            _ => {}
        }
        self.state = decision.state;
        self.revision += 1;
        decision.action
    }
}

fn model(value: Value) -> ControllerEvent {
    ControllerEvent::Model {
        name: Name::new("reviewer").unwrap(),
        result: Ok(value),
    }
}

fn read_result(total_lines: u64) -> ControllerEvent {
    ControllerEvent::Tool {
        name: Name::new("workspace.read").unwrap(),
        result: Ok(ToolOutput {
            value: json!({"path": "calc.py", "encoding": "utf-8", "content": "def add(a, b):\n", "truncated": true, "total_lines": total_lines, "start_line": 1, "end_line": 1}),
            evidence: None,
        }),
    }
}

fn tool_of(action: &Action) -> (String, Value) {
    match action {
        Action::Tool { name, args, .. } => (name.to_string(), Value::Object(args.clone())),
        other => panic!("expected a tool action, got {other:?}"),
    }
}

fn last_of(action: &Action) -> String {
    match action {
        Action::Model { args, .. } => last_text(args),
        other => panic!("expected a model action, got {other:?}"),
    }
}

fn failure(action: &Action) -> ErrorObject {
    match action {
        Action::Fail { error } => error.clone(),
        other => panic!("expected fail, got {other:?}"),
    }
}

fn finished(action: &Action) -> Value {
    match action {
        Action::Finish {
            output: Some(output),
            ..
        } => output.clone(),
        other => panic!("expected finish, got {other:?}"),
    }
}

fn reviewer() -> Review {
    Review::new().tools(&read_only_specs())
}

fn input() -> Value {
    json!({"task": "Review the change."})
}

#[test]
fn from_starts_with_a_diff_of_the_workspace() {
    let mut driver = Driver::new(reviewer(), json!({"task": "Review.", "from": "rev_base"}));
    let (name, args) = tool_of(&driver.step(ControllerEvent::Start));
    assert_eq!(name, "workspace.diff");
    assert_eq!(args, json!({"from": "rev_base"}));
    let action = driver.step(ControllerEvent::Tool {
        name: Name::new("workspace.diff").unwrap(),
        result: Ok(ToolOutput {
            value: json!({"text": CHANGES, "files": ["calc.py"]}),
            evidence: None,
        }),
    });
    assert!(last_of(&action).contains("<changes>\n--- a/calc.py"));
}

#[test]
fn findings_that_stay_invalid_move_to_unverified() {
    let mut driver = Driver::new(reviewer().max_corrections(1), input());
    driver.step(ControllerEvent::Start);
    let mut ghost = finding(1);
    ghost["path"] = json!("ghost.py");
    let (name, args) = tool_of(&driver.step(model(submit("s1", vec![finding(9), ghost.clone()]))));
    assert_eq!(name, "workspace.read");
    assert_eq!(
        args,
        json!({"path": "calc.py", "start_line": 1, "end_line": 1})
    );
    let (_, args) = tool_of(&driver.step(read_result(2)));
    assert_eq!(args["path"], "ghost.py");
    let action = driver.step(ControllerEvent::Tool {
        name: Name::new("workspace.read").unwrap(),
        result: Err(ErrorObject::new(ErrorCode::NotFound, "no such file")),
    });
    let correction = last_of(&action);
    assert!(
        correction.contains("2 of 2 findings have invalid locations"),
        "{correction}"
    );
    assert!(correction.contains("the file does not exist in the workspace"));
    // The second submission is the last correction round: what is still invalid is kept, as
    // unverified, with the problem.
    driver.step(model(submit("s2", vec![finding(2), ghost.clone()])));
    driver.step(read_result(2));
    let output = finished(&driver.step(ControllerEvent::Tool {
        name: Name::new("workspace.read").unwrap(),
        result: Err(ErrorObject::new(ErrorCode::NotFound, "no such file")),
    }));
    assert_eq!(output["findings"], json!([finding(2)]));
    let mut unverified = ghost;
    unverified["problem"] = json!("the file does not exist in the workspace");
    assert_eq!(output["unverified"], json!([unverified]));
}

#[test]
fn a_submission_that_breaks_the_schema_is_corrected_or_fails() {
    let mut driver = Driver::new(reviewer().max_corrections(1), input());
    driver.step(ControllerEvent::Start);
    let bad = call(
        "s1",
        SUBMIT,
        json!({"findings": [{"path": "calc.py", "line": 0}]}),
    );
    let action = driver.step(model(bad.clone()));
    let correction = last_of(&action);
    assert!(
        correction.contains("does not match the schema of review.submit"),
        "{correction}"
    );
    let error = failure(&driver.step(model(bad)));
    assert_eq!(error.code, ErrorCode::Blocked);
    assert_eq!(
        error.data_member("reason"),
        Some(&json!("invalid_submission"))
    );
}

#[test]
fn an_empty_submission_finishes_without_reads() {
    let mut driver = Driver::new(reviewer(), input());
    driver.step(ControllerEvent::Start);
    let output = finished(&driver.step(model(submit("s1", vec![]))));
    assert_eq!(
        output,
        json!({"summary": "The change breaks add().", "findings": [], "unverified": []})
    );
}

#[test]
fn a_reviewer_that_never_submits_is_reminded_then_fails() {
    let mut driver = Driver::new(reviewer(), input());
    driver.step(ControllerEvent::Start);
    for _ in 0..MAX_REMINDERS {
        let action = driver.step(model(out("Looks fine to me.", &[], "end")));
        assert_eq!(last_of(&action), REMINDER);
    }
    let error = failure(&driver.step(model(out("Looks fine.", &[], "end"))));
    assert_eq!(error.code, ErrorCode::Blocked);
    assert_eq!(
        error.data_member("reason"),
        Some(&json!("no_findings_submitted"))
    );
}

#[test]
fn refusal_and_max_turns_fail_blocked() {
    let mut driver = Driver::new(reviewer(), input());
    driver.step(ControllerEvent::Start);
    let error = failure(&driver.step(model(out("No.", &[], "refusal"))));
    assert_eq!(error.data_member("reason"), Some(&json!("refusal")));

    let mut driver = Driver::new(reviewer().max_turns(1), input());
    driver.step(ControllerEvent::Start);
    let (name, _) = tool_of(&driver.step(model(call("l", "workspace.list", json!({})))));
    assert_eq!(name, "workspace.list");
    // The turn limit applies at the next model call.
    let error = failure(&driver.step(ControllerEvent::Tool {
        name: Name::new("workspace.list").unwrap(),
        result: Ok(ToolOutput {
            value: json!({"entries": []}),
            evidence: None,
        }),
    }));
    assert_eq!(error.code, ErrorCode::Blocked);
    assert_eq!(error.data_member("reason"), Some(&json!("max_turns")));
}

#[test]
fn the_submit_tool_carries_the_findings_schema() {
    let schema = submission_schema();
    let compiled = CompiledSchema::compile(schema).unwrap();
    assert!(compiled.is_valid(&json!({"summary": "s", "findings": [finding(2)]})));
    assert!(!compiled.is_valid(&json!({"summary": "s", "findings": [{"path": "a"}]})));
    let mut severe = finding(2);
    severe["severity"] = json!("catastrophic");
    assert!(!compiled.is_valid(&json!({"summary": "s", "findings": [severe]})));
    assert!(schema.get("$defs").is_none(), "the schema stands alone");
}

#[test]
fn building_refuses_tools_that_are_not_read_only() {
    let mut specs = read_only_specs();
    specs.push(spec(
        "workspace.apply_patch",
        vec![EffectClass::FsRead, EffectClass::FsWrite],
    ));
    let error = Review::new()
        .tools(&specs)
        .offer(["workspace.read", "workspace.apply_patch"])
        .build_loop()
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::ValidationFailed);
    assert_eq!(error.data_member("path"), Some(&json!("/tools/1")));
    assert!(error.message.contains("fs.write"));
    // allow_effects lifts it (unsafe, documented).
    Review::new()
        .tools(&specs)
        .offer(["workspace.read", "workspace.apply_patch"])
        .allow_effects(&[EffectClass::FsWrite])
        .build_loop()
        .unwrap();
    // The reviewer needs workspace.read to check locations, and cannot offer its own pseudo-tool.
    assert!(Review::new().build_loop().is_err());
    let error = Review::new()
        .tools(&specs)
        .offer([SUBMIT])
        .build_loop()
        .unwrap_err();
    assert_eq!(error.data_member("path"), Some(&json!("/tools/0")));
}

#[test]
fn only_known_default_tools_are_offered() {
    let lp = Review::new()
        .tools(&[
            spec("workspace.read", vec![EffectClass::FsRead]),
            spec("check", vec![EffectClass::FsRead, EffectClass::Exec]),
        ])
        .build_loop()
        .unwrap();
    // check is not among the default tools, so it is simply not offered.
    assert_eq!(lp.offered(), ["workspace.read"]);
    assert!(lp.system().contains(SUBMIT));
}
