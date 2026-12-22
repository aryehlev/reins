//! What a host serves on its own connection, after `hello` (revision 1.4): `run_info` in the
//! decide requests of a controller that negotiated it (section 6.1), the per-controller
//! capability sets of section 3.2, and `provide` (section 8.15) with its bounds (`host.*`).

mod support;

use std::sync::Arc;
use std::time::{Duration, Instant};

use reins_core::store::{MemoryStore, Store};
use reins_runtime::{ControllerSettings, HostSettings, RuntimeOptions, Settings};
use serde_json::{json, Value};
use support::*;

/// Every protocol capability a host may offer, with the host capability `provide` and
/// `run_info` (revision 1.4).
fn every_capability() -> Value {
    json!([
        "model",
        "tool",
        "finish",
        "fail",
        "input",
        "checkpoint",
        "signal",
        "emit",
        "verify",
        "workspaces",
        "budget",
        "run_info",
        "provide"
    ])
}

/// A run driven by the host's controller `controller`.
fn driven(run: &str, controller: &str, extra: Value) -> Value {
    let mut config = json!({
        "version": 1,
        "controller": {"kind": "host", "name": controller},
    });
    for (key, value) in extra.as_object().unwrap() {
        config[key] = value.clone();
    }
    start_params(run, json!({"goal": "test"}), config, None)
}

/// A tool whose arguments must have the integer `x`.
fn tool_x(name: &str) -> Value {
    json!({
        "name": name,
        "description": "A test tool.",
        "input_schema": {"type": "object", "properties": {"x": {"type": "integer"}}, "required": ["x"]},
        "effects": [],
        "idempotent": true,
    })
}

fn names(list: &Value) -> Vec<&str> {
    list.as_array()
        .unwrap()
        .iter()
        .map(|item| {
            item["name"]
                .as_str()
                .unwrap_or_else(|| item.as_str().unwrap())
        })
        .collect()
}

/// Finish the run whose decide request this is.
async fn finish(host: &Host, decide: &Value) {
    host.decide(
        decide,
        json!({}),
        json!({"type": "finish", "output": "done"}),
    )
    .await;
}

/// The raw line of every request of the runtime with this `op`.
fn sent(host: &Host, op: &str) -> Vec<Value> {
    host.lines
        .lock()
        .unwrap()
        .iter()
        .filter(|line| line["op"] == op)
        .cloned()
        .collect()
}

// --- run_info (section 6.1) ----------------------------------------------------------------

/// A host controller that negotiated `run_info` is told the run's tools in the order of
/// `config.tools` (not every tool the host serves), the roles of `config.models`,
/// `config.verify`, `config.grants` and `config.controller.options`, and nothing else of the
/// configuration: not the options of a model binding.
#[tokio::test]
async fn run_info_describes_the_run_to_a_controller_that_negotiated_it() {
    let host = Host::start();
    let result = host
        .hello_with(
            every_capability(),
            json!({
                "controllers": [{"name": "ctl"}],
                "tools": [tool_x("t1"), tool_x("t2"), tool_x("t3")],
                "models": [{"name": "hosted"}]
            }),
        )
        .await;
    let listed = result["capabilities"].as_array().unwrap();
    assert!(listed.contains(&json!("run_info")), "{result}");
    assert!(listed.contains(&json!("provide")), "{result}");
    let marker = "x-binding-option-marker-81723";
    host.ok(
        "start",
        driven(
            "r1",
            "ctl",
            json!({
                "controller": {"kind": "host", "name": "ctl", "options": {"depth": 2}},
                "tools": ["t3", "t1"],
                "models": {"coder": {"provider": "hosted", "model": "recorded-model",
                    "options": {"marker": marker}}},
                "verify": {"require": ["parity"]},
                "grants": ["exec"],
            }),
        ),
    )
    .await;
    let decide = host.next_request().await;
    let info = &decide["run_info"];
    let mut members: Vec<&String> = info.as_object().unwrap().keys().collect();
    members.sort();
    assert_eq!(
        members,
        ["grants", "models", "options", "tools", "verify"],
        "{decide}"
    );
    assert_eq!(names(&info["tools"]), ["t3", "t1"], "{decide}");
    assert_eq!(info["tools"][0], tool_x("t3"));
    assert_eq!(info["models"][0]["role"], "coder", "{decide}");
    assert_eq!(info["verify"], json!({"require": ["parity"]}));
    assert_eq!(info["grants"], json!(["exec"]));
    assert_eq!(info["options"], json!({"depth": 2}));
    let line = decide.to_string();
    assert!(!line.contains(marker), "{line}");
    assert!(!line.contains("recorded-model"), "{line}");
    host.decide(
        &decide,
        json!({}),
        json!({"type": "fail", "error": {"code": "blocked", "message": "no evidence"}}),
    )
    .await;
    assert_eq!(host.settle("r1").await["status"], "failed");
    host.close().await;
    host.assert_clean();
}

