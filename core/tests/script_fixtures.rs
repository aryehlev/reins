//! The script controller against the protocol's journal fixtures (specification sections 6.8 and
//! 14): every conversation of `protocol/fixtures/journal` that `MANIFEST.json` lists is replayed
//! through [`reins_core::script`] running the reference script `journal-echo` (section 6.8.8),
//! one decide request at a time, and every reply must equal the recorded one as a JSON value;
//! every recorded error must match by code and `data`. The digests of `args-digests.json` are
//! recomputed with [`script::action_digest`].
//!
//! The steps `spawn` and `join` take typed child specifications and run IDs, as the Rust API
//! does: the conversations hold only what those types can express, so a value that is not a
//! child specification or a run ID panics here instead of failing with `bad_arguments`.

use std::path::{Path, PathBuf};

use reins_core::controller::DecideCall;
use reins_core::hash::canonical_json;
use reins_core::script::{self, ScriptContext, ScriptResult};
use reins_protocol::controller::{Action, ChildSpec, DecideRequest, ToolOutput};
use reins_protocol::error::ErrorObject;
use reins_protocol::ident::RunId;
use serde_json::{json, Map, Value};

fn protocol_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../protocol")
}

fn manifest_journal() -> Map<String, Value> {
    let path = protocol_dir().join("fixtures/MANIFEST.json");
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
    let manifest: Value = serde_json::from_str(&text).expect("MANIFEST.json is JSON");
    manifest["journal"]
        .as_object()
        .cloned()
        .expect("MANIFEST.json has the member journal")
}

/// The member `name` of a step, or `null`.
fn member<'a>(step: &'a Value, name: &str) -> &'a Value {
    step.get(name).unwrap_or(&Value::Null)
}

fn text<'a>(step: &'a Value, name: &str) -> &'a str {
    member(step, name).as_str().unwrap_or("")
}

/// What an action's outcome adds to the results of `journal-echo`, or the error to raise.
fn record(
    outcome: Result<Value, ErrorObject>,
    step: &Value,
    results: &mut Vec<Value>,
) -> Result<(), ErrorObject> {
    match outcome {
        Ok(result) => results.push(result),
        Err(error) if text(step, "on_error") == "raise" => return Err(error),
        Err(error) => results.push(json!({ "error": error })),
    }
    Ok(())
}

/// What a tool outcome adds to the results: the value, and the evidence when there is some.
fn tool_result(output: ToolOutput) -> Value {
    let mut result = json!({ "value": output.value });
    if let Some(evidence) = output.evidence {
        result["evidence"] = json!(evidence);
    }
    result
}

/// The reference script `journal-echo` (section 6.8.8).
async fn journal_echo(ctx: ScriptContext) -> ScriptResult {
    let steps = ctx.task()["steps"].as_array().cloned().unwrap_or_default();
    let mut results = Vec::new();
    for step in &steps {
        let args = member(step, "args").clone();
        match text(step, "do") {
            "model" => {
                let outcome = ctx
                    .model(text(step, "name"), args)
                    .await
                    .map(|value| json!({ "value": value }));
                record(outcome, step, &mut results)?;
            }
            "tool" => {
                let name = text(step, "name");
                let outcome = match member(step, "workspace").as_str() {
                    Some(workspace) => ctx.tool_in(workspace, name, args).await,
                    None => ctx.tool(name, args).await,
                }
                .map(tool_result);
                record(outcome, step, &mut results)?;
            }
            "mcp_call" => {
                let (server, tool) = (text(step, "server"), text(step, "tool"));
                let outcome = match member(step, "max_rounds").as_u64() {
                    Some(rounds) => {
                        let rounds = usize::try_from(rounds).unwrap_or(usize::MAX);
                        ctx.mcp_call_with_rounds(server, tool, args, rounds).await
                    }
                    None => ctx.mcp_call(server, tool, args).await,
                }
                .map(tool_result);
                record(outcome, step, &mut results)?;
            }
            "spawn" => {
                let children: Vec<ChildSpec> =
                    serde_json::from_value(member(step, "children").clone())
                        .expect("a spawn step carries child specifications");
                let outcome = ctx
                    .spawn(children)
                    .await
                    .map(|children| json!({ "value": { "children": children } }));
                record(outcome, step, &mut results)?;
            }
            "join" => {
                let runs: Option<Vec<RunId>> = serde_json::from_value(member(step, "runs").clone())
                    .expect("a join step carries run IDs");
                let outcome = ctx
                    .join(runs)
                    .await
                    .map(|children| json!({ "value": { "children": children } }));
                record(outcome, step, &mut results)?;
            }
            "input" => {
                let prompt = text(step, "prompt");
                let outcome = match member(step, "schema") {
                    Value::Null => ctx.input(prompt).await,
                    schema => ctx.input_with_schema(prompt, schema.clone()).await,
                }
                .map(|value| json!({ "value": value }));
                record(outcome, step, &mut results)?;
            }
            "checkpoint" => {
                let outcome = ctx
                    .checkpoint(member(step, "label").as_str())
                    .await
                    .map(|()| json!({ "value": {} }));
                record(outcome, step, &mut results)?;
            }
            "emit" => ctx.emit(text(step, "name"), step.get("value").cloned()),
            "success" => {
                let output = member(step, "output").clone();
                return match member(step, "workspace").as_str() {
                    Some(workspace) => ctx.success_in(workspace, output),
                    None => ctx.success(output),
                };
            }
            "blocked" => return ctx.blocked(text(step, "reason"), member(step, "data").clone()),
            "fail" => {
                let error = serde_json::from_value(member(step, "error").clone())
                    .expect("a fail step carries an error object");
                return ctx.fail(error);
            }
            other => panic!("journal-echo has no step {other:?}"),
        }
    }
    ctx.success(json!({ "results": results }))
}

