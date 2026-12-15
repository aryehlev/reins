//! Measures whether splitting the run record into hot and cold parts would pay off.
//!
//! The engine replaces the whole run record with every commit. A store could keep the parts that
//! never change after `start` (the task, the configuration, the negotiated capabilities, the
//! controller name) in a separate row and write only the rest. This program measures the two
//! things that decide whether that is worth it:
//!
//! 1. how large the record and its unchanging part are, commit by commit, in a run with a model
//!    call, a deferred patch, an approval, checks with evidence and a verified finish;
//! 2. what a commit costs on SQLite as a function of the record size, with both durability
//!    settings, so that the bytes a split would save can be priced.
//!
//! Run it with `cargo run --release -p reins-sqlite --example record_split`. The numbers depend on
//! the machine and its disk; `adapters/sqlite/README.md` quotes one run.

use std::sync::{Arc, Mutex};
use std::time::Instant;

use async_trait::async_trait;
use reins_core::controller::{DecideCall, Decision, FnController};
use reins_core::engine::Engine;
use reins_core::model::ScriptedProvider;
use reins_core::store::{
    ArtifactRecord, Commit, EffectRecord, LeaseChange, Store, StoreError, StoredRun,
};
use reins_core::tool::{ScriptedTool, ToolOutput};
use reins_core::workspace::MemoryWorkspaces;
use reins_protocol::capability::{Capability, CapabilitySet};
use reins_protocol::common::{EffectClass, RunStatus};
use reins_protocol::controller::{Action, ControllerEvent};
use reins_protocol::host::{ApprovalResponse, ResolveResponse, StartParams, Task};
use reins_protocol::ident::{EffectId, RunId};
use reins_protocol::ErrorObject;
use reins_sqlite::{Durability, SqliteOptions, SqliteStore};
use serde_json::{json, Value};

/// The members of the record that `start` writes and no later commit changes.
const COLD: [&str; 5] = ["run", "task", "config", "controller", "capabilities"];

/// A store that remembers the size of every committed record, and of its unchanging part.
struct Sizes {
    inner: SqliteStore,
    sizes: Mutex<Vec<(usize, usize)>>,
}

impl Sizes {
    fn note(&self, record: &Value) {
        let total = serde_json::to_vec(record).unwrap().len();
        let cold: Value = COLD
            .iter()
            .filter_map(|member| {
                record
                    .get(*member)
                    .map(|value| (member.to_string(), value.clone()))
            })
            .collect::<serde_json::Map<_, _>>()
            .into();
        let cold = serde_json::to_vec(&cold).unwrap().len();
        self.sizes.lock().unwrap().push((total, cold));
    }
}

#[async_trait]
impl Store for Sizes {
    async fn create(&self, commit: Commit) -> Result<u64, StoreError> {
        self.note(&commit.record);
        self.inner.create(commit).await
    }
    async fn load(&self, run: &RunId) -> Result<Option<StoredRun>, StoreError> {
        self.inner.load(run).await
    }
    async fn commit(&self, commit: Commit) -> Result<u64, StoreError> {
        self.note(&commit.record);
        self.inner.commit(commit).await
    }
    async fn events(
        &self,
        run: &RunId,
        after: u64,
        limit: usize,
    ) -> Result<Vec<Value>, StoreError> {
        self.inner.events(run, after, limit).await
    }
    async fn effect(
        &self,
        run: &RunId,
        effect: &EffectId,
    ) -> Result<Option<EffectRecord>, StoreError> {
        self.inner.effect(run, effect).await
    }
    async fn artifact(
        &self,
        run: &RunId,
        reference: &str,
    ) -> Result<Option<ArtifactRecord>, StoreError> {
        self.inner.artifact(run, reference).await
    }
    async fn put_artifact(&self, run: &RunId, artifact: ArtifactRecord) -> Result<(), StoreError> {
        self.inner.put_artifact(run, artifact).await
    }
    async fn acquire(
        &self,
        run: &RunId,
        owner: &str,
        now_ms: u64,
        until_ms: u64,
    ) -> Result<u64, StoreError> {
        self.inner.acquire(run, owner, now_ms, until_ms).await
    }
    async fn release(&self, run: &RunId, owner: &str) -> Result<(), StoreError> {
        self.inner.release(run, owner).await
    }
    async fn runs(&self) -> Result<Vec<RunId>, StoreError> {
        self.inner.runs().await
    }
}