/// Without the capability no decide request has the member.
#[tokio::test]
async fn run_info_is_absent_without_the_capability() {
    let host = Host::start();
    host.hello(json!({"controllers": [{"name": "ctl"}], "tools": [tool_x("t")]}))
        .await;
    host.ok(
        "start",
        driven(
            "r1",
            "ctl",
            json!({"tools": ["t"], "policy": {"default": "allow"}}),
        ),
    )
    .await;
    let decide = host.next_request().await;
    finish(&host, &decide).await;
    host.settle("r1").await;
    let decides = sent(&host, "decide");
    assert_eq!(decides.len(), 1);
    assert!(decides[0].get("run_info").is_none(), "{}", decides[0]);
    host.close().await;
    host.assert_clean();
}

/// A run whose `run_info` would be over `controllers.run_info_bytes` is refused at `start`,
/// and no run is created; without the capability the bound does not apply.
#[tokio::test]
async fn run_info_over_the_bound_refuses_start() {
    let settings = Settings {
        controllers: ControllerSettings {
            run_info_bytes: 65_536,
        },
        ..Settings::default()
    };
    let mut large = tool_x("large");
    large["description"] = json!("d".repeat(70 * 1024));
    let provides = json!({"controllers": [{"name": "ctl"}], "tools": [large]});

    let host = Host::with(RuntimeOptions::new(settings.clone()));
    host.hello_with(every_capability(), provides.clone()).await;
    let error = host
        .err("start", driven("r1", "ctl", json!({"tools": ["large"]})))
        .await;
    assert_eq!(error["code"], "validation_failed", "{error}");
    assert_eq!(error["data"]["reason"], "too_large");
    assert_eq!(error["data"]["limit"], 65_536);
    assert_eq!(error["data"]["bound"], "controllers.run_info_bytes");
    assert_eq!(error["data"]["path"], "/config/tools");
    let error = host.err("result", json!({"run": "r1"})).await;
    assert_eq!(error["code"], "not_found");
    host.close().await;
    host.assert_clean();

    let host = Host::with(RuntimeOptions::new(settings));
    host.hello(provides).await;
    host.ok("start", driven("r1", "ctl", json!({"tools": ["large"]})))
        .await;
    let decide = host.next_request().await;
    finish(&host, &decide).await;
    assert_eq!(host.settle("r1").await["status"], "completed");
    host.close().await;
    host.assert_clean();
}

// --- per-controller capability sets (section 3.2) ------------------------------------------

/// A controller that declares capabilities in `provide` governs its runs by its own set, which
/// may hold a capability the connection did not negotiate; one that declares none keeps the
/// connection's set.
#[tokio::test]
async fn per_controller_sets_govern_their_runs() {
    let host = Host::start();
    host.hello_with(
        json!(["model", "tool", "finish", "fail", "provide"]),
        Value::Null,
    )
    .await;
    host.ok(
        "provide",
        json!({"provides": {"controllers": [
            {"name": "a", "capabilities": ["signal", "x_unknown"]},
            {"name": "b"}
        ]}}),
    )
    .await;

    host.ok("start", driven("ra", "a", json!({}))).await;
    let decide_a = host.next_request().await;
    // With `provide` negotiated the member `controller` is always sent.
    assert_eq!(decide_a["controller"], "a");
    host.ok("signal", json!({"run": "ra", "input": {"note": "go"}}))
        .await;

    host.ok("start", driven("rb", "b", json!({}))).await;
    let decide_b = host.next_request().await;
    assert_eq!(decide_b["controller"], "b");
    let error = host
        .err("signal", json!({"run": "rb", "input": {"note": "go"}}))
        .await;
    assert_eq!(error["code"], "unsupported_capability", "{error}");

    finish(&host, &decide_a).await;
    finish(&host, &decide_b).await;
    assert_eq!(host.settle("ra").await["status"], "completed");
    assert_eq!(host.settle("rb").await["status"], "completed");
    host.close().await;
    host.assert_clean();
}