fn canonical(value: &Value) -> String {
    canonical_json(value)
}

/// Replay one conversation; the number of request lines checked.
fn replay(file: &str, limit: Option<usize>) -> usize {
    let path = protocol_dir().join(file);
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
    let mut controller = script::controller(journal_echo);
    if let Some(limit) = limit {
        controller = controller.with_journal_limit(limit);
    }
    let mut checked = 0;
    for (index, line) in text.lines().enumerate() {
        let at = format!("{file}:{}", index + 1);
        let line: Value =
            serde_json::from_str(line).unwrap_or_else(|error| panic!("{at}: {error}"));
        let request: DecideRequest = serde_json::from_value(line["request"].clone())
            .unwrap_or_else(|error| panic!("{at}: the request is not a decide request: {error}"));
        let id = request.id.clone();
        let call = DecideCall::from_request(request, index as u64);
        match (
            controller.decide_now(&call),
            line.get("reply"),
            line.get("error"),
        ) {
            (Ok(decision), Some(expected), None) => {
                let reply = serde_json::to_value(decision.to_reply(id)).unwrap();
                assert_eq!(
                    canonical(&reply),
                    canonical(expected),
                    "{at}: the reply differs from the fixture"
                );
            }
            (Err(error), None, Some(expected)) => {
                let wire = serde_json::to_value(&error).unwrap();
                assert_eq!(wire["code"], expected["code"], "{at}: {error:?}");
                assert_eq!(
                    canonical(&wire["data"]),
                    canonical(&expected["data"]),
                    "{at}: the error data differs from the fixture: {error:?}"
                );
                assert!(
                    wire["message"]
                        .as_str()
                        .is_some_and(|text| !text.is_empty()),
                    "{at}: the error has no message"
                );
            }
            (Ok(decision), _, _) => panic!("{at}: expected an error, decided {decision:?}"),
            (Err(error), _, _) => panic!("{at}: expected a reply, failed with {error:?}"),
        }
        checked += 1;
    }
    checked
}

#[test]
fn the_script_controller_replays_every_journal_conversation() {
    let mut conversations = 0;
    for (file, entry) in manifest_journal() {
        if entry.get("kind").and_then(Value::as_str) == Some("args-digests") {
            continue;
        }
        assert_eq!(entry["script"], "journal-echo", "{file}");
        let limit = entry
            .get("journal_limit")
            .and_then(Value::as_u64)
            .map(|limit| usize::try_from(limit).unwrap());
        let checked = replay(&file, limit);
        assert_eq!(
            Some(checked as u64),
            entry["pairs"].as_u64(),
            "{file}: the number of request lines differs from MANIFEST.json"
        );
        conversations += 1;
    }
    assert!(
        conversations >= 28,
        "only {conversations} journal conversations"
    );
    // A structured model call is an ordinary `model` entry, and so are the ask and trial helpers'
    // actions (section 6.8.3, revision 1.4).
    for file in ["echo-structured.jsonl", "echo-trial-ask.jsonl"] {
        assert!(
            manifest_journal().contains_key(&format!("fixtures/journal/{file}")),
            "MANIFEST.json lists {file}"
        );
    }
}

