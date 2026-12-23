//! The coding loop as a pure state machine: every branch through direct `decide` calls, with no
//! engine. Every `model` action is checked against `model.schema.json#ChatRequest` and every
//! `finish` output against `repair-output.schema.json` (see `Driver::step`).

use std::sync::Arc;

use reins_coding::chat::{truncation_marker, INVALID_TOOL_NAME};
use reins_coding::repair::{CONTINUE, MAX_CONTINUATIONS};
use reins_coding::{Repair, RepairLoop, Schema};
use reins_core::agent::{Agent, AgentConfig, AgentPolicy, Task};
use reins_core::controller::{DecideCall, Decision};
use reins_core::model::ScriptedProvider;
use reins_core::tool::{ScriptedTool, Tool};
use reins_protocol::common::{BoundEvidence, EffectClass, ToolSpec};
use reins_protocol::config::StaticPolicy;
use reins_protocol::controller::{Action, ControllerEvent, ToolOutput};
use reins_protocol::ident::Id;
use reins_protocol::model::{ChatRequest, Message};
use reins_protocol::schema::Definition;
use reins_protocol::{ErrorCode, ErrorObject, Name};
use serde_json::{json, Map, Value};

// ---------------------------------------------------------------------------------------------
// Helpers

fn spec(name: &str, effects: Vec<EffectClass>) -> ToolSpec {
    ScriptedTool::new(name, effects, true).spec()
}

/// The tools of a typical run: the workspace tools of `reins-tools` and `check`.
fn specs() -> Vec<ToolSpec> {
    use EffectClass::*;
    vec![
        spec("workspace.read", vec![FsRead]),
        spec("workspace.list", vec![FsRead]),
        spec("workspace.search", vec![FsRead]),
        spec("workspace.diff", vec![FsRead]),
        spec("workspace.apply_patch", vec![FsRead, FsWrite]),
        spec("check", vec![FsRead, Exec]),
        spec("check.list", vec![FsRead]),
    ]
}

fn name(text: &str) -> Name {
    Name::new(text).unwrap()
}

/// A canonical chat output.
fn out(text: &str, calls: &[(&str, &str, Value)], stop: &str) -> Value {
    let calls: Vec<Value> = calls
        .iter()
        .map(|(id, name, args)| json!({"id": id, "name": name, "args": args}))
        .collect();
    json!({
        "text": text,
        "tool_calls": calls,
        "stop": stop,
        "usage": {"input_tokens": 10, "output_tokens": 5}
    })
}

fn said(text: &str) -> ControllerEvent {
    model_event(out(text, &[], "end"))
}

fn asks(calls: &[(&str, &str, Value)]) -> ControllerEvent {
    model_event(out("", calls, "tool_calls"))
}

fn model_event(value: Value) -> ControllerEvent {
    ControllerEvent::Model {
        name: name("coder"),
        result: Ok(value),
    }
}

fn evidence(evidence_name: &str, passed: bool, summary: &str) -> BoundEvidence {
    serde_json::from_value(json!({
        "name": evidence_name,
        "passed": passed,
        "summary": summary,
        "call": "call_x",
        "effect": "run_1/1",
        "tool": "check",
        "workspace": "ws_1",
        "revision": revision_of(CALC)
    }))
    .unwrap()
}

/// `calc.py` as the tests' task finds it, after a wrong patch, and fixed.
const CALC: &str = "def add(a, b):\n    return a - b\n";
const WRONG: &str = "def add(a, b):\n    return a * b\n";
const FIXED: &str = "def add(a, b):\n    return a + b\n";

/// The revision of a workspace holding only `calc.py` with the content `calc`. Revision
/// identifiers are digests of the content (revision 1.4), so the synthetic revisions of these
/// tests are those of real content too.
fn revision_of(calc: &str) -> String {
    reins_core::testing::revision_of_files(&[("calc.py", calc)]).to_string()
}

fn tool_ok(tool: &str, value: Value) -> ControllerEvent {
    ControllerEvent::Tool {
        name: name(tool),
        result: Ok(ToolOutput {
            value,
            evidence: None,
        }),
    }
}

fn tool_err(tool: &str, error: ErrorObject) -> ControllerEvent {
    ControllerEvent::Tool {
        name: name(tool),
        result: Err(error),
    }
}

/// The outcome of the `check` tool for a profile, shaped like `reins-tools`' value.
fn check(profile: &str, passed: bool, stdout: &str) -> ControllerEvent {
    let summary = if passed {
        format!("{profile} passed")
    } else {
        format!("{profile} failed (exit 1)")
    };
    ControllerEvent::Tool {
        name: name("check"),
        result: Ok(ToolOutput {
            value: json!({
                "name": profile,
                "passed": passed,
                "summary": summary,
                "exit_code": if passed { 0 } else { 1 },
                "stdout_tail": stdout,
                "stderr_tail": ""
            }),
            evidence: Some(vec![evidence(profile, passed, &summary)]),
        }),
    }
}

fn error(code: ErrorCode, message: &str) -> ErrorObject {
    ErrorObject::new(code, message)
}

/// Drives a loop through direct decide calls, recording every call and decision.
struct Driver {
    lp: RepairLoop,
    input: Value,
    state: Map<String, Value>,
    revision: u64,
    log: Vec<(DecideCall, Decision)>,
    max_state: usize,
}

impl Driver {
    fn new(repair: Repair, input: Value) -> Self {
        Self {
            lp: repair.build_loop().unwrap(),
            input,
            state: Map::new(),
            revision: 0,
            log: Vec::new(),
            max_state: 0,
        }
    }

    fn call(&self, event: ControllerEvent) -> DecideCall {
        DecideCall::new(
            Id::new(format!("run_1/{}", self.revision)).unwrap(),
            Id::new("run_1").unwrap(),
            self.revision,
            self.input.clone(),
            self.state.clone(),
            event,
        )
    }

    fn step(&mut self, event: ControllerEvent) -> Action {
        let call = self.call(event);
        let decision = self.lp.decide_now(&call).expect("the loop decides");
        match &decision.action {
            Action::Model { args, .. } => {
                if let Err(issues) = Definition::CHAT_REQUEST.validate(&Value::Object(args.clone()))
                {
                    panic!("the chat request is not canonical: {issues:?}\n{args:#?}");
                }
            }
            Action::Finish {
                output: Some(output),
                ..
            } => {
                Schema::RepairOutput
                    .validate(output, "output")
                    .expect("the finish output matches repair-output.schema.json");
            }
            _ => {}
        }
        self.state = decision.state.clone();
        self.max_state = self
            .max_state
            .max(serde_json::to_vec(&decision.state).unwrap().len());
        self.revision += 1;
        let action = decision.action.clone();
        self.log.push((call, decision));
        action
    }
}