/// A run is recovered on a new connection only when the controller's own set there holds the
/// run's capabilities: a connection that negotiates everything but whose controller declares
/// less cannot recover it.
#[tokio::test]
async fn recovery_on_a_connection_whose_controller_is_narrower_fails() {
    let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let options = || RuntimeOptions::new(Settings::default()).with_store(store.clone());
    let declaring = |capabilities: Value| {
        json!({"provides": {
            "controllers": [{"name": "ctl", "capabilities": capabilities}],
            "tools": [tool_x("t")]
        }})
    };
    let config = json!({
        "tools": ["t"],
        "policy": {"default": "deny", "rules": [{"tool": "t", "decision": "defer"}]}
    });

    let first = Host::with(options());
    first
        .hello_with(
            json!(["model", "tool", "finish", "fail", "provide"]),
            Value::Null,
        )
        .await;
    first
        .ok("provide", declaring(json!(["signal", "input"])))
        .await;
    first.ok("start", driven("r1", "ctl", config)).await;
    let decide = first.next_request().await;
    first
        .decide(
            &decide,
            json!({}),
            json!({"type": "tool", "name": "t", "args": {"x": 1}}),
        )
        .await;
    assert_eq!(first.settle("r1").await["status"], "awaiting_approval");
    first.close().await;
    first.assert_clean();

    // Every capability on the connection, but the controller declares only `input`.
    let narrower = Host::with(options());
    narrower.hello_with(every_capability(), Value::Null).await;
    narrower.ok("provide", declaring(json!(["input"]))).await;
    let error = narrower.err("resume", json!({"run": "r1"})).await;
    assert_eq!(error["code"], "internal", "{error}");
    assert!(
        error["message"].as_str().unwrap().contains("capabilities"),
        "{error}"
    );
    narrower.close().await;

    // The same declared set recovers it, on a connection that negotiates only the base.
    let same = Host::with(options());
    same.hello_with(
        json!(["model", "tool", "finish", "fail", "provide"]),
        Value::Null,
    )
    .await;
    same.ok("provide", declaring(json!(["signal", "input"])))
        .await;
    let pending = same.ok("result", json!({"run": "r1"})).await["pending"][0]["id"].clone();
    same.ok(
        "resolve",
        json!({"run": "r1", "request": pending, "response": {"decision": "deny"}}),
    )
    .await;
    let decide = same.next_request().await;
    assert_eq!(decide["event"]["error"]["code"], "denied");
    finish(&same, &decide).await;
    assert_eq!(same.settle("r1").await["status"], "completed");
    same.close().await;
    same.assert_clean();
}

/// A runtime that recovers the runs of `store` when a host connects.
fn recovering(store: &Arc<dyn Store>) -> RuntimeOptions {
    let settings = Settings {
        recover: true,
        ..Settings::default()
    };
    RuntimeOptions::new(settings).with_store(store.clone())
}

/// `hello` cannot carry the capabilities a controller declares: the host provides them right
/// after it, and the startup recovery waits for them.
#[tokio::test]
async fn a_startup_recovery_waits_for_the_capabilities_a_controller_declares() {
    let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let base = json!(["model", "tool", "finish", "fail", "provide"]);
    let hello = json!({"controllers": [{"name": "ctl"}]});
    let declared = json!({"provides": {
        "controllers": [{"name": "ctl", "capabilities": ["signal", "input"]}]
    }});
    let first = Host::with(RuntimeOptions::new(Settings::default()).with_store(store.clone()));
    first.hello_with(base.clone(), hello.clone()).await;
    first.ok("provide", declared.clone()).await;
    first.ok("start", driven("r1", "ctl", json!({}))).await;
    first.next_request().await;
    first.close().await;

    let second = Host::with(recovering(&store));
    second.hello_with(base, hello).await;
    assert!(second
        .try_next_request(Duration::from_millis(200))
        .await
        .is_none());
    second.ok("provide", declared).await;
    let decide = second.next_request().await;
    assert_eq!(decide["run"], "r1");
    finish(&second, &decide).await;
    assert_eq!(second.settle("r1").await["status"], "completed");
    second.close().await;
    second.assert_clean();
}