/// The digests of `args-digests.json`, by the action they pin, without the digest.
fn digest_cases() -> Vec<(Value, String)> {
    let path = protocol_dir().join("fixtures/journal/args-digests.json");
    let cases: Vec<Value> =
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).expect("a JSON array");
    cases
        .into_iter()
        .map(|case| {
            let mut action = case.as_object().unwrap().clone();
            let digest = action.remove("digest").expect("each case has a digest");
            (Value::Object(action), digest.as_str().unwrap().to_owned())
        })
        .collect()
}

/// `echo-trial-ask.jsonl` asks in the order the bindings' helpers do (section 6.8.3): an ask, then a
/// trial that forks, applies its patch on the fork, runs a check there and discards the fork; and
/// each request it records is a case of `args-digests.json`, so the digests the helpers are tested
/// against are the conversation's.
#[test]
fn the_trial_and_ask_conversation_pins_the_helpers_requests() {
    let text =
        std::fs::read_to_string(protocol_dir().join("fixtures/journal/echo-trial-ask.jsonl"))
            .unwrap();
    let cases = digest_cases();
    let mut asked = Vec::new();
    for line in text.lines() {
        let pair: Value = serde_json::from_str(line).unwrap();
        let action = &pair["reply"]["action"];
        if action["type"] == "finish" {
            continue;
        }
        let pending = &pair["reply"]["state"]["pending"];
        assert_eq!(pending["type"], action["type"], "{line}");
        assert_eq!(pending["name"], action["name"], "{line}");
        let action: Action = serde_json::from_value(action.clone()).unwrap();
        let digest = script::action_digest(&action).expect("a journaled action has a digest");
        assert_eq!(pending["args"], digest.as_str(), "{line}");
        asked.push(format!(
            "{} {}{}",
            pair["reply"]["action"]["type"].as_str().unwrap(),
            pair["reply"]["action"]["name"].as_str().unwrap(),
            pair["reply"]["action"]["workspace"]
                .as_str()
                .map(|workspace| format!(" on {workspace}"))
                .unwrap_or_default()
        ));
        if pair["reply"]["action"]["name"] != "check" {
            assert!(
                cases.iter().any(|(_, pinned)| pinned == digest.as_str()),
                "args-digests.json has no case for {line}"
            );
        }
    }
    assert_eq!(
        asked,
        [
            "model planner",
            "tool workspace.fork",
            "tool workspace.apply_patch on ws_2",
            "tool check on ws_2",
            "tool workspace.discard on ws_2",
        ]
    );
    let ask = &cases
        .iter()
        .find(|(case, _)| case["args"]["tools"][0]["name"] == "plan")
        .expect("args-digests.json pins the ask request")
        .0["args"];
    assert_eq!(
        ask["tools"][0]["description"],
        "Answer the request by calling plan with the result."
    );
    assert_eq!(ask["tools"][0]["input_schema"], json!({"type": "object"}));
    let content: Value = serde_json::from_str(ask["messages"][0]["content"].as_str().unwrap())
        .expect("the fields as JSON");
    assert_eq!(
        ask["messages"][0]["content"].as_str().unwrap(),
        canonical_json(&content),
        "the content is the RFC 8785 JSON of the fields"
    );
}

#[test]
fn action_digests_match_the_fixture() {
    let journal = manifest_journal();
    let file = journal
        .iter()
        .find(|(_, entry)| entry.get("kind").and_then(Value::as_str) == Some("args-digests"))
        .map(|(file, _)| file.clone())
        .expect("MANIFEST.json lists the args digests");
    let path = protocol_dir().join(&file);
    let cases: Vec<Value> =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).expect("a JSON array");
    assert!(cases.len() >= 19, "{file} has {} cases", cases.len());
    for kind in ["model", "tool", "input", "checkpoint", "spawn", "join"] {
        assert!(
            cases.iter().any(|case| case["type"] == kind),
            "{file} has no case of type {kind}"
        );
    }
    for case in &cases {
        let mut action = case.as_object().unwrap().clone();
        let expected = action.remove("digest").expect("each case has a digest");
        // `args: null` stands for a call without arguments, which a script makes as `{}`.
        if action.get("args") == Some(&Value::Null) {
            action.insert("args".to_owned(), json!({}));
        }
        let action: Action = serde_json::from_value(Value::Object(action))
            .unwrap_or_else(|error| panic!("{case}: {error}"));
        let digest = script::action_digest(&action).expect("a journaled action has a digest");
        assert_eq!(digest.as_str(), expected, "{case}");
    }
}