const SHOUT: &str = "def shout(text):\n    return text.upper() + \"!\"\n";
const PATCH: &str = "--- a/shout.py\n+++ b/shout.py\n@@ -1,2 +1,4 @@\n def shout(text):\n+    if not text:\n+        return \"\"\n     return text.upper() + \"!\"\n";

/// model → apply_patch (deferred) → check, three times over → finish. The controller keeps a
/// short history in its state, as the coding loop does.
fn decide(call: DecideCall) -> Result<Decision, ErrorObject> {
    let mut state = call.state.clone();
    let checks = state.get("checks").and_then(Value::as_u64).unwrap_or(0);
    let mut history = state.get("history").cloned().unwrap_or_else(|| json!([]));
    history
        .as_array_mut()
        .unwrap()
        .push(json!({"event": call.event.event_type(), "checks": checks}));
    state.insert("history".into(), history);
    let next = match &call.event {
        ControllerEvent::Start => {
            json!({"type": "model", "name": "coder", "args": {"task": call.input["task"]}})
        }
        ControllerEvent::Model {
            result: Ok(value), ..
        } => {
            json!({"type": "tool", "name": "apply_patch", "args": {"patch": value["patch"]}})
        }
        ControllerEvent::Tool {
            name,
            result: Ok(_),
        } if name.as_str() == "apply_patch" => {
            json!({"type": "tool", "name": "check", "args": {}})
        }
        ControllerEvent::Tool {
            name,
            result: Ok(_),
        } if name.as_str() == "check" && checks < 2 => {
            state.insert("checks".into(), json!(checks + 1));
            json!({"type": "tool", "name": "check", "args": {}})
        }
        ControllerEvent::Tool { result: Ok(_), .. } => {
            json!({"type": "finish", "output": {"patched": true}})
        }
        other => {
            json!({"type": "fail", "error": {"code": "blocked", "message": format!("unexpected {}", other.event_type())}})
        }
    };
    let action: Action = serde_json::from_value(next).unwrap();
    Ok(Decision::new(state, action))
}

async fn record_sizes(directory: &std::path::Path) {
    let store = Arc::new(Sizes {
        inner: SqliteStore::open(directory.join("sizes.db")).await.unwrap(),
        sizes: Mutex::default(),
    });
    let mut check = ScriptedTool::new("check", vec![EffectClass::FsRead, EffectClass::Exec], true);
    for n in 0..3 {
        check = check.then(
            ToolOutput::new(json!({"passed": true, "summary": format!("check {n}: 214 passed")}))
                .with_evidence("tests".parse().unwrap(), true, Some("214 passed")),
        );
    }
    let patch = reins_core::tool::FnTool::new(
        serde_json::from_value(json!({
            "name": "apply_patch", "description": "Apply a unified diff to the workspace.",
            "input_schema": {"type": "object", "properties": {"patch": {"type": "string"}}, "required": ["patch"]},
            "effects": ["fs.write"], "idempotent": false
        }))
        .unwrap(),
        |call, _progress, _cancel| async move {
            let workspace = call.workspace.clone().unwrap();
            let patch = call.args["patch"].as_str().unwrap().to_owned();
            let revision = workspace.apply_diff(&patch, &call.base_hashes.clone().unwrap_or_default()).await?;
            Ok(ToolOutput::new(json!({"revision": revision})))
        },
    )
    .with_patch(|args| args.get("patch").and_then(Value::as_str).map(str::to_owned));
    let engine = Engine::builder()
        .store(store.clone())
        .workspaces(Arc::new(MemoryWorkspaces::new()))
        .controller(
            "pipeline",
            Arc::new(
                FnController::new(decide)
                    .with_capabilities(CapabilitySet::base().with(Capability::Verify)),
            ),
        )
        .model_provider(
            "scripted",
            Arc::new(ScriptedProvider::new().respond_value("coder", json!({"patch": PATCH}))),
        )
        .tool(Arc::new(patch))
        .tool(Arc::new(check))
        .build()
        .unwrap();
    // A configuration of the size a coding run has: two model roles with a fallback, a policy
    // with rules, verification, context limits and a budget.
    let config = serde_json::from_value(json!({
        "version": 1,
        "controller": {"kind": "builtin", "name": "pipeline"},
        "models": {
            "coder": {"provider": "scripted", "model": "large-model-2026-01", "options": {"max_tokens": 8192, "temperature": 0.2},
                      "fallback": [{"provider": "scripted", "model": "small-model-2026-01"}]},
            "reviewer": {"provider": "scripted", "model": "small-model-2026-01"}
        },
        "tools": ["apply_patch", "check"],
        "policy": {"default": "allow", "rules": [
            {"tool": "apply_patch", "decision": "defer", "deadline_ms": 86_400_000},
            {"effect": "net", "decision": "deny"},
            {"tool": "check", "paths": ["src/**", "tests/**"], "decision": "allow"}
        ]},
        "verify": {"require": ["tests"]},
        "grants": ["fs.read", "fs.write", "exec"],
        "budget": {"max_steps": 24, "max_tokens": 400_000, "max_elapsed_ms": 1_800_000, "max_cost_usd": 5.0}
    }))
    .unwrap();
    let mut task = Task::new(json!({
        "task": "Return an empty string if the input is empty, and add a test for it. Keep the public API unchanged and follow the style of the existing tests.",
        "issue": "https://example.com/issues/1234"
    }));
    task.workspace = Some(MemoryWorkspaces::spec(
        &[("shout.py", SHOUT)],
        vec![EffectClass::FsRead, EffectClass::FsWrite, EffectClass::Exec],
    ));
    let started = engine
        .start(StartParams {
            task,
            config,
            run: Some(RunId::new("measure").unwrap()),
        })
        .await
        .unwrap();
    loop {
        let result = engine.result(&started.run, Some(5_000)).await.unwrap();
        match result.status {
            RunStatus::AwaitingApproval => {
                for request in &result.pending {
                    engine
                        .resolve(
                            &started.run,
                            request.id(),
                            ResolveResponse::Approval(ApprovalResponse::allow()),
                        )
                        .await
                        .unwrap();
                }
            }
            status if status.is_final() => {
                assert_eq!(status, RunStatus::Completed, "{result:?}");
                break;
            }
            _ => {}
        }
    }
    engine.shutdown().await;
    let sizes = store.sizes.lock().unwrap().clone();
    let total: usize = sizes.iter().map(|(total, _)| total).sum();
    let cold: usize = sizes.iter().map(|(_, cold)| cold).sum();
    println!(
        "1. The run record, commit by commit ({} commits)",
        sizes.len()
    );
    println!("   commit  record bytes  unchanging bytes");
    for (index, (total, cold)) in sizes.iter().enumerate() {
        println!("   {:>6}  {:>12}  {:>16}", index + 1, total, cold);
    }
    println!(
        "   all commits: {total} record bytes, of which {cold} unchanging ({:.0} %)",
        100.0 * cold as f64 / total as f64
    );
}