/// The same for a context builder and an observer: a run recovered without them would fail its
/// next model call, and go on unobserved.
#[tokio::test]
async fn a_startup_recovery_waits_for_context_builders_and_observers() {
    let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let hello = json!({"controllers": [{"name": "ctl"}], "models": [{"name": "coder"}]});
    let builder = json!({"provides": {"context_builders": [{"name": "notes"}]}});
    let config = json!({
        "models": {"coder": {"provider": "coder"}},
        "context": {"builder": "notes"},
    });
    let first = Host::with(RuntimeOptions::new(Settings::default()).with_store(store.clone()));
    first.hello_with(every_capability(), hello.clone()).await;
    first.ok("provide", builder.clone()).await;
    first.ok("start", driven("r1", "ctl", config)).await;
    first.next_request().await;
    first.close().await;

    let second = Host::with(recovering(&store));
    second.hello_with(every_capability(), hello).await;
    assert!(second
        .try_next_request(Duration::from_millis(200))
        .await
        .is_none());
    let mut both = builder;
    both["provides"]["observers"] = json!([{"name": "audit"}]);
    second.ok("provide", both).await;
    // The observer hears of the recovery, and the controller is asked again.
    let mut asked = [second.next_request().await, second.next_request().await];
    asked.sort_by_key(|request| request["op"].to_string());
    let [decide, observe] = asked;
    assert_eq!(observe["capability"], "observer:audit", "{observe}");
    second
        .decide(
            &decide,
            json!({}),
            json!({"type": "model", "name": "coder", "args": {
                "messages": [{"role": "user", "content": "Summarize."}], "max_tokens": 64
            }}),
        )
        .await;
    let invoke = second.next_request().await;
    assert_eq!(invoke["capability"], "context:notes", "{invoke}");
    second.close().await;
    second.assert_clean();
}

/// A host that provides nothing more, and asks for nothing, has its runs recovered all the same.
#[tokio::test]
async fn a_startup_recovery_does_not_wait_for_a_host_that_provides_nothing_more() {
    let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let hello = json!({"controllers": [{"name": "ctl"}]});
    let first = Host::with(RuntimeOptions::new(Settings::default()).with_store(store.clone()));
    first.hello_with(every_capability(), hello.clone()).await;
    first.ok("start", driven("r1", "ctl", json!({}))).await;
    first.next_request().await;
    first.close().await;
    for asks in [false, true] {
        let second = Host::with(recovering(&store));
        second.hello_with(every_capability(), hello.clone()).await;
        let asked = Instant::now();
        if asks {
            second.ok("result", json!({"run": "r1"})).await;
        }
        assert_eq!(second.next_request().await["run"], "r1");
        // Any request ends the wait.
        assert!(!asks || asked.elapsed() < Duration::from_secs(2));
        second.close().await;
        second.assert_clean();
    }
}

// --- provide (section 8.15) ----------------------------------------------------------------

/// `provide` adds a controller and a tool for later runs, answers what the host provides
/// afterwards, and a withdrawal removes them again.
#[tokio::test]
async fn provide_adds_a_controller_for_later_runs() {
    let host = Host::start();
    host.hello_with(every_capability(), Value::Null).await;
    let error = host
        .err(
            "start",
            driven(
                "r0",
                "c",
                json!({"tools": ["t"], "policy": {"default": "allow"}}),
            ),
        )
        .await;
    assert_eq!(error["code"], "validation_failed");
    assert_eq!(error["data"]["stage"], "config");

    let result = host
        .ok(
            "provide",
            json!({"provides": {"controllers": [{"name": "c"}], "tools": [tool_x("t")]}}),
        )
        .await;
    assert_eq!(
        result,
        json!({"provides": {"controllers": ["c"], "tools": ["t"], "models": [], "policies": [],
            "context_builders": [], "observers": []}})
    );
    host.ok(
        "start",
        driven(
            "r1",
            "c",
            json!({"tools": ["t"], "policy": {"default": "allow"}}),
        ),
    )
    .await;
    let decide = host.next_request().await;
    host.decide(
        &decide,
        json!({}),
        json!({"type": "tool", "name": "t", "args": {"x": 1}}),
    )
    .await;
    let invoke = host.next_request().await;
    assert_eq!(invoke["capability"], "tool:t");
    host.reply_value(&invoke, json!({"ok": true})).await;
    let decide = host.next_request().await;
    finish(&host, &decide).await;
    assert_eq!(host.settle("r1").await["status"], "completed");

    // Withdrawn, they refuse a later start; a name the host does not provide is ignored.
    let result = host
        .ok(
            "provide",
            json!({"withdraw": {"controllers": ["c"], "tools": ["t", "never"]}}),
        )
        .await;
    assert_eq!(result["provides"]["controllers"], json!([]));
    assert_eq!(result["provides"]["tools"], json!([]));
    let error = host
        .err(
            "start",
            driven(
                "r2",
                "c",
                json!({"tools": ["t"], "policy": {"default": "allow"}}),
            ),
        )
        .await;
    assert_eq!(error["code"], "validation_failed");
    host.close().await;
    host.assert_clean();
}

