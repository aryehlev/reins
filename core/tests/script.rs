//! The script controller: a repair loop written as straight-line code behaves exactly like the
//! hand-written decide function of the reference controller `repair`; a script spawns and joins
//! child runs, and answers the input an MCP tool asks for.

mod support;

use std::sync::{Arc, Mutex};

use reins_core::controller::{Controller, DecideCall, FnController};
use reins_core::reference::Repair;
use reins_core::script::{self, ScriptContext};
use reins_core::tool::{ScriptedTool, ToolOutput};
use reins_core::wire::{MessageKind, SchemaCheck, Tap};
use reins_protocol::capability::Capability;
use reins_protocol::common::{RunStatus, TerminalStatus};
use reins_protocol::controller::{
    Action, ChildResult, ChildSpec, ControllerEvent, DecideRequest, Joined, Spawned, SpawnedChild,
};
use reins_protocol::host::{ApprovalResponse, ResolveResponse, ResultResult};
use reins_protocol::ident::RunId;
use reins_protocol::{ErrorCode, ErrorObject};
use serde_json::{json, Map, Value};
use support::*;

/// The `repair` loop as a script.
fn repair_script() -> script::ScriptController {
    script::controller(|ctx: ScriptContext| async move {
        let task = ctx.task()["task"].clone();
        let max_attempts = ctx.task()["max_attempts"].as_i64().unwrap_or(1);
        let mut args = json!({"task": task});
        let mut attempt = 1;
        loop {
            let proposal = match ctx.model("coder", args).await {
                Ok(value) => value,
                Err(error) => return ctx.blocked("model action failed", json!({"cause": error})),
            };
            let patch = proposal["patch"].clone();
            let report = match ctx.tool("check_patch", json!({"patch": patch})).await {
                Ok(report) => report,
                Err(error) => return ctx.blocked("tool action failed", json!({"cause": error})),
            };
            if report.value["passed"] == true {
                return ctx.success(json!({"patch": patch, "attempts": attempt}));
            }
            let failure = report.value["failure"].clone();
            if attempt < max_attempts {
                attempt += 1;
                args = json!({"task": task, "feedback": failure});
                continue;
            }
            return ctx.blocked(
                &format!("check_patch still fails after {attempt} attempts"),
                json!({"failure": failure}),
            );
        }
    })
}

#[derive(Default)]
struct Actions {
    check: SchemaCheck,
    replies: Mutex<Vec<Value>>,
}

impl Tap for Actions {
    fn message(&self, kind: MessageKind, message: &Value) {
        self.check.message(kind, message);
        if kind == MessageKind::DecideReply {
            let mut reply = message.clone();
            reply.as_object_mut().unwrap().remove("state");
            self.replies.lock().unwrap().push(reply);
        }
    }
}

const FAILURE: &str = "test_empty_input: expected '' but got '!'";

/// Run the repair scenario `name` with `controller`; the replies without state, the events and
/// the result.
async fn scenario(
    name: &str,
    controller: Arc<dyn Controller>,
    allow: bool,
) -> (Vec<Value>, Vec<Value>, ResultResult) {
    let harness = Harness::new();
    let actions = Arc::new(Actions::default());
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
    let engine = harness
        .builder()
        .tap(actions.clone())
        .controller("repair", controller)
        .model_provider(
            "scripted",
            provider(&[
                ("coder", json!({"patch": FIRST_PATCH})),
                ("coder", json!({"patch": SECOND_PATCH})),
            ]),
        )
        .tool(tool(check))
        .build()
        .unwrap();
    let config = config(json!({
        "version": 1,
        "controller": {"kind": "builtin", "name": "repair"},
        "models": {"coder": {"provider": "scripted"}},
        "tools": ["check_patch"],
        "policy": {"default": "deny", "rules": [{"tool": "check_patch", "paths": ["shout.py"], "decision": "defer"}]},
        "verify": {"require": ["check_patch"]},
        "grants": ["fs.read", "exec"]
    }));
    let max_attempts = if name == "repair-blocked" { 1 } else { 2 };
    let input = json!({"task": TASK, "max_attempts": max_attempts});
    let run = engine
        .start(start_params(
            name,
            input,
            Some(shout_workspace(&all_grants())),
            config,
        ))
        .await
        .unwrap()
        .run;
    let result = loop {
        let result = settle(&engine, &run).await;
        if result.status.is_final() {
            break result;
        }
        for pending in &result.pending {
            let response = if allow {
                ApprovalResponse::allow()
            } else {
                ApprovalResponse::deny()
            };
            engine
                .resolve(&run, pending.id(), ResolveResponse::Approval(response))
                .await
                .unwrap();
        }
    };
    actions.check.assert_clean();
    let replies = actions.replies.lock().unwrap().clone();
    (replies, all_events(&engine, &run).await, result)
}