/// Mean time of one commit (one event, one record of `bytes`) over `count` commits.
async fn commit_cost(
    directory: &std::path::Path,
    durability: Durability,
    bytes: usize,
    count: u64,
) -> f64 {
    let path = directory.join(format!("cost_{durability:?}_{bytes}.db"));
    let store = SqliteStore::open_with(&path, SqliteOptions::default().with_durability(durability))
        .await
        .unwrap();
    let run = RunId::new("cost").unwrap();
    let record = |n: u64| json!({"status": "running", "n": n, "padding": "x".repeat(bytes.saturating_sub(40))});
    let event = |seq: u64| json!({"type": "custom", "run": "cost", "seq": seq, "name": "step"});
    let commit = |expected: u64| Commit {
        run: run.clone(),
        owner: "measure".into(),
        expected_version: expected,
        now_ms: 0,
        record: record(expected),
        events: vec![event(expected + 1)],
        effects: Vec::new(),
        artifacts: Vec::new(),
        lease: LeaseChange::Keep,
        force: false,
    };
    store.create(commit(0)).await.unwrap();
    // Warm up, then measure.
    for version in 1..=20 {
        store.commit(commit(version)).await.unwrap();
    }
    let started = Instant::now();
    for version in 21..21 + count {
        store.commit(commit(version)).await.unwrap();
    }
    started.elapsed().as_secs_f64() * 1e6 / count as f64
}

#[tokio::main]
async fn main() {
    let directory = tempfile::TempDir::new().unwrap();
    record_sizes(directory.path()).await;
    println!();
    println!("2. Mean time of one commit by record size (microseconds; 400 commits each)");
    println!("   record bytes  durability full  durability normal");
    for bytes in [1_000, 2_000, 3_000, 4_000, 6_000, 8_000, 16_000, 64_000] {
        let full = commit_cost(directory.path(), Durability::Full, bytes, 400).await;
        let normal = commit_cost(directory.path(), Durability::Normal, bytes, 400).await;
        println!("   {bytes:>12}  {full:>15.0}  {normal:>17.0}");
    }
}