/// A tool withdrawn while a run is active is missing for that run: the call fails with
/// `unsupported_capability` and no `invoke` is sent.
#[tokio::test]
async fn withdrawn_tool_is_missing_for_an_active_run() {
    let host = Host::start();
    host.hello_with(
        every_capability(),
        json!({"controllers": [{"name": "ctl"}], "tools": [tool_x("t")]}),
    )
    .await;
    host.ok(
        "start",
        driven(
            "r1",
            "ctl",
            json!({"tools": ["t"], "policy": {"default": "allow"}}),
        ),
    )
    .await;
    let decide = host.next_request().await;
    // The run was told about the tool.
    assert_eq!(names(&decide["run_info"]["tools"]), ["t"]);
    host.ok("provide", json!({"withdraw": {"tools": ["t"]}}))
        .await;
    host.decide(
        &decide,
        json!({}),
        json!({"type": "tool", "name": "t", "args": {"x": 1}}),
    )
    .await;
    let decide = host.next_request().await;
    assert_eq!(decide["op"], "decide", "{decide}");
    let error = &decide["event"]["error"];
    assert_eq!(error["code"], "unsupported_capability", "{decide}");
    assert_eq!(error["data"]["capability"], "tool:t");
    finish(&host, &decide).await;
    assert_eq!(host.settle("r1").await["status"], "completed");
    assert!(sent(&host, "invoke").is_empty());
    host.close().await;
    host.assert_clean();
}

/// A tool replaced by `provide` keeps the spec an active run resolved; a later run gets the new
/// one.
#[tokio::test]
async fn replaced_tool_keeps_the_resolved_spec_for_active_runs() {
    let host = Host::start();
    host.hello_with(
        every_capability(),
        json!({"controllers": [{"name": "ctl"}], "tools": [tool_x("t")]}),
    )
    .await;
    host.ok(
        "start",
        driven(
            "r1",
            "ctl",
            json!({"tools": ["t"], "policy": {"default": "allow"}}),
        ),
    )
    .await;
    let first = host.next_request().await;
    let mut replaced = tool_x("t");
    replaced["input_schema"] =
        json!({"type": "object", "properties": {"y": {"type": "string"}}, "required": ["y"]});
    host.ok("provide", json!({"provides": {"tools": [replaced]}}))
        .await;
    host.ok(
        "start",
        driven(
            "r2",
            "ctl",
            json!({"tools": ["t"], "policy": {"default": "allow"}}),
        ),
    )
    .await;
    let second = host.next_request().await;
    assert_eq!(
        second["run_info"]["tools"][0]["input_schema"]["required"],
        json!(["y"])
    );

    // r1 calls `t` with the arguments of the spec it resolved: the tool is invoked.
    host.decide(
        &first,
        json!({}),
        json!({"type": "tool", "name": "t", "args": {"x": 1}}),
    )
    .await;
    let invoke = host.next_request().await;
    assert_eq!(invoke["capability"], "tool:t", "{invoke}");
    assert_eq!(invoke["args"], json!({"x": 1}));
    host.reply_value(&invoke, json!({"ok": true})).await;
    let decide = host.next_request().await;
    assert_eq!(decide["event"]["type"], "tool");
    assert!(decide["event"].get("error").is_none(), "{decide}");
    finish(&host, &decide).await;

    // r2 resolved the new spec: the same arguments are invalid there.
    host.decide(
        &second,
        json!({}),
        json!({"type": "tool", "name": "t", "args": {"x": 1}}),
    )
    .await;
    let decide = host.next_request().await;
    assert_eq!(decide["op"], "decide", "{decide}");
    assert_eq!(
        decide["event"]["error"]["code"], "validation_failed",
        "{decide}"
    );
    finish(&host, &decide).await;
    assert_eq!(host.settle("r1").await["status"], "completed");
    assert_eq!(host.settle("r2").await["status"], "completed");
    host.close().await;
    host.assert_clean();
}