#[tokio::test]
async fn the_script_decides_like_the_hand_written_controller() {
    for (name, allow, status) in [
        ("repair", true, RunStatus::Completed),
        ("repair-blocked", true, RunStatus::Failed),
        ("repair-denied", false, RunStatus::Failed),
    ] {
        let script = repair_script();
        // The hand-written controller, with the same capabilities so that the runs are
        // comparable member for member.
        let capabilities = script.capabilities();
        let by_hand =
            FnController::new(|call| Repair::decide_now(&call)).with_capabilities(capabilities);
        let (script_replies, script_events, script_result) =
            scenario(name, Arc::new(script), allow).await;
        let (hand_replies, hand_events, hand_result) =
            scenario(name, Arc::new(by_hand), allow).await;

        assert_eq!(script_result.status, status, "{name}");
        assert_eq!(
            script_replies, hand_replies,
            "{name}: the same actions, in the same order"
        );
        assert_eq!(script_events, hand_events, "{name}: the same event log");
        assert_eq!(
            serde_json::to_value(&script_result).unwrap(),
            serde_json::to_value(&hand_result).unwrap(),
            "{name}: the same result"
        );
    }
}

#[tokio::test]
async fn a_script_survives_a_new_engine_while_it_waits_for_an_approval() {
    // The journal lives in the controller state, so a second engine continues where the first
    // stopped, without re-running any effect.
    let harness = Harness::new();
    let patch = Counting::new(apply_patch_tool());
    let script = || {
        script::controller(|ctx: ScriptContext| async move {
            let proposal = ctx
                .model("coder", json!({"task": ctx.task()["task"]}))
                .await?;
            ctx.emit(
                "x_proposed",
                Some(json!({"bytes": proposal["patch"].as_str().map(str::len)})),
            );
            let applied = ctx
                .tool("apply_patch", json!({"patch": proposal["patch"]}))
                .await?;
            ctx.checkpoint(Some("applied")).await?;
            ctx.success(json!({"revision": applied.value["revision"]}))
        })
    };
    let model = provider(&[("coder", json!({"patch": SECOND_PATCH}))]);
    let build = || {
        harness
            .builder()
            .controller("scripted", controller(script()))
            .model_provider("scripted", model.clone())
            .tool(tool(patch.share()))
            .build()
            .unwrap()
    };
    let config = config(json!({
        "version": 1, "controller": {"kind": "builtin", "name": "scripted"}, "models": {"coder": {"provider": "scripted"}},
        "tools": ["apply_patch"], "policy": {"default": "defer"}, "grants": ["fs.read", "fs.write"]
    }));
    let first = build();
    let run = first
        .start(start_params(
            "script",
            json!({"task": TASK}),
            Some(shout_workspace(&all_grants())),
            config,
        ))
        .await
        .unwrap()
        .run;
    let waiting = settle(&first, &run).await;
    assert_eq!(waiting.status, RunStatus::AwaitingApproval);
    first.shutdown().await;

    let second = build();
    second
        .resolve(
            &run,
            waiting.pending[0].id(),
            ResolveResponse::Approval(ApprovalResponse::allow()),
        )
        .await
        .unwrap();
    let result = ended(&second, &run).await;
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    assert_eq!(
        result.output,
        Some(json!({"revision": shout_revision(SECOND_PATCHED)}))
    );
    assert_eq!(patch.executions(), 1);
    assert_eq!(
        model.calls().len(),
        1,
        "the model output came from the journal, not from a second call"
    );
    let events = all_events(&second, &run).await;
    assert_eq!(
        count(&events, "custom"),
        1,
        "the emit was published once, not on every replay: {:?}",
        types(&events)
    );
    assert_eq!(count(&events, "checkpoint.saved"), 1);
    harness.check.assert_clean();
}

// ---------------------------------------------------------------------------------------------
// Child runs and the input loop of MCP tools, decided call by call (sections 6.8.8 and 6.8.9).
// The engine that runs children is not needed: the events are the ones a runtime sends.

/// A run of a script controller fed one event at a time, as the engine would.
struct Drive {
    controller: script::ScriptController,
    state: Map<String, Value>,
    revision: u64,
}

