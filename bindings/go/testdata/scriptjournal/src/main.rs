//! Test helper of the Go binding: runs Rust script controllers (`reins_core::script`) so that the
//! Go tests can check that a journal written by either language is replayed by the other.
//!
//! It is not part of the Rust workspace. The Go test `TestScriptJournalsAreSharedWithRust`
//! generates a manifest for it under `target/`, builds it with cargo and talks to it over
//! standard input and output, one JSON object per line:
//!
//! * in: `{"script": "repair" | "probe" | "echo" | "unstable" | "deferred" | "children" | "mcp",
//!   "request": <DecideRequest>}`
//! * out: `{"reply": <DecideReply>}` or `{"error": <ErrorObject>}`
//!
//! The scripts are the same as in `bindings/go/script_journal_test.go`,
//! `bindings/go/script_edge_test.go` and `bindings/go/script_children_test.go`; `repair` is the one
//! in `core/tests/script.rs`.

use std::io::{BufRead, Write};
use std::sync::atomic::{AtomicUsize, Ordering};

use reins_core::controller::DecideCall;
use reins_core::script::{self, ScriptContext, ScriptController};
use reins_protocol::controller::{ChildSpec, DecideRequest};
use serde_json::{json, Value};

fn repair() -> ScriptController {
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

/// Every feature of the script context: emits before, between and after actions, null
/// arguments, a tool on a named workspace, checkpoints with and without a label, input, the
/// three ways to end and an error propagated with `?`.
fn probe() -> ScriptController {
    script::controller(|ctx: ScriptContext| async move {
        let n = ctx.task()["n"].as_i64().unwrap_or(1);
        ctx.emit("x_begin", Some(json!({"n": n})));
        let mut notes = Vec::new();
        for i in 0..n {
            ctx.emit("x_step", Some(json!(i)));
            let out = ctx
                .model(
                    "coder",
                    json!({"i": i, "ratio": 0.5, "text": "é\u{2028}<&>\u{1F600}"}),
                )
                .await?;
            notes.push(out["note"].clone());
        }
        ctx.emit("x_models_done", None);
        let read = ctx.tool("workspace.read", Value::Null).await?;
        let other = match ctx
            .tool_in("ws_2", "workspace.read", json!({"path": "a.txt"}))
            .await
        {
            Ok(output) => output.value,
            Err(error) => json!({"code": error.code}),
        };
        ctx.checkpoint(Some("half")).await?;
        ctx.checkpoint(None).await?;
        let answer = ctx.input("which ending?").await?;
        if answer == json!("blocked") {
            return ctx.blocked("asked to stop", json!("a detail that is not an object"));
        }
        if answer == json!("workspace") {
            return ctx.success_in("ws_2", json!({"notes": notes}));
        }
        if answer == json!("fail") {
            let error = serde_json::from_value(json!({
                "code": "x_probe",
                "message": "asked to fail",
                "retryable": false,
                "data": {}
            }))
            .expect("an error object");
            return ctx.fail(error);
        }
        if answer == json!("tool error") {
            ctx.tool("missing", json!({})).await?;
        }
        ctx.success(json!({
            "notes": notes,
            "read": read.value,
            "evidence": read.evidence,
            "other": other,
            "answer": answer,
        }))
    })
}

/// Performs the calls its input lists, in order, and returns what each gave: the edge cases of
/// arguments (names, nesting, numbers, Unicode) come from the test, not from this program.
fn echo() -> ScriptController {
    script::controller(|ctx: ScriptContext| async move {
        let calls = ctx.task()["calls"].as_array().cloned().unwrap_or_default();
        let mut results = Vec::new();
        for call in calls {
            let kind = call["kind"].as_str().unwrap_or("");
            let name = call["name"].as_str().unwrap_or("");
            let args = call["args"].clone();
            let outcome = match kind {
                "model" => ctx.model(name, args).await,
                "tool" => ctx
                    .tool(name, args)
                    .await
                    .map(|output| json!({"value": output.value, "evidence": output.evidence})),
                "tool_in" => ctx
                    .tool_in(call["workspace"].as_str().unwrap_or(""), name, args)
                    .await
                    .map(|output| json!({"value": output.value, "evidence": output.evidence})),
                "input" => ctx.input(call["prompt"].as_str().unwrap_or("")).await,
                "checkpoint" => ctx
                    .checkpoint(call["label"].as_str())
                    .await
                    .map(|()| Value::Null),
                "emit" => {
                    ctx.emit(name, call.get("data").cloned());
                    Ok(Value::Null)
                }
                other => return ctx.blocked(&format!("unknown kind {other}"), Value::Null),
            };
            results.push(match outcome {
                Ok(value) => json!({"ok": value}),
                Err(error) => json!({"error": error}),
            });
        }
        ctx.success(json!({"results": results}))
    })
}

/// Two actions created before either is awaited, then awaited in the other order. An action is
/// asked for when it is first awaited (polled), so `b` is the first step and `a` the second; an
/// action that is never awaited is never asked for. Python and TypeScript actions are lazy the
/// same way; a Go call blocks, so the Go version calls `b`, then `a`.
fn deferred() -> ScriptController {
    script::controller(|ctx: ScriptContext| async move {
        let a = ctx.tool("a", json!({"n": 1}));
        let b = ctx.tool("b", json!({"n": 2}));
        let second = b.await?;
        let first = a.await?;
        drop(ctx.tool("never", json!({})));
        ctx.success(json!({"a": first.value, "b": second.value}))
    })
}

/// How many times the unstable script ran in this process: what it asks for depends on it,
/// which no journal records.
static UNSTABLE_RUNS: AtomicUsize = AtomicUsize::new(0);

/// A script that breaks the determinism rule in the way its input's `mode` names: `order`
/// swaps two tool calls, `args` changes an argument, `fewer` ends early, `extra` asks for one
/// more action before the recorded ones, on every other run.
fn unstable() -> ScriptController {
    script::controller(|ctx: ScriptContext| async move {
        let odd = UNSTABLE_RUNS.fetch_add(1, Ordering::SeqCst) % 2 == 1;
        let mode = ctx.task()["mode"].as_str().unwrap_or("").to_owned();
        match (mode.as_str(), odd) {
            ("order", true) => {
                ctx.tool("b", json!({"n": 2})).await?;
                ctx.tool("a", json!({"n": 1})).await?;
            }
            ("args", true) => {
                ctx.tool("a", json!({"n": 1, "at": "second run"})).await?;
                ctx.tool("b", json!({"n": 2})).await?;
            }
            ("fewer", true) => {}
            ("extra", true) => {
                ctx.checkpoint(Some("extra")).await?;
                ctx.tool("a", json!({"n": 1})).await?;
                ctx.tool("b", json!({"n": 2})).await?;
            }
            _ => {
                ctx.tool("a", json!({"n": 1})).await?;
                ctx.tool("b", json!({"n": 2})).await?;
            }
        }
        ctx.success(Value::Null)
    })
}

/// Child runs: spawns the children of the task, joins the first by its run ID (a refusal is part
/// of the output), then every other child.
fn children() -> ScriptController {
    script::controller(|ctx: ScriptContext| async move {
        let specs: Vec<ChildSpec> =
            serde_json::from_value(ctx.task()["children"].clone()).unwrap_or_default();
        let spawned = match ctx.spawn(specs).await {
            Ok(spawned) => spawned,
            Err(error) => return ctx.blocked("the spawn failed", json!({"cause": error})),
        };
        let first = match ctx.join(Some(vec![spawned[0].run.clone()])).await {
            Ok(results) => json!({"ok": results}),
            Err(error) => json!({"error": error}),
        };
        let rest = match ctx.join(None).await {
            Ok(results) => results,
            Err(error) => return ctx.blocked("the join failed", json!({"cause": error})),
        };
        ctx.success(json!({"spawned": spawned, "first": first, "rest": rest}))
    })
}

/// A tool of an MCP server that asks for input: `mcp_call_with_rounds` with the task's rounds.
fn mcp() -> ScriptController {
    script::controller(|ctx: ScriptContext| async move {
        let rounds = ctx.task()["rounds"].as_u64().unwrap_or(8) as usize;
        let args = ctx.task()["args"].clone();
        match ctx
            .mcp_call_with_rounds("tracker", "create_issue", args, rounds)
            .await
        {
            Ok(output) => ctx.success(json!({"value": output.value, "evidence": output.evidence})),
            Err(error) => ctx.success(json!({"error": error})),
        }
    })
}

fn main() {
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    for line in stdin.lock().lines() {
        let line = line.expect("stdin");
        if line.trim().is_empty() {
            continue;
        }
        let message: Value = serde_json::from_str(&line).expect("a JSON line");
        let script = match message["script"].as_str() {
            Some("repair") => repair(),
            Some("probe") => probe(),
            Some("echo") => echo(),
            Some("unstable") => unstable(),
            Some("deferred") => deferred(),
            Some("children") => children(),
            Some("mcp") => mcp(),
            other => panic!("unknown script {other:?}"),
        };
        let request: DecideRequest =
            serde_json::from_value(message["request"].clone()).expect("a decide request");
        let id = request.id.clone();
        let call = DecideCall::from_request(request, 0);
        let out = match script.decide_now(&call) {
            Ok(decision) => json!({"reply": decision.to_reply(id)}),
            Err(error) => json!({"error": error}),
        };
        writeln!(stdout, "{out}").expect("stdout");
        stdout.flush().expect("flush");
    }
}