/// A `provide` that fails changes nothing: a name twice within one kind, or a name both added
/// and withdrawn, refuses the whole request with the path of the offending member.
#[tokio::test]
async fn provide_is_atomic() {
    let host = Host::start();
    host.hello_with(every_capability(), json!({"tools": [tool_x("kept")]}))
        .await;
    let error = host
        .err(
            "provide",
            json!({"provides": {
                "controllers": [{"name": "c"}],
                "tools": [tool_x("a"), tool_x("b"), tool_x("a")]
            }, "withdraw": {"tools": ["kept"]}}),
        )
        .await;
    assert_eq!(error["code"], "invalid_message", "{error}");
    assert_eq!(error["data"]["path"], "/params/provides/tools/2/name");
    let error = host
        .err(
            "provide",
            json!({"provides": {"controllers": [{"name": "c"}], "tools": [tool_x("a")]},
                "withdraw": {"tools": ["kept", "a"]}}),
        )
        .await;
    assert_eq!(error["code"], "invalid_message", "{error}");
    assert_eq!(error["data"]["path"], "/params/withdraw/tools/1");
    let error = host
        .err(
            "provide",
            json!({"provides": {"controllers": [{"name": "c"}]},
                "withdraw": {"tools": ["kept", "kept"]}}),
        )
        .await;
    // The schema refuses a name twice in one list of `withdraw`.
    assert_eq!(error["code"], "invalid_message", "{error}");
    assert_eq!(error["data"]["path"], "/params/withdraw/tools");

    // Nothing changed: `c` and `a` are not provided, `kept` still is.
    let error = host
        .err("start", driven("r1", "c", json!({"tools": ["a"]})))
        .await;
    assert_eq!(error["code"], "validation_failed");
    let result = host
        .ok("provide", json!({"withdraw": {"tools": ["never"]}}))
        .await;
    assert_eq!(result["provides"]["tools"], json!(["kept"]));
    assert_eq!(result["provides"]["controllers"], json!([]));
    host.close().await;
    host.assert_clean();
}

/// `provide` needs the host capability `provide`, and `hello` first.
#[tokio::test]
async fn provide_without_capability_is_unsupported_capability() {
    let host = Host::start();
    host.hello(json!({"controllers": [{"name": "ctl"}]})).await;
    let error = host
        .err("provide", json!({"provides": {"tools": [tool_x("t")]}}))
        .await;
    assert_eq!(error["code"], "unsupported_capability", "{error}");
    assert_eq!(error["data"]["capability"], "provide");
    host.close().await;
    host.assert_clean();
}

#[tokio::test]
async fn provide_before_hello_is_hello_required() {
    let host = Host::start();
    let error = host
        .err("provide", json!({"provides": {"tools": [tool_x("t")]}}))
        .await;
    assert_eq!(error["code"], "conflict", "{error}");
    assert_eq!(error["data"]["reason"], "hello_required");
    host.close().await;
    host.assert_clean();
}

/// `host.max_tools` bounds the tools a connection provides, the tools of `hello` counted;
/// `hello` itself is not bounded, and a refused `provide` changes nothing.
#[tokio::test]
async fn provide_bounds() {
    let settings = Settings {
        host: HostSettings {
            max_tools: 2,
            ..HostSettings::default()
        },
        ..Settings::default()
    };
    let host = Host::with(RuntimeOptions::new(settings.clone()));
    host.hello_with(
        every_capability(),
        json!({"controllers": [{"name": "ctl"}], "tools": [tool_x("t1")]}),
    )
    .await;
    host.ok("provide", json!({"provides": {"tools": [tool_x("t2")]}}))
        .await;
    let error = host
        .err(
            "provide",
            json!({"provides": {"tools": [tool_x("t3")], "controllers": [{"name": "c3"}]}}),
        )
        .await;
    assert_eq!(error["code"], "invalid_message", "{error}");
    assert_eq!(error["data"]["reason"], "too_large");
    assert_eq!(error["data"]["limit"], 2);
    assert_eq!(error["data"]["bound"], "host.max_tools");
    assert_eq!(error["data"]["path"], "/params/provides/tools");
    let error = host
        .err("start", driven("r1", "c3", json!({"tools": ["t3"]})))
        .await;
    assert_eq!(error["code"], "validation_failed");
    // Replacing one for another stays within the bound.
    let result = host
        .ok(
            "provide",
            json!({"provides": {"tools": [tool_x("t3")]}, "withdraw": {"tools": ["t1"]}}),
        )
        .await;
    assert_eq!(result["provides"]["tools"], json!(["t2", "t3"]));
    host.close().await;
    host.assert_clean();

    // Over the bound in `hello`: accepted, and a `provide` that does not add is too.
    let host = Host::with(RuntimeOptions::new(settings));
    host.hello_with(
        every_capability(),
        json!({"tools": [tool_x("t1"), tool_x("t2"), tool_x("t3")]}),
    )
    .await;
    host.ok("provide", json!({"provides": {"tools": [tool_x("t1")]}}))
        .await;
    let error = host
        .err("provide", json!({"provides": {"tools": [tool_x("t4")]}}))
        .await;
    assert_eq!(error["data"]["reason"], "too_large", "{error}");
    host.close().await;
    host.assert_clean();
}