impl Drive {
    fn new(controller: script::ScriptController) -> Self {
        Self {
            controller,
            state: Map::new(),
            revision: 0,
        }
    }

    /// The decision for `event`; the next call continues from its state.
    fn next(&mut self, event: ControllerEvent) -> Result<Action, ErrorObject> {
        let request = DecideRequest::new(
            format!("kids/{}", self.revision).parse().unwrap(),
            "kids".parse().unwrap(),
            json!({}),
            self.state.clone(),
            event,
        );
        let decision = self
            .controller
            .decide_now(&DecideCall::from_request(request, self.revision))?;
        self.state = decision.state;
        self.revision += 1;
        Ok(decision.action)
    }
}

fn child(key: &str) -> ChildSpec {
    ChildSpec {
        key: key.parse().unwrap(),
        controller: None,
        input: json!({"part": key}),
        budget: None,
        grants: None,
    }
}

fn result(key: &str, status: TerminalStatus, output: Option<Value>) -> ChildResult {
    ChildResult {
        key: key.parse().unwrap(),
        run: format!("kids/0/{key}").parse().unwrap(),
        status,
        output,
        diffs: Vec::new(),
        evidence: Vec::new(),
        error: (status != TerminalStatus::Completed)
            .then(|| ErrorObject::new(ErrorCode::Blocked, "gave up")),
    }
}

fn spawned(keys: &[&str]) -> ControllerEvent {
    let children = keys
        .iter()
        .map(|key| SpawnedChild {
            key: key.parse().unwrap(),
            run: format!("kids/0/{key}").parse().unwrap(),
        })
        .collect();
    ControllerEvent::Spawn {
        result: Ok(Spawned { children }),
    }
}

fn joined(children: Vec<ChildResult>) -> ControllerEvent {
    ControllerEvent::Join {
        result: Ok(Joined { children }),
    }
}

fn reason(error: &ErrorObject) -> Option<&str> {
    error.data.as_ref()?.get("reason")?.as_str()
}

/// Spawn two children, join the first by the run ID the spawn returned, then the rest.
fn fan_out() -> script::ScriptController {
    script::controller(|ctx: ScriptContext| async move {
        let spawned = ctx.spawn(vec![child("lexer"), child("parser")]).await?;
        let first = ctx.join(Some(vec![spawned[0].run.clone()])).await?;
        let rest = ctx.join(None).await?;
        ctx.success(json!({
            "runs": spawned.iter().map(|child| child.run.as_str()).collect::<Vec<_>>(),
            "first": {"status": first[0].status, "output": first[0].output},
            "rest": rest.iter().map(|child| child.key.as_str()).collect::<Vec<_>>(),
        }))
    })
}

#[test]
fn a_script_spawns_and_joins() {
    let script = fan_out();
    assert!(
        script.capabilities().contains(Capability::Children),
        "a script controller negotiates children"
    );
    let mut drive = Drive::new(script);
    let action = drive.next(ControllerEvent::Start).unwrap();
    assert_eq!(
        action,
        Action::Spawn {
            children: vec![child("lexer"), child("parser")]
        }
    );
    assert_eq!(
        drive.state["pending"],
        json!({"type": "spawn", "args": script::action_digest(&action).unwrap()})
    );
    let action = drive.next(spawned(&["lexer", "parser"])).unwrap();
    assert_eq!(
        action,
        Action::Join {
            runs: Some(vec!["kids/0/lexer".parse().unwrap()])
        },
        "the run ID came from the spawn's entry"
    );
    let action = drive
        .next(joined(vec![result(
            "lexer",
            TerminalStatus::Completed,
            Some(json!({"tokens": 3})),
        )]))
        .unwrap();
    assert_eq!(action, Action::Join { runs: None });
    assert_eq!(
        drive.state["pending"],
        json!({"type": "join", "args": script::action_digest(&action).unwrap()})
    );
    let action = drive
        .next(joined(vec![result("parser", TerminalStatus::Failed, None)]))
        .unwrap();
    assert_eq!(
        action,
        Action::Finish {
            output: Some(json!({
                "runs": ["kids/0/lexer", "kids/0/parser"],
                "first": {"status": "completed", "output": {"tokens": 3}},
                "rest": ["parser"],
            })),
            workspace: None,
        }
    );
    let journal = drive.state["journal"].as_array().unwrap();
    let kinds: Vec<_> = journal.iter().map(|entry| entry["type"].clone()).collect();
    assert_eq!(kinds, [json!("spawn"), json!("join"), json!("join")]);
    assert!(journal.iter().all(|entry| entry.get("name").is_none()));
    assert_eq!(
        journal[0]["value"]["children"][1]["run"], "kids/0/parser",
        "the entry is the spawn event with args"
    );
    assert!(drive.state.get("pending").is_none());
}