fn model_args(action: &Action) -> &Map<String, Value> {
    match action {
        Action::Model { name, args } => {
            assert_eq!(name.as_str(), "coder");
            args
        }
        other => panic!("expected a model action, got {other:?}"),
    }
}

fn messages(action: &Action) -> Vec<Value> {
    model_args(action)["messages"].as_array().unwrap().clone()
}

fn last_message(action: &Action) -> Value {
    messages(action).last().unwrap().clone()
}

/// The text of all blocks of a message.
fn text_of(message: &Value) -> String {
    match &message["content"] {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .map(|block| {
                block["text"]
                    .as_str()
                    .or_else(|| block["content"].as_str())
                    .unwrap_or("")
                    .to_owned()
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn tool(action: &Action) -> (String, Map<String, Value>) {
    match action {
        Action::Tool { name, args, .. } => (name.to_string(), args.clone()),
        other => panic!("expected a tool action, got {other:?}"),
    }
}

fn finish(action: &Action) -> Value {
    match action {
        Action::Finish {
            output: Some(output),
            ..
        } => output.clone(),
        other => panic!("expected finish, got {other:?}"),
    }
}

fn fail(action: &Action) -> ErrorObject {
    match action {
        Action::Fail { error } => error.clone(),
        other => panic!("expected fail, got {other:?}"),
    }
}

fn repair() -> Repair {
    Repair::new().tools(&specs())
}

fn task() -> Value {
    json!({"task": "Fix add() in calc.py so the tests pass."})
}

// ---------------------------------------------------------------------------------------------
// Flow

#[test]
fn baseline_then_edits_then_passing_checks_finish() {
    let mut driver = Driver::new(repair().require(["python.test"]), task());
    let action = driver.step(ControllerEvent::Start);
    let (tool_name, args) = tool(&action);
    assert_eq!(tool_name, "check");
    assert_eq!(Value::Object(args), json!({"name": "python.test"}));

    let action = driver.step(check(
        "python.test",
        false,
        "FAIL: test_add (test_calc.CalcTest)\nAssertionError: -1 != 5\n",
    ));
    let request = model_args(&action);
    assert!(request["system"]
        .as_str()
        .unwrap()
        .contains("workspace.apply_patch"));
    let offered: Vec<&str> = request["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        offered,
        [
            "workspace.read",
            "workspace.list",
            "workspace.search",
            "workspace.apply_patch",
            "check",
            "check.list"
        ]
    );
    assert_eq!(request["max_tokens"], json!(16000));
    let first = text_of(&last_message(&action));
    assert!(first.starts_with("Fix add() in calc.py"));
    assert!(first.contains("AssertionError: -1 != 5"), "{first}");
    assert!(first.contains("python.test"));

    let action = driver.step(asks(&[(
        "toolu_1",
        "workspace.read",
        json!({"path": "calc.py"}),
    )]));
    let (tool_name, args) = tool(&action);
    assert_eq!(tool_name, "workspace.read");
    assert_eq!(Value::Object(args), json!({"path": "calc.py"}));

    let action = driver.step(tool_ok(
        "workspace.read",
        json!({"path": "calc.py", "content": "def add(a, b):\n    return a - b\n"}),
    ));
    let conversation = messages(&action);
    assert_eq!(conversation.len(), 3);
    assert_eq!(conversation[1]["role"], "assistant");
    assert_eq!(conversation[1]["content"][0]["type"], "tool_use");
    assert_eq!(conversation[1]["content"][0]["id"], "toolu_1");
    assert_eq!(conversation[2]["content"][0]["type"], "tool_result");
    assert_eq!(conversation[2]["content"][0]["tool_use_id"], "toolu_1");
    assert!(conversation[2]["content"][0]["content"]
        .as_str()
        .unwrap()
        .contains("return a - b"));

    let action = driver.step(asks(&[(
        "toolu_2",
        "workspace.apply_patch",
        json!({"patch": "--- a/calc.py\n+++ b/calc.py\n"}),
    )]));
    assert_eq!(tool(&action).0, "workspace.apply_patch");
    let action = driver.step(tool_ok(
        "workspace.apply_patch",
        json!({"revision": revision_of(FIXED)}),
    ));
    model_args(&action);

    let action = driver.step(said("Fixed add() to return a + b."));
    assert_eq!(tool(&action).0, "check");
    let action = driver.step(check("python.test", true, "OK\n"));
    let output = finish(&action);
    assert_eq!(output["summary"], "Fixed add() to return a + b.");
    assert_eq!(output["attempts"], 1);
    assert_eq!(
        output["checks"],
        json!([{"name": "python.test", "passed": true, "summary": "python.test passed"}])
    );
}

#[test]
fn baseline_that_passes_still_runs_the_model() {
    let mut driver = Driver::new(repair().require(["python.test"]), task());
    driver.step(ControllerEvent::Start);
    let action = driver.step(check("python.test", true, ""));
    let first = text_of(&last_message(&action));
    assert!(first.contains("pass already"), "{first}");
}

#[test]
fn baseline_can_be_turned_off() {
    let mut driver = Driver::new(repair().require(["python.test"]).baseline(false), task());
    let action = driver.step(ControllerEvent::Start);
    model_args(&action);
}

#[test]
fn a_failing_attempt_starts_a_repair_with_the_failing_output() {
    let mut driver = Driver::new(repair().require(["python.test"]).baseline(false), task());
    driver.step(ControllerEvent::Start);
    driver.step(said("Done."));
    let action = driver.step(check(
        "python.test",
        false,
        "FAIL: test_add\nAssertionError: 0 != 5\n",
    ));
    let feedback = text_of(&last_message(&action));
    assert!(feedback.contains("AssertionError: 0 != 5"), "{feedback}");
    assert!(feedback.contains("attempt 2 of 3"), "{feedback}");
    // Append-only: the first attempt's messages are still there.
    assert_eq!(messages(&action).len(), 3);

    driver.step(said("Now really fixed."));
    let output = finish(&driver.step(check("python.test", true, "")));
    assert_eq!(output["attempts"], 2);
    assert_eq!(output["summary"], "Now really fixed.");
}

#[test]
fn checks_that_still_fail_after_the_last_repair_block_the_run() {
    let mut driver = Driver::new(
        repair()
            .require(["python.test"])
            .baseline(false)
            .max_repairs(1),
        task(),
    );
    driver.step(ControllerEvent::Start);
    driver.step(said("Try one."));
    driver.step(check("python.test", false, "FAIL one\n"));
    driver.step(said("Try two."));
    let error = fail(&driver.step(check("python.test", false, "FAIL two\n")));
    assert_eq!(error.code, ErrorCode::Blocked);
    assert_eq!(error.message, "checks still fail after 2 attempts");
    assert_eq!(error.data_member("reason"), Some(&json!("checks_failed")));
    assert_eq!(error.data_member("attempts"), Some(&json!(2)));
    let checks = error.data_member("checks").unwrap().as_array().unwrap();
    assert_eq!(checks[0]["name"], "python.test");
    assert!(checks[0]["output"].as_str().unwrap().contains("FAIL two"));
}

#[test]
fn without_checks_the_loop_finishes_when_the_model_ends_its_turn() {
    let mut driver = Driver::new(repair(), task());
    driver.step(ControllerEvent::Start);
    let output = finish(&driver.step(said("Nothing to do.")));
    assert_eq!(
        output,
        json!({"summary": "Nothing to do.", "checks": [], "attempts": 1})
    );
}

#[test]
fn max_turns_ends_the_attempt() {
    let mut driver = Driver::new(
        repair()
            .require(["python.test"])
            .baseline(false)
            .max_turns(2),
        task(),
    );
    driver.step(ControllerEvent::Start);
    driver.step(asks(&[("a", "workspace.list", json!({}))]));
    driver.step(tool_ok("workspace.list", json!({"entries": []})));
    driver.step(asks(&[("b", "workspace.list", json!({}))]));
    let action = driver.step(tool_ok("workspace.list", json!({"entries": []})));
    // Two turns used: the attempt ends and the checks run.
    assert_eq!(tool(&action).0, "check");
}

#[test]
fn max_tokens_without_tool_calls_asks_to_continue_twice() {
    let mut driver = Driver::new(repair(), task());
    driver.step(ControllerEvent::Start);
    for _ in 0..MAX_CONTINUATIONS {
        let action = driver.step(model_event(out("partial", &[], "max_tokens")));
        assert_eq!(text_of(&last_message(&action)), CONTINUE);
    }
    // Without checks a reply that is still cut off is not a finished one.
    let error = fail(&driver.step(model_event(out("more", &[], "max_tokens"))));
    assert_eq!(error.code, ErrorCode::Blocked);
    assert_eq!(error.data_member("reason"), Some(&json!("max_tokens")));
    // With checks the attempt ends and the checks decide.
    let mut driver = Driver::new(repair().require(["python.test"]).baseline(false), task());
    driver.step(ControllerEvent::Start);
    for _ in 0..MAX_CONTINUATIONS {
        driver.step(model_event(out("partial", &[], "max_tokens")));
    }
    let action = driver.step(model_event(out("more", &[], "max_tokens")));
    assert_eq!(tool(&action).0, "check");
    let output = finish(&driver.step(check("python.test", true, "")));
    assert_eq!(output["summary"], "more");
}

#[test]
fn refusal_fails_blocked() {
    let mut driver = Driver::new(repair(), task());
    driver.step(ControllerEvent::Start);
    let error = fail(&driver.step(model_event(out("I can't help with that.", &[], "refusal"))));
    assert_eq!(error.code, ErrorCode::Blocked);
    assert_eq!(error.data_member("reason"), Some(&json!("refusal")));
}

#[test]
fn a_model_error_fails_the_run_with_that_error() {
    let mut driver = Driver::new(repair(), task());
    driver.step(ControllerEvent::Start);
    let cause = error(ErrorCode::ModelFailed, "the provider is overloaded").with_retryable(true);
    let error = fail(&driver.step(ControllerEvent::Model {
        name: name("coder"),
        result: Err(cause.clone()),
    }));
    assert_eq!(error, cause);
}

#[test]
fn a_model_output_that_is_not_canonical_fails_validation() {
    let mut driver = Driver::new(repair(), task());
    driver.step(ControllerEvent::Start);
    let error = fail(&driver.step(model_event(json!({"answer": 42}))));
    assert_eq!(error.code, ErrorCode::ValidationFailed);
    assert_eq!(error.data_member("stage"), Some(&json!("output")));
}

#[test]
fn unknown_and_invalid_tool_names_are_answered_locally() {
    let mut driver = Driver::new(repair(), task());
    driver.step(ControllerEvent::Start);
    let action = driver.step(asks(&[
        ("c1", "workspace.delete_all", json!({})),
        ("c2", "not a name!", json!({})),
        ("c3", "workspace.read", json!({"path": "a.py"})),
        ("c4", "workspace.diff", json!({})),
    ]));
    // Nothing is dispatched for c1 and c2 (c4 is a known tool that is not offered).
    assert_eq!(tool(&action).0, "workspace.read");
    let action = driver.step(tool_ok("workspace.read", json!({"content": "x = 1\n"})));
    let conversation = messages(&action);
    let assistant = &conversation[1]["content"];
    assert_eq!(assistant[1]["name"], INVALID_TOOL_NAME);
    let results = conversation[2]["content"].as_array().unwrap();
    let ids: Vec<&str> = results
        .iter()
        .map(|block| block["tool_use_id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["c1", "c2", "c3", "c4"]);
    for index in [0, 1, 3] {
        assert_eq!(results[index]["is_error"], true);
        assert!(results[index]["content"]
            .as_str()
            .unwrap()
            .starts_with("error not_found: there is no tool named"));
    }
    assert!(results[2].get("is_error").is_none());
}

#[test]
fn every_kind_of_tool_error_becomes_an_error_result() {
    let kinds = [
        (ErrorCode::ToolFailed, "exit status 2"),
        (ErrorCode::ValidationFailed, "path must be relative"),
        (
            ErrorCode::StaleRevision,
            "the file changed since it was read",
        ),
        (ErrorCode::NotFound, "no such file"),
        (ErrorCode::IsolationUnavailable, "sandbox missing"),
        (ErrorCode::DeadlineExceeded, "the tool timed out"),
        (ErrorCode::UnknownOutcome, "the process died"),
        (ErrorCode::Denied, "the policy denies fs.write"),
    ];
    for (code, message) in kinds {
        let mut driver = Driver::new(repair(), task());
        driver.step(ControllerEvent::Start);
        driver.step(asks(&[(
            "c1",
            "workspace.apply_patch",
            json!({"patch": "x"}),
        )]));
        let action = driver.step(tool_err(
            "workspace.apply_patch",
            error(code.clone(), message),
        ));
        let result = &last_message(&action)["content"][0];
        assert_eq!(result["is_error"], true, "{code:?}");
        let text = result["content"].as_str().unwrap();
        assert!(
            text.starts_with(&format!("error {}: {message}", code.as_str())),
            "{text}"
        );
    }
}

#[test]
fn denials_stop_the_loop_at_max_denials() {
    let mut driver = Driver::new(repair().max_denials(2), task());
    driver.step(ControllerEvent::Start);
    driver.step(asks(&[(
        "c1",
        "workspace.apply_patch",
        json!({"patch": "x"}),
    )]));
    let denied = error(ErrorCode::Denied, "the host denied the call");
    let action = driver.step(tool_err("workspace.apply_patch", denied.clone()));
    let note = text_of(&last_message(&action));
    assert!(note.contains("will be refused again"), "{note}");
    driver.step(asks(&[(
        "c2",
        "workspace.apply_patch",
        json!({"patch": "y"}),
    )]));
    let error = fail(&driver.step(tool_err("workspace.apply_patch", denied)));
    assert_eq!(error.code, ErrorCode::Blocked);
    assert_eq!(error.data_member("reason"), Some(&json!("denied")));
    assert_eq!(error.data_member("denials"), Some(&json!(2)));
    assert_eq!(
        error.data_member("tool"),
        Some(&json!("workspace.apply_patch"))
    );
}

#[test]
fn long_tool_results_are_truncated_with_a_marker() {
    let mut driver = Driver::new(repair().max_tool_result_bytes(1024), task());
    driver.step(ControllerEvent::Start);
    driver.step(asks(&[(
        "c1",
        "workspace.read",
        json!({"path": "big.txt"}),
    )]));
    let content: String = (0..400).map(|line| format!("line {line}\n")).collect();
    let action = driver.step(tool_ok("workspace.read", json!(content)));
    let text = last_message(&action)["content"][0]["content"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(text.len() <= 1024, "{}", text.len());
    assert!(text.starts_with("line 0\n"));
    assert!(text.trim_end().ends_with("line 399"));
    let removed = content.len() - (text.len() - truncation_marker(0).len());
    assert!(text.contains("bytes truncated ...]"), "{text}");
    assert!(removed > 0);
}

#[test]
fn raw_round_trips_exactly() {
    let raw = json!({
        "content": [
            {"type": "thinking", "thinking": "Let me look.", "signature": "c2lnbmF0dXJl"},
            {"type": "text", "text": "Reading."},
            {"type": "tool_use", "id": "toolu_9", "name": "workspace_read", "input": {"path": "a.py"}}
        ],
        "stop_reason": "tool_use"
    });
    let mut output = out(
        "Reading.",
        &[("toolu_9", "workspace.read", json!({"path": "a.py"}))],
        "tool_calls",
    );
    output["raw"] = raw.clone();
    let mut driver = Driver::new(repair(), task());
    driver.step(ControllerEvent::Start);
    driver.step(model_event(output.clone()));
    let action = driver.step(tool_ok("workspace.read", json!({"content": "x"})));
    let conversation = messages(&action);
    assert_eq!(conversation[1]["raw"], raw);
    // It also survives the typed form the adapters read.
    let request: ChatRequest =
        serde_json::from_value(Value::Object(model_args(&action).clone())).unwrap();
    let message: &Message = &request.messages[1];
    assert_eq!(message.raw.clone().map(Value::Object), Some(raw));
    assert_eq!(
        conversation[1]["content"],
        json!([
            {"type": "text", "text": "Reading."},
            {"type": "tool_use", "id": "toolu_9", "name": "workspace.read", "input": {"path": "a.py"}}
        ])
    );
}

#[test]
fn calls_without_ids_get_stable_ones() {
    let mut driver = Driver::new(repair(), task());
    driver.step(ControllerEvent::Start);
    driver.step(asks(&[("", "workspace.list", json!({}))]));
    let action = driver.step(tool_ok("workspace.list", json!({})));
    let conversation = messages(&action);
    assert_eq!(conversation[1]["content"][0]["id"], "call_1_1_0");
    assert_eq!(conversation[2]["content"][0]["tool_use_id"], "call_1_1_0");
}

#[test]
fn input_paths_are_read_first_and_context_is_included() {
    let input = json!({
        "task": "Explain calc.py.",
        "context": "The project targets Python 3.13.",
        "paths": ["calc.py", "missing.py"]
    });
    let mut driver = Driver::new(repair(), input);
    let (tool_name, args) = tool(&driver.step(ControllerEvent::Start));
    assert_eq!(tool_name, "workspace.read");
    assert_eq!(Value::Object(args), json!({"path": "calc.py"}));
    driver.step(tool_ok(
        "workspace.read",
        json!({"path": "calc.py", "content": "def add(a, b):\n    return a + b\n", "encoding": "utf-8"}),
    ));
    let action = driver.step(tool_err(
        "workspace.read",
        error(ErrorCode::NotFound, "missing.py does not exist"),
    ));
    let first = text_of(&last_message(&action));
    assert!(first.contains("<context>\nThe project targets Python 3.13.\n</context>"));
    assert!(first.contains("<file path=\"calc.py\">\ndef add(a, b):\n    return a + b\n</file>"));
    assert!(first.contains("error not_found: missing.py does not exist"));
}

#[test]
fn checks_from_the_input_join_the_configured_ones() {
    let input = json!({"task": "Fix it.", "checks": ["lint", {"evidence": "parity", "tool": "check", "args": {"name": "parity"}}]});
    let mut driver = Driver::new(repair().require(["python.test"]), input);
    let mut called = Vec::new();
    let (_, args) = tool(&driver.step(ControllerEvent::Start));
    called.push(args["name"].clone());
    let (_, args) = tool(&driver.step(check("python.test", true, "")));
    called.push(args["name"].clone());
    let (_, args) = tool(&driver.step(check("lint", true, "")));
    called.push(args["name"].clone());
    assert_eq!(
        called,
        [json!("python.test"), json!("lint"), json!("parity")]
    );
}

#[test]
fn a_tool_named_like_the_evidence_is_called_directly() {
    let mut specs = specs();
    specs.push(spec("parity", vec![EffectClass::FsRead, EffectClass::Exec]));
    let mut driver = Driver::new(Repair::new().tools(&specs).require(["parity"]), task());
    let (tool_name, args) = tool(&driver.step(ControllerEvent::Start));
    assert_eq!(tool_name, "parity");
    assert!(args.is_empty());
}

#[test]
fn a_check_without_the_evidence_fails() {
    let mut driver = Driver::new(repair().require(["python.test"]).baseline(false), task());
    driver.step(ControllerEvent::Start);
    driver.step(said("Done."));
    let action = driver.step(tool_ok(
        "check",
        json!({"name": "python.test", "passed": true}),
    ));
    let feedback = text_of(&last_message(&action));
    assert!(
        feedback.contains("check returned no evidence named python.test"),
        "{feedback}"
    );
}

#[test]
fn bad_input_fails_with_validation_failed() {
    let mut driver = Driver::new(repair(), json!({"goal": "no task member"}));
    let error = fail(&driver.step(ControllerEvent::Start));
    assert_eq!(error.code, ErrorCode::ValidationFailed);
    assert_eq!(error.data_member("stage"), Some(&json!("input")));
    assert_eq!(error.data_member("path"), Some(&json!("/task")));
}

#[test]
fn checks_whose_tool_is_unknown_are_refused() {
    let input = json!({"task": "Fix it.", "checks": [{"evidence": "parity", "tool": "parity"}]});
    let mut driver = Driver::new(repair(), input);
    let error = fail(&driver.step(ControllerEvent::Start));
    assert_eq!(error.code, ErrorCode::ValidationFailed);
    assert_eq!(error.data_member("path"), Some(&json!("/checks/0")));

    // Evidence the gate asks for that no known tool produces: the loop cannot help.
    let specs: Vec<ToolSpec> = specs()
        .into_iter()
        .filter(|spec| spec.name.as_str() != "check")
        .collect();
    let mut driver = Driver::new(Repair::new().tools(&specs), task());
    driver.step(ControllerEvent::Start);
    driver.step(said("Done."));
    let error = fail(&driver.step(ControllerEvent::Finish {
        error: error_with_missing(&["parity"]),
    }));
    assert_eq!(error.code, ErrorCode::VerificationFailed);
    assert!(
        error.message.contains("no known tool produces it"),
        "{}",
        error.message
    );
}

fn error_with_missing(names: &[&str]) -> ErrorObject {
    error(ErrorCode::VerificationFailed, "evidence missing").with_data("missing", json!(names))
}

#[test]
fn an_event_the_loop_does_not_expect_is_a_controller_error() {
    let lp = repair().build_loop().unwrap();
    let driver = Driver::new(repair(), task());
    let call = driver.call(said("hello"));
    let error = lp.decide_now(&call).unwrap_err();
    assert_eq!(error.code, ErrorCode::Internal);
}

// ---------------------------------------------------------------------------------------------
// Context management

#[test]
fn the_history_cap_ends_the_attempt_and_the_repair_starts_from_a_recap() {
    let mut driver = Driver::new(
        repair()
            .require(["python.test"])
            .baseline(false)
            .max_history_bytes(4096)
            .max_tool_result_bytes(1024),
        task(),
    );
    driver.step(ControllerEvent::Start);
    let big: String = "x".repeat(3000);
    let mut action;
    let mut turn = 0;
    loop {
        turn += 1;
        let id = format!("r{turn}");
        action = driver.step(asks(&[(
            id.as_str(),
            "workspace.read",
            json!({"path": "big.txt"}),
        )]));
        assert_eq!(tool(&action).0, "workspace.read");
        action = driver.step(tool_ok("workspace.read", json!(big)));
        if !matches!(action, Action::Model { .. }) {
            break;
        }
        assert!(turn < 10, "the history cap never ended the attempt");
    }
    // The attempt ended at the cap: the checks run.
    assert_eq!(tool(&action).0, "check");
    let action = driver.step(check("python.test", false, "FAIL: test_add\n"));
    // A fresh conversation needs the diff of the changes so far.
    let (tool_name, args) = tool(&action);
    assert_eq!(tool_name, "workspace.diff");
    assert!(args.is_empty());
    let action = driver.step(tool_ok(
        "workspace.diff",
        json!({"text": "--- a/calc.py\n+++ b/calc.py\n@@ -1 +1 @@\n-a\n+b\n", "files": ["calc.py"]}),
    ));
    let conversation = messages(&action);
    assert_eq!(
        conversation.len(),
        1,
        "the repair starts a fresh conversation"
    );
    let recap = text_of(&conversation[0]);
    assert!(recap.starts_with("Fix add() in calc.py"));
    assert!(recap.contains("attempt 2 of 3"));
    assert!(recap.contains("+++ b/calc.py"));
    assert!(recap.contains("FAIL: test_add"));
    driver.step(said("Fixed."));
    let output = finish(&driver.step(check("python.test", true, "")));
    assert_eq!(output["attempts"], 2);
}

#[test]
fn without_the_diff_tool_the_recap_has_no_diff() {
    let specs: Vec<ToolSpec> = specs()
        .into_iter()
        .filter(|spec| spec.name.as_str() != "workspace.diff")
        .collect();
    let mut driver = Driver::new(
        Repair::new()
            .tools(&specs)
            .require(["python.test"])
            .baseline(false)
            .max_history_bytes(4096)
            .max_tool_result_bytes(1024),
        task(),
    );
    driver.step(ControllerEvent::Start);
    let big = "y".repeat(3000);
    let mut action = Action::fail(error(ErrorCode::Internal, "unset"));
    for turn in 0..10 {
        let id = format!("r{turn}");
        driver.step(asks(&[(
            id.as_str(),
            "workspace.read",
            json!({"path": "b"}),
        )]));
        action = driver.step(tool_ok("workspace.read", json!(big)));
        if !matches!(action, Action::Model { .. }) {
            break;
        }
    }
    assert_eq!(tool(&action).0, "check");
    let action = driver.step(check("python.test", false, "FAIL\n"));
    assert_eq!(messages(&action).len(), 1);
}

#[test]
fn the_state_stays_bounded() {
    let cap = 8192u64;
    let mut driver = Driver::new(
        repair()
            .require(["python.test"])
            .baseline(false)
            .max_history_bytes(cap)
            .max_tool_result_bytes(1024)
            .max_repairs(20)
            .max_turns(1000),
        task(),
    );
    let mut action = driver.step(ControllerEvent::Start);
    let big = "z".repeat(5000);
    let mut steps = 0;
    while steps < 2000 {
        steps += 1;
        action = match &action {
            Action::Model { .. } => driver.step(asks(&[
                ("a", "workspace.read", json!({"path": "a"})),
                ("b", "workspace.read", json!({"path": "b"})),
                ("c", "workspace.search", json!({"pattern": "add"})),
            ])),
            Action::Tool { name, .. } if name.as_str() == "check" => {
                driver.step(check("python.test", false, &"F".repeat(4000)))
            }
            Action::Tool { name, .. } if name.as_str() == "workspace.diff" => {
                driver.step(tool_ok("workspace.diff", json!({"text": big})))
            }
            Action::Tool { name, .. } => driver.step(tool_ok(name.as_str(), json!(big))),
            Action::Fail { .. } => break,
            other => panic!("unexpected {other:?}"),
        };
    }
    let error = fail(&action);
    assert_eq!(error.data_member("attempts"), Some(&json!(21)));
    assert!(
        driver.max_state < 2 * cap as usize,
        "the state grew to {} bytes",
        driver.max_state
    );
}

// ---------------------------------------------------------------------------------------------
// The verification gate

#[test]
fn a_rejected_finish_runs_the_missing_checks_once() {
    let mut driver = Driver::new(repair(), task());
    driver.step(ControllerEvent::Start);
    finish(&driver.step(said("Done.")));
    let rejected = error(ErrorCode::VerificationFailed, "evidence missing")
        .with_data("missing", json!(["python.test"]))
        .with_data("revision", revision_of(FIXED));
    let (tool_name, args) = tool(&driver.step(ControllerEvent::Finish {
        error: rejected.clone(),
    }));
    assert_eq!(tool_name, "check");
    assert_eq!(Value::Object(args), json!({"name": "python.test"}));
    let output = finish(&driver.step(check("python.test", true, "")));
    assert_eq!(output["checks"][0]["name"], "python.test");
    // A second rejection is final.
    let error = fail(&driver.step(ControllerEvent::Finish { error: rejected }));
    assert_eq!(error.code, ErrorCode::VerificationFailed);
    assert_eq!(error.data_member("missing"), Some(&json!(["python.test"])));
}

#[test]
fn a_missing_check_that_fails_starts_a_repair() {
    let mut driver = Driver::new(repair(), task());
    driver.step(ControllerEvent::Start);
    driver.step(said("Done."));
    driver.step(ControllerEvent::Finish {
        error: error(ErrorCode::VerificationFailed, "missing")
            .with_data("missing", json!(["python.test"])),
    });
    let action = driver.step(check("python.test", false, "FAIL: test_add\n"));
    let feedback = text_of(&last_message(&action));
    assert!(feedback.contains("FAIL: test_add"));
    // The learned check runs after the repair attempt too.
    driver.step(said("Fixed."));
    let output = finish(&driver.step(check("python.test", true, "")));
    assert_eq!(output["attempts"], 2);
}

// ---------------------------------------------------------------------------------------------
// Determinism and restart

/// A scripted run with every kind of step, as a list of events.
fn scenario() -> Vec<ControllerEvent> {
    vec![
        ControllerEvent::Start,
        check("python.test", false, "FAIL: test_add\n"),
        asks(&[
            ("t1", "workspace.search", json!({"pattern": "def add"})),
            ("t2", "workspace.read", json!({"path": "calc.py"})),
        ]),
        tool_ok(
            "workspace.search",
            json!({"matches": [{"path": "calc.py", "line": 1}]}),
        ),
        tool_ok(
            "workspace.read",
            json!({"content": "def add(a, b):\n    return a - b\n"}),
        ),
        asks(&[("t3", "workspace.apply_patch", json!({"patch": "wrong"}))]),
        tool_ok(
            "workspace.apply_patch",
            json!({"revision": revision_of(WRONG)}),
        ),
        said("Done."),
        check("python.test", false, "AssertionError: 0 != 5\n"),
        asks(&[("t4", "workspace.apply_patch", json!({"patch": "right"}))]),
        tool_ok(
            "workspace.apply_patch",
            json!({"revision": revision_of(FIXED)}),
        ),
        said("Fixed for real."),
        check("python.test", true, ""),
    ]
}

#[test]
fn recorded_decide_calls_replay_to_identical_decisions() {
    let mut driver = Driver::new(repair().require(["python.test"]), task());
    for event in scenario() {
        driver.step(event);
    }
    assert!(matches!(
        driver.log.last().unwrap().1.action,
        Action::Finish { .. }
    ));
    // A fresh controller, built from the same options, decides exactly the same.
    let fresh = repair().require(["python.test"]).build_loop().unwrap();
    for (call, decision) in &driver.log {
        // Through the wire form too: the call survives serialization.
        let wire = serde_json::to_value(call.to_request()).unwrap();
        assert_eq!(wire["input"], call.input);
        assert_eq!(&fresh.decide_now(call).unwrap(), decision);
    }
}

#[test]
fn a_new_controller_continues_from_the_stored_state() {
    let events = scenario();
    let mut whole = Driver::new(repair().require(["python.test"]), task());
    for event in events.clone() {
        whole.step(event);
    }
    for cut in 1..events.len() {
        let mut first = Driver::new(repair().require(["python.test"]), task());
        for event in events[..cut].iter().cloned() {
            first.step(event);
        }
        // "Restart": a new controller instance, the state as stored.
        let mut second = Driver::new(repair().require(["python.test"]), task());
        second.state = first.state.clone();
        second.revision = first.revision;
        for event in events[cut..].iter().cloned() {
            second.step(event);
        }
        assert_eq!(
            second.log.last().unwrap().1,
            whole.log.last().unwrap().1,
            "cut at {cut}"
        );
    }
}

#[tokio::test]
async fn the_loop_runs_through_an_engine_and_a_restarted_engine_continues() {
    use reins_core::store::MemoryStore;
    use reins_core::time::ManualClock;
    use reins_core::workspace::{MemoryWorkspaces, WorkspaceProvider};
    use reins_protocol::common::RunStatus;
    use reins_protocol::host::ApprovalResponse;

    // Tools whose outcomes are scripted; a host policy that defers the patch, so the run waits
    // and a second engine (a new controller instance) takes over from the same store.
    let read = ScriptedTool::new("workspace.read", vec![EffectClass::FsRead], true).then(
        reins_core::tool::ToolOutput::new(json!({"content": "def add(a, b):\n    return a - b\n"})),
    );
    let patch = ScriptedTool::new(
        "workspace.apply_patch",
        vec![EffectClass::FsRead, EffectClass::FsWrite],
        false,
    )
    .then(reins_core::tool::ToolOutput::new(
        json!({"revision": revision_of(FIXED)}),
    ));
    let tools: Vec<Arc<dyn Tool>> = vec![Arc::new(read), Arc::new(patch)];
    let provider = || {
        Arc::new(
            ScriptedProvider::new()
                .respond_value(
                    "coder",
                    out(
                        "",
                        &[("t1", "workspace.read", json!({"path": "calc.py"}))],
                        "tool_calls",
                    ),
                )
                .respond_value(
                    "coder",
                    out(
                        "",
                        &[("t2", "workspace.apply_patch", json!({"patch": "p"}))],
                        "tool_calls",
                    ),
                )
                .respond_value("coder", out("Fixed.", &[], "end")),
        )
    };
    let store = Arc::new(MemoryStore::new());
    let clock = Arc::new(ManualClock::at_example_time());
    let workspaces = Arc::new(MemoryWorkspaces::new());
    let agent = |provider: Arc<ScriptedProvider>| {
        let mut config = AgentConfig {
            models: [("coder".to_owned(), provider as _)].into(),
            tools: tools.clone(),
            policy: AgentPolicy::Rules(
                serde_json::from_value::<StaticPolicy>(json!({
                    "default": "allow",
                    "rules": [{"effect": "fs.write", "decision": "defer"}]
                }))
                .unwrap(),
            ),
            grants: vec![EffectClass::FsRead, EffectClass::FsWrite],
            store: Some(store.clone()),
            clock: Some(clock.clone()),
            workspaces: Some(workspaces.clone() as Arc<dyn WorkspaceProvider>),
            max_steps: Some(40),
            ..AgentConfig::default()
        };
        Repair::new().configure(&mut config).unwrap();
        Agent::new(config).unwrap()
    };
    let first = agent(provider());
    let run = first
        .start(Task {
            workspace: Some(MemoryWorkspaces::spec(
                &[("calc.py", "def add(a, b):\n    return a - b\n")],
                vec![EffectClass::FsRead, EffectClass::FsWrite],
            )),
            ..Task::new("Fix add().")
        })
        .await
        .unwrap();
    let waiting = run.result().await.unwrap();
    assert_eq!(waiting.status, RunStatus::AwaitingApproval, "{waiting:?}");
    let request = waiting.pending[0].id().clone();
    let id = run.id().clone();
    // The process goes away without releasing its lease; the lease expires.
    drop(run);
    drop(first);
    clock.advance(61_000);

    // The second engine has a provider whose script starts at the third answer: the first two
    // model calls are already recorded in the store and are not repeated.
    let second_provider =
        Arc::new(ScriptedProvider::new().respond_value("coder", out("Fixed.", &[], "end")));
    let second = agent(second_provider.clone());
    let run = second.run(id);
    run.resolve(&request, ApprovalResponse::allow().into())
        .await
        .unwrap();
    let result = run.result().await.unwrap();
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    assert_eq!(
        result.output,
        Some(json!({"summary": "Fixed.", "checks": [], "attempts": 1}))
    );
    assert_eq!(second_provider.calls().len(), 1);
}

/// Records every decide call and decision of the controller it wraps.
struct Recorder {
    inner: RepairLoop,
    log: std::sync::Mutex<Vec<(DecideCall, Decision)>>,
}

#[async_trait::async_trait]
impl reins_core::controller::Controller for Recorder {
    async fn decide(&self, call: DecideCall) -> Result<Decision, ErrorObject> {
        let decision = self.inner.decide_now(&call)?;
        self.log.lock().unwrap().push((call, decision.clone()));
        Ok(decision)
    }

    fn capabilities(&self) -> reins_protocol::CapabilitySet {
        reins_core::controller::Controller::capabilities(&self.inner)
    }
}

#[tokio::test]
async fn decide_calls_recorded_from_an_engine_replay_against_a_fresh_controller() {
    use reins_core::workspace::{MemoryWorkspaces, WorkspaceProvider};
    use reins_protocol::common::RunStatus;

    let evidence = |passed: bool, summary: &str| {
        reins_core::tool::ToolOutput::new(json!({"name": "python.test", "passed": passed}))
            .with_evidence(name("python.test"), passed, Some(summary))
    };
    let check = ScriptedTool::new("check", vec![EffectClass::FsRead, EffectClass::Exec], true)
        .then(evidence(false, "1 failed"))
        .then(evidence(true, "2 passed"));
    let read = ScriptedTool::new("workspace.read", vec![EffectClass::FsRead], true).then(
        reins_core::tool::ToolOutput::new(json!({"content": "def add(a, b):\n    return a - b\n"})),
    );
    let patch = ScriptedTool::new(
        "workspace.apply_patch",
        vec![EffectClass::FsRead, EffectClass::FsWrite],
        false,
    )
    .then(reins_core::tool::ToolOutput::new(
        json!({"revision": revision_of(FIXED)}),
    ));
    let tools: Vec<Arc<dyn Tool>> = vec![Arc::new(check), Arc::new(read), Arc::new(patch)];
    let specs: Vec<ToolSpec> = tools.iter().map(|tool| tool.spec()).collect();
    let build = || {
        Repair::new()
            .tools(&specs)
            .require(["python.test"])
            .build_loop()
            .unwrap()
    };
    let recorder = Arc::new(Recorder {
        inner: build(),
        log: Default::default(),
    });
    let provider = Arc::new(
        ScriptedProvider::new()
            .respond_value(
                "coder",
                out(
                    "",
                    &[("t1", "workspace.read", json!({"path": "calc.py"}))],
                    "tool_calls",
                ),
            )
            .respond_value(
                "coder",
                out(
                    "",
                    &[("t2", "workspace.apply_patch", json!({"patch": "p"}))],
                    "tool_calls",
                ),
            )
            .respond_value("coder", out("Fixed.", &[], "end")),
    );
    let workspaces = Arc::new(MemoryWorkspaces::new());
    let agent = Agent::new(AgentConfig {
        controller: recorder.clone(),
        models: [("coder".to_owned(), provider as _)].into(),
        tools,
        verify: vec!["python.test".into()],
        policy: AgentPolicy::Rules(
            serde_json::from_value::<StaticPolicy>(json!({"default": "allow"})).unwrap(),
        ),
        grants: vec![EffectClass::FsRead, EffectClass::FsWrite, EffectClass::Exec],
        workspaces: Some(workspaces as Arc<dyn WorkspaceProvider>),
        max_steps: Some(40),
        ..AgentConfig::default()
    })
    .unwrap();
    let run = agent
        .start(Task {
            workspace: Some(MemoryWorkspaces::spec(
                &[("calc.py", "def add(a, b):\n    return a - b\n")],
                vec![EffectClass::FsRead, EffectClass::FsWrite, EffectClass::Exec],
            )),
            ..Task::new("Fix add().")
        })
        .await
        .unwrap();
    let result = run.result().await.unwrap();
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    assert_eq!(result.output.as_ref().unwrap()["checks"][0]["passed"], true);

    let log = recorder.log.lock().unwrap().clone();
    // Events: start, baseline check, three model answers, read, patch, final check.
    assert_eq!(log.len(), 8);
    assert!(matches!(log[7].1.action, Action::Finish { .. }));
    let fresh = build();
    for (call, decision) in &log {
        assert_eq!(&fresh.decide_now(call).unwrap(), decision);
    }
}

// ---------------------------------------------------------------------------------------------
// Building

#[test]
fn building_refuses_unknown_tools() {
    let error = Repair::new()
        .offer(["workspace.read"])
        .build_loop()
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::ValidationFailed);
    assert_eq!(error.data_member("stage"), Some(&json!("config")));
    assert_eq!(error.data_member("path"), Some(&json!("/tools/0")));

    let error = Repair::new()
        .require(["python.test"])
        .build_loop()
        .unwrap_err();
    assert_eq!(error.data_member("path"), Some(&json!("/checks/0")));

    let error = repair().max_repairs(1000).build_loop().unwrap_err();
    assert_eq!(error.data_member("path"), Some(&json!("/max_repairs")));
}

#[test]
fn only_known_default_tools_are_offered() {
    let lp = Repair::new()
        .tools(&[spec("workspace.read", vec![EffectClass::FsRead])])
        .build_loop()
        .unwrap();
    assert_eq!(lp.offered(), ["workspace.read"]);
    assert!(!lp.system().contains("apply_patch"));
    assert!(!lp.system().contains("code."), "{}", lp.system());
    assert!(lp.system().contains("AGENTS.md"));
}

/// A run has these tools only where a language server is configured, so the model is offered them,
/// and the prompt speaks of them, only then.
#[test]
fn language_server_tools_are_offered_when_the_run_has_them() {
    let code = [
        "code.definition",
        "code.references",
        "code.symbols",
        "code.diagnostics",
    ];
    let mut known = specs();
    let without = Repair::new().tools(&known).build_loop().unwrap();
    known.extend(code.map(|name| spec(name, vec![EffectClass::FsRead, EffectClass::Exec])));
    let with = Repair::new().tools(&known).build_loop().unwrap();
    let added: Vec<&String> = with
        .offered()
        .iter()
        .filter(|name| !without.offered().contains(name))
        .collect();
    assert_eq!(added, code);
    for name in code {
        assert!(with.system().contains(name), "{}", with.system());
        assert!(!without.system().contains(name), "{}", without.system());
    }
    // Only an answer about uses names files in `also_in`.
    let also_in = "Before you rename or remove a name, look at the files in also_in too";
    assert!(with.system().contains(also_in), "{}", with.system());
    assert!(!without.system().contains("also_in"));
    let offered = ["workspace.read", "code.definition", "code.symbols"];
    let some = Repair::new().tools(&known).offer(offered);
    let some = some.build_loop().unwrap();
    assert!(some.system().contains("code.symbols"), "{}", some.system());
    assert!(!some.system().contains("also_in"), "{}", some.system());
}

#[test]
fn model_options_and_role_reach_the_request() {
    let mut options = Map::new();
    options.insert(
        "anthropic".into(),
        json!({"output_config": {"effort": "high"}}),
    );
    let mut driver = Driver::new(
        repair()
            .model("builder")
            .model_options(options)
            .max_tokens(1234)
            .instructions("Prefer small diffs."),
        task(),
    );
    match driver.step(ControllerEvent::Start) {
        Action::Model { name, args } => {
            assert_eq!(name.as_str(), "builder");
            assert_eq!(
                args["options"],
                json!({"anthropic": {"output_config": {"effort": "high"}}})
            );
            assert_eq!(args["max_tokens"], 1234);
            assert!(args["system"]
                .as_str()
                .unwrap()
                .ends_with("\n\nPrefer small diffs."));
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn configure_writes_the_loop_and_verify_into_an_agent_configuration() {
    let check_tool = ScriptedTool::new("check", vec![EffectClass::FsRead, EffectClass::Exec], true);
    let mut config = AgentConfig {
        tools: vec![Arc::new(check_tool)],
        verify: vec!["lint".into()],
        ..AgentConfig::default()
    };
    Repair::new()
        .require(["python.test"])
        .configure(&mut config)
        .unwrap();
    assert_eq!(config.verify, ["lint", "python.test"]);
    assert!(config
        .controller
        .capabilities()
        .contains(reins_protocol::Capability::Verify));

    // A check whose tool the configuration lacks is refused.
    let mut config = AgentConfig::default();
    let error = Repair::new()
        .tools(&specs())
        .require(["python.test"])
        .configure(&mut config)
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::ValidationFailed);
}

#[tokio::test]
async fn configure_turns_the_agents_verify_into_checks_of_the_loop() {
    // The plan's sketch writes `Verify: coding.Require("parity")` as a member of the agent and
    // the loop as another: the gate's names that a known tool produces become the loop's checks,
    // so the loop runs them (baseline, after each attempt) instead of finishing blind.
    let parity = ScriptedTool::new("parity", vec![EffectClass::FsRead], true);
    let read = ScriptedTool::new("workspace.read", vec![EffectClass::FsRead], true);
    let mut config = AgentConfig {
        tools: vec![Arc::new(parity), Arc::new(read)],
        verify: vec!["parity".into(), "lint".into()],
        ..AgentConfig::default()
    };
    Repair::new().max_repairs(2).configure(&mut config).unwrap();
    // lint: no known tool produces it (no tool named lint, no check tool); it stays the gate's.
    assert_eq!(config.verify, ["parity", "lint"]);
    let decide = |event: ControllerEvent, state: Map<String, Value>, revision: u64| {
        DecideCall::new(
            Id::new(format!("run_1/{revision}")).unwrap(),
            Id::new("run_1").unwrap(),
            revision,
            task(),
            state,
            event,
        )
    };
    let first = config
        .controller
        .decide(decide(ControllerEvent::Start, Map::new(), 0))
        .await
        .unwrap();
    match &first.action {
        Action::Tool { name, args, .. } => {
            assert_eq!(name.as_str(), "parity", "the baseline runs parity");
            assert!(args.is_empty());
        }
        other => panic!("expected the baseline check, got {other:?}"),
    }
    let second = config
        .controller
        .decide(decide(
            ControllerEvent::Tool {
                name: name("parity"),
                result: Ok(ToolOutput {
                    value: json!({}),
                    evidence: Some(vec![evidence("parity", false, "3 mismatches")]),
                }),
            },
            first.state.clone(),
            1,
        ))
        .await
        .unwrap();
    let request: ChatRequest =
        serde_json::from_value(Value::Object(model_args(&second.action).clone())).unwrap();
    let text = serde_json::to_string(&request.messages).unwrap();
    assert!(text.contains("The checks of this task: parity."), "{text}");
    assert!(text.contains("3 mismatches"), "{text}");
}