/// A policy withdrawn while a run is active denies (fails closed), with `data.source`
/// `policy` and `data.reason` `withdrawn`; the host is not asked.
#[tokio::test]
async fn withdrawn_policy_fails_closed() {
    let host = Host::start();
    host.hello_with(
        every_capability(),
        json!({"controllers": [{"name": "ctl"}], "tools": [tool_x("t")],
            "policies": [{"name": "gate"}]}),
    )
    .await;
    host.ok(
        "start",
        driven(
            "r1",
            "ctl",
            json!({"tools": ["t"], "policy": {"kind": "host", "name": "gate"}}),
        ),
    )
    .await;
    let decide = host.next_request().await;
    host.ok("provide", json!({"withdraw": {"policies": ["gate"]}}))
        .await;
    host.decide(
        &decide,
        json!({}),
        json!({"type": "tool", "name": "t", "args": {"x": 1}}),
    )
    .await;
    let decide = host.next_request().await;
    assert_eq!(decide["op"], "decide", "{decide}");
    let error = &decide["event"]["error"];
    assert_eq!(error["code"], "denied", "{decide}");
    assert_eq!(error["data"]["source"], "policy");
    assert_eq!(error["data"]["reason"], "withdrawn");
    finish(&host, &decide).await;
    assert_eq!(host.settle("r1").await["status"], "completed");
    assert!(sent(&host, "invoke").is_empty());
    host.close().await;
    host.assert_clean();
}

/// A controller withdrawn while its decide request is in flight: the reply is accepted (the
/// check is made when a request is formed), and the next decide request fails the run with
/// `controller_failed`, cause `not_found` naming the controller.
#[tokio::test]
async fn withdrawn_controller_fails_the_next_decision() {
    let host = Host::start();
    host.hello_with(
        every_capability(),
        json!({"controllers": [{"name": "ctl"}], "tools": [tool_x("t")]}),
    )
    .await;
    host.ok(
        "start",
        driven(
            "r1",
            "ctl",
            json!({"tools": ["t"], "policy": {"default": "allow"}}),
        ),
    )
    .await;
    let decide = host.next_request().await;
    host.ok("provide", json!({"withdraw": {"controllers": ["ctl"]}}))
        .await;
    host.decide(
        &decide,
        json!({}),
        json!({"type": "tool", "name": "t", "args": {"x": 1}}),
    )
    .await;
    let invoke = host.next_request().await;
    assert_eq!(invoke["capability"], "tool:t", "{invoke}");
    host.reply_value(&invoke, json!({"ok": true})).await;
    let result = host.settle("r1").await;
    assert_eq!(result["status"], "failed", "{result}");
    let error = &result["error"];
    assert_eq!(error["code"], "controller_failed", "{result}");
    assert_eq!(error["data"]["cause"]["code"], "not_found", "{result}");
    assert_eq!(error["data"]["cause"]["data"]["controller"], "ctl");
    assert_eq!(sent(&host, "decide").len(), 1);
    host.close().await;
    host.assert_clean();
}

/// A model withdrawn while a run is active: the call fails with `model_failed`, its cause
/// `unsupported_capability` `model:<name>`, and the host is not asked.
#[tokio::test]
async fn withdrawn_model_fails_the_call() {
    let host = Host::start();
    host.hello_with(
        every_capability(),
        json!({"controllers": [{"name": "ctl"}], "models": [{"name": "hosted"}]}),
    )
    .await;
    host.ok(
        "start",
        driven(
            "r1",
            "ctl",
            json!({"models": {"coder": {"provider": "hosted"}}}),
        ),
    )
    .await;
    let decide = host.next_request().await;
    host.ok("provide", json!({"withdraw": {"models": ["hosted"]}}))
        .await;
    host.decide(
        &decide,
        json!({}),
        json!({"type": "model", "name": "coder", "args": {"q": 1}}),
    )
    .await;
    let decide = host.next_request().await;
    assert_eq!(decide["op"], "decide", "{decide}");
    let error = &decide["event"]["error"];
    assert_eq!(error["code"], "model_failed", "{decide}");
    assert_eq!(error["data"]["cause"]["code"], "unsupported_capability");
    assert_eq!(error["data"]["cause"]["data"]["capability"], "model:hosted");
    finish(&host, &decide).await;
    assert_eq!(host.settle("r1").await["status"], "completed");
    assert!(sent(&host, "invoke").is_empty());
    host.close().await;
    host.assert_clean();
}