#[test]
fn a_changed_spawn_is_not_deterministic_on_replay() {
    let mut drive = Drive::new(fan_out());
    drive.next(ControllerEvent::Start).unwrap();
    drive.next(spawned(&["lexer", "parser"])).unwrap();
    // The same journal, replayed by a script that spawns other children.
    drive.controller = script::controller(|ctx: ScriptContext| async move {
        ctx.spawn(vec![child("lexer")]).await?;
        ctx.join(None).await?;
        ctx.success(Value::Null)
    });
    let error = drive.next(joined(Vec::new())).unwrap_err();
    assert_eq!(reason(&error), Some("not_deterministic"), "{error:?}");
    assert_eq!(error.data.as_ref().unwrap()["step"], 0);
}

#[test]
fn a_refused_spawn_is_an_error_the_script_handles() {
    let mut drive = Drive::new(script::controller(|ctx: ScriptContext| async move {
        match ctx.spawn(vec![child("a"), child("b")]).await {
            Ok(_) => ctx.success(json!("spawned")),
            Err(error) => ctx.blocked("refused", json!({"reason": reason(&error)})),
        }
    }));
    drive.next(ControllerEvent::Start).unwrap();
    let refusal = ErrorObject::new(ErrorCode::ValidationFailed, "too many children")
        .with_data("stage", "input")
        .with_data("path", "/children")
        .with_data("reason", "fan_out")
        .with_data("bound", "children.per_spawn")
        .with_data("limit", 1)
        .with_data("size", 2);
    let action = drive
        .next(ControllerEvent::Spawn {
            result: Err(refusal.clone()),
        })
        .unwrap();
    let Action::Fail { error } = action else {
        panic!("{action:?}")
    };
    assert_eq!(error.data.unwrap()["reason"], "fan_out");
    assert_eq!(
        drive.state["journal"][0]["error"],
        serde_json::to_value(&refusal).unwrap()
    );
}

#[test]
fn spawn_and_join_arguments_that_cannot_be_journaled_fail_the_decide_call() {
    for script in [
        script::controller(|ctx: ScriptContext| async move {
            ctx.spawn(Vec::new()).await?;
            ctx.success(Value::Null)
        }),
        script::controller(|ctx: ScriptContext| async move {
            ctx.join(Some(Vec::new())).await?;
            ctx.success(Value::Null)
        }),
        script::controller(|ctx: ScriptContext| async move {
            let run: RunId = "kids/0/a".parse().unwrap();
            ctx.join(Some(vec![run.clone(), run])).await?;
            ctx.success(Value::Null)
        }),
    ] {
        let error = Drive::new(script).next(ControllerEvent::Start).unwrap_err();
        assert_eq!(reason(&error), Some("bad_arguments"), "{error:?}");
    }
}

#[test]
fn a_child_the_schema_refuses_fails_the_decide_call() {
    // Section 6.8.7: a child that is not a child specification (section 6.4) is `bad_arguments`,
    // as in the bindings, which check each child against the schema of `ChildSpec`.
    let budget = |value: Value| serde_json::from_value(value).unwrap();
    let mut children = Vec::new();
    for bad in [
        json!({"max_steps": 0}),
        json!({"max_cost_usd": -1.0}),
        json!({"max_concurrency": 0}),
    ] {
        let mut spec = child("a");
        spec.budget = Some(budget(bad));
        children.push(spec);
    }
    let mut twice = child("a");
    twice.grants = Some(serde_json::from_value(json!(["net", "net"])).unwrap());
    children.push(twice);
    for spec in children {
        let script = script::controller(move |ctx: ScriptContext| {
            let spec = spec.clone();
            async move {
                ctx.spawn(vec![child("ok"), spec]).await?;
                ctx.success(Value::Null)
            }
        });
        let error = Drive::new(script).next(ControllerEvent::Start).unwrap_err();
        assert_eq!(reason(&error), Some("bad_arguments"), "{error:?}");
        assert!(error.message.contains("child 1"), "{error:?}");
    }
    // A child the schema accepts is proposed.
    let mut spec = child("a");
    spec.budget = Some(budget(json!({"max_steps": 1, "max_cost_usd": 0})));
    spec.grants = Some(Vec::new());
    let script = script::controller(move |ctx: ScriptContext| {
        let spec = spec.clone();
        async move {
            ctx.spawn(vec![spec]).await?;
            ctx.success(Value::Null)
        }
    });
    Drive::new(script).next(ControllerEvent::Start).unwrap();
}