/// A context builder withdrawn while a run is active: the model call fails with the error an
/// unknown builder gives (section 8.15), which is also what `start` answers from then on, and
/// neither the builder nor the model is asked.
#[tokio::test]
async fn withdrawn_context_builder_fails_the_call_as_an_unknown_one() {
    let host = Host::start();
    host.hello_with(
        every_capability(),
        json!({"controllers": [{"name": "ctl"}], "models": [{"name": "hosted"}]}),
    )
    .await;
    host.ok(
        "provide",
        json!({"provides": {"context_builders": [{"name": "notes"}]}}),
    )
    .await;
    let extra = json!({
        "models": {"coder": {"provider": "hosted"}},
        "context": {"builder": "notes"},
    });
    host.ok("start", driven("r1", "ctl", extra.clone())).await;
    let decide = host.next_request().await;
    host.ok(
        "provide",
        json!({"withdraw": {"context_builders": ["notes"]}}),
    )
    .await;
    host.decide(
        &decide,
        json!({}),
        json!({"type": "model", "name": "coder", "args": {"q": 1}}),
    )
    .await;
    let decide = host.next_request().await;
    assert_eq!(decide["op"], "decide", "{decide}");
    let error = &decide["event"]["error"];
    assert_eq!(error["code"], "validation_failed", "{decide}");
    assert_eq!(error["data"]["stage"], "config", "{decide}");
    assert_eq!(error["data"]["path"], "/config/context/builder", "{decide}");
    finish(&host, &decide).await;
    assert_eq!(host.settle("r1").await["status"], "completed");
    assert!(sent(&host, "invoke").is_empty());

    let refused = host.err("start", driven("r2", "ctl", extra)).await;
    assert_eq!(&refused, error, "an unknown builder");
    host.close().await;
    host.assert_clean();
}

// --- adversarial ---------------------------------------------------------------------------

/// Pipelined `provide` requests are applied in the order they were read: each reply shows the
/// state after its own request, and the last one's is what later runs see.
#[tokio::test]
async fn pipelined_provides_apply_in_read_order() {
    let host = Host::start();
    host.hello_with(
        every_capability(),
        json!({"controllers": [{"name": "ctl"}]}),
    )
    .await;
    let count = 1025;
    let requests = (0..count)
        .map(|index| {
            if index % 2 == 0 {
                json!({"provides": {"tools": [tool_x("t")]}})
            } else {
                json!({"withdraw": {"tools": ["t"]}})
            }
        })
        .collect();
    let replies = host.pipeline("provide", requests).await;
    for (index, reply) in replies.iter().enumerate() {
        let expected = if index % 2 == 0 {
            json!(["t"])
        } else {
            json!([])
        };
        assert_eq!(
            reply["result"]["provides"]["tools"], expected,
            "{index}: {reply}"
        );
    }
    host.ok(
        "start",
        driven(
            "r1",
            "ctl",
            json!({"tools": ["t"], "policy": {"default": "allow"}}),
        ),
    )
    .await;
    let decide = host.next_request().await;
    finish(&host, &decide).await;
    assert_eq!(host.settle("r1").await["status"], "completed");
    host.close().await;
    host.assert_clean();
}

/// A `provide` that swaps a controller and its tool for another pair, racing a `start` that
/// names the new pair: the run sees both or neither, never the controller without its tool.
#[tokio::test]
async fn a_start_racing_provide_sees_all_of_it_or_none() {
    let host = Host::start();
    host.hello_with(
        every_capability(),
        json!({"controllers": [{"name": "c0"}], "tools": [tool_x("t0")]}),
    )
    .await;
    for index in 1..=100 {
        let (controller, tool) = (format!("c{index}"), format!("t{index}"));
        let (previous_controller, previous_tool) =
            (format!("c{}", index - 1), format!("t{}", index - 1));
        let run = format!("r{index}");
        let provide = host.request(
            "provide",
            json!({"provides": {"controllers": [{"name": controller}], "tools": [tool_x(&tool)]},
                "withdraw": {"controllers": [previous_controller], "tools": [previous_tool]}}),
        );
        let start = host.request("start", driven(&run, &controller, json!({"tools": [tool]})));
        let (provided, reply) = tokio::join!(provide, start);
        assert!(provided.get("result").is_some(), "{provided}");
        if reply.get("result").is_some() {
            let decide = host.next_request().await;
            finish(&host, &decide).await;
            assert_eq!(host.settle(&run).await["status"], "completed");
        } else {
            let error = &reply["error"];
            assert_eq!(error["code"], "validation_failed", "{reply}");
            // The controller is looked up first: a run that found it found its tool too.
            assert_eq!(error["data"]["path"], "/config/controller", "{reply}");
        }
    }
    host.close().await;
    host.assert_clean();
}