#[test]
fn a_child_entry_that_is_not_a_spawn_or_join_value_is_a_bad_journal() {
    let mut drive = Drive::new(fan_out());
    drive.next(ControllerEvent::Start).unwrap();
    let digest = drive.state["pending"]["args"].clone();
    drive.state = Map::from_iter([
        (
            "journal".to_owned(),
            json!([{"type": "spawn", "args": digest, "value": {"kids": []}}]),
        ),
        (
            "pending".to_owned(),
            json!({"type": "join", "args": digest}),
        ),
    ]);
    let error = drive.next(joined(Vec::new())).unwrap_err();
    assert_eq!(reason(&error), Some("bad_journal"), "{error:?}");
}

/// The error of an MCP tool that needs input: one elicitation under the key `q`.
fn input_required(round: usize, request: Value) -> ControllerEvent {
    let error = ErrorObject::new(ErrorCode::ToolFailed, "the MCP tool needs input")
        .with_data("reason", "input_required")
        .with_data("continuation", format!("mc_{round:032x}"))
        .with_data("input_requests", json!({ "q": request }));
    let name = if round == 0 {
        "mcp.tracker.create_issue"
    } else {
        "mcp.tracker"
    };
    ControllerEvent::Tool {
        name: name.parse().unwrap(),
        result: Err(error),
    }
}

fn mcp_script(rounds: usize) -> script::ScriptController {
    script::controller(move |ctx: ScriptContext| async move {
        let outcome = ctx
            .mcp_call_with_rounds("tracker", "create_issue", json!({}), rounds)
            .await;
        match outcome {
            Ok(output) => ctx.success(output.value),
            Err(error) => ctx.fail(error),
        }
    })
}

/// Answer `rounds` rounds of one elicitation; the action that follows the last answer's outcome.
fn mcp_rounds(drive: &mut Drive, rounds: usize) -> Action {
    let elicitation = json!({"kind": "elicitation", "prompt": "Which project?"});
    let action = drive.next(ControllerEvent::Start).unwrap();
    assert!(
        matches!(action, Action::Tool { ref name, .. } if name.as_str() == "mcp.tracker.create_issue")
    );
    let mut action = drive.next(input_required(0, elicitation.clone())).unwrap();
    for round in 1..=rounds {
        assert!(matches!(action, Action::Input { .. }), "{action:?}");
        action = drive
            .next(ControllerEvent::Input {
                result: Ok(json!("core")),
            })
            .unwrap();
        let Action::Tool { name, args, .. } = &action else {
            panic!("{action:?}")
        };
        assert_eq!(name.as_str(), "mcp.tracker");
        assert_eq!(args["continuation"], format!("mc_{:032x}", round - 1));
        assert_eq!(args["responses"], json!({"q": "core"}));
        action = drive
            .next(input_required(round, elicitation.clone()))
            .unwrap();
    }
    action
}

#[test]
fn mcp_call_rounds_are_clamped() {
    for (asked, answered) in [(0, 1), (3, 3), (1000, script::MAX_MCP_ROUNDS)] {
        let mut drive = Drive::new(mcp_script(asked));
        let action = mcp_rounds(&mut drive, answered);
        let Action::Fail { error } = action else {
            panic!("{asked}: {action:?}")
        };
        assert_eq!(error.code, ErrorCode::Blocked);
        assert_eq!(
            error.message,
            format!("the MCP server tracker kept asking for input after {answered} rounds")
        );
    }
    assert_eq!(script::DEFAULT_MCP_ROUNDS, 8);
}

#[test]
fn an_input_request_that_cannot_be_read_ends_the_call_with_the_servers_error() {
    // A sampling request whose role is not a name is the server's data, not a script error: the
    // call ends with the input_required error as it is, and the decide call does not fail.
    let mut drive = Drive::new(mcp_script(8));
    drive.next(ControllerEvent::Start).unwrap();
    let event = input_required(
        0,
        json!({"kind": "sampling", "role": "not a role", "request": {}}),
    );
    let ControllerEvent::Tool {
        result: Err(sent), ..
    } = &event
    else {
        unreachable!()
    };
    let sent = sent.clone();
    let action = drive.next(event).unwrap();
    assert_eq!(action, Action::Fail { error: sent });
}
