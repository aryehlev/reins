//! Artifacts of a call (revision 1.4, section 7.10): a tool creates and reads artifacts of its run
//! while its call is in flight, a controller reads them, and a handle kept after its call refuses
//! every use.

mod support;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use reins_core::artifacts::{ArtifactLimits, Artifacts};
use reins_core::controller::{Controller, DecideCall, Decision, FnController};
use reins_core::engine::Engine;
use reins_core::store::{
    ArtifactRecord, Commit, EffectRecord, FinalRuns, MemoryStore, Reclaimed, RunHead, Store,
    StoreError, StoredRun,
};
use reins_core::tool::{FnTool, ToolOutput};
use reins_protocol::common::{ArtifactKind, PutKind, RunStatus};
use reins_protocol::controller::{Action, ControllerEvent};
use reins_protocol::host::ResultResult;
use reins_protocol::ident::{ArtifactId, EffectId, RunId};
use reins_protocol::{ErrorCode, ErrorObject};
use serde_json::{json, Value};
use support::*;

fn action(value: Value) -> Action {
    serde_json::from_value(value).unwrap()
}

fn id(text: &str) -> ArtifactId {
    ArtifactId::new(text).unwrap()
}

/// The handles the tools were given, kept past their calls.
type Kept = Arc<Mutex<Vec<Artifacts>>>;

/// `note`: puts `args.note` as a JSON artifact and returns its ref.
fn note(kept: Kept) -> FnTool {
    FnTool::new(
        spec(json!({
            "name": "note",
            "description": "Keeps a note.",
            "input_schema": {"type": "object"},
            "effects": [],
            "idempotent": true
        })),
        move |call, _, _| {
            let kept = kept.clone();
            async move {
                let artifacts = call.artifacts.clone().expect("an engine gives a handle");
                assert!(artifacts.writable());
                assert_eq!(artifacts.run(), &call.run);
                kept.lock().unwrap().push(artifacts.clone());
                let content = serde_json::to_vec(&call.args["note"]).unwrap();
                let first = artifacts
                    .put(PutKind::Json, Some("application/json"), content)
                    .await?;
                // A second put, which `artifacts.call_puts` may refuse.
                let second = artifacts
                    .put(PutKind::Text, None, b"again".to_vec())
                    .await
                    .err()
                    .map(|error| error.to_value());
                Ok(ToolOutput::new(
                    json!({"ref": first.reference, "second": second}),
                ))
            }
        },
    )
}

/// `recall`: reads `args.ref` with the call's handle.
fn recall() -> FnTool {
    FnTool::new(
        spec(json!({
            "name": "recall",
            "description": "Reads a note.",
            "input_schema": {"type": "object"},
            "effects": [],
            "idempotent": true
        })),
        |call, _, _| async move {
            let artifacts = call.artifacts.clone().expect("an engine gives a handle");
            let reference = id(call.args["ref"].as_str().unwrap());
            let record = artifacts.read_all(None, &reference).await?;
            Ok(ToolOutput::new(json!({
                "content": serde_json::from_slice::<Value>(&record.content).unwrap()
            })))
        },
    )
}

/// What the controller's handle answered.
#[derive(Default)]
struct Answers {
    read: Option<Value>,
    put: Option<Value>,
    writable: Option<bool>,
}

/// Calls `note`, reads the ref itself and tries to put, then calls `recall` and finishes with
/// both outputs.
struct Reading(Arc<Mutex<Answers>>);

#[async_trait]
impl Controller for Reading {
    async fn decide(&self, call: DecideCall) -> Result<Decision, ErrorObject> {
        let mut state = call.state.clone();
        let next = match &call.event {
            ControllerEvent::Start => {
                json!({"type": "tool", "name": "note", "args": {"note": call.input["note"]}})
            }
            ControllerEvent::Tool {
                name,
                result: Ok(output),
            } if name.as_str() == "note" => {
                let reference = output.value["ref"].as_str().unwrap().to_owned();
                let artifacts = call.artifacts.clone().expect("a decide call has a handle");
                self.0.lock().unwrap().writable = Some(artifacts.writable());
                let read = artifacts.read_all(None, &id(&reference)).await;
                let put = artifacts.put(PutKind::Text, None, b"no".to_vec()).await;
                let mut answers = self.0.lock().unwrap();
                answers.read = Some(match read {
                    Ok(record) => serde_json::from_slice(&record.content).unwrap(),
                    Err(error) => error.to_value(),
                });
                answers.put = put.err().map(|error| error.to_value());
                state.insert("note".into(), output.value.clone());
                json!({"type": "tool", "name": "recall", "args": {"ref": reference}})
            }
            ControllerEvent::Tool {
                result: Ok(output), ..
            } => {
                json!({"type": "finish", "output": {"note": state["note"], "recall": output.value}})
            }
            other => {
                json!({"type": "fail", "error": {"code": "internal", "message": format!("unexpected {other:?}")}})
            }
        };
        Ok(Decision::new(state, action(next)))
    }
}

fn engine(
    harness: &Harness,
    kept: &Kept,
    answers: &Arc<Mutex<Answers>>,
    limits: ArtifactLimits,
) -> Engine {
    harness
        .builder()
        .controller("c", controller(Reading(answers.clone())))
        .tool(tool(note(kept.clone())))
        .tool(tool(recall()))
        .artifact_limits(limits)
        .build()
        .unwrap()
}

async fn noted(engine: &Engine, run: &str, note: Value) -> (RunId, ResultResult) {
    let run = engine
        .start(start_params(
            run,
            json!({"note": note}),
            None,
            config(json!({
                "version": 1,
                "controller": {"kind": "builtin", "name": "c"},
                "tools": ["note", "recall"],
                "policy": {"default": "allow"}
            })),
        ))
        .await
        .unwrap()
        .run;
    let result = settle(engine, &run).await;
    (run, result)
}

#[tokio::test]
async fn in_process_tool_puts_and_the_result_references_it() {
    let harness = Harness::new();
    let kept = Kept::default();
    let answers = Arc::new(Mutex::new(Answers::default()));
    let engine = engine(&harness, &kept, &answers, ArtifactLimits::default());
    let note = json!({"todo": ["write the test", "run it"]});
    let (run, result) = noted(&engine, "r", note.clone()).await;
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    let output = result.output.unwrap();
    let reference = output["note"]["ref"].as_str().unwrap().to_owned();
    assert!(reference.starts_with("json"), "{reference}");
    // Within the bounds, the second put succeeded too.
    assert_eq!(output["note"]["second"], Value::Null);
    // A later call of the run read it back.
    assert_eq!(output["recall"]["content"], note);
    // The store holds it, and the host reads it.
    let record = harness
        .store
        .artifact(&run, &reference)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&record.content).unwrap(),
        note
    );
    assert_eq!(
        record.descriptor.media_type.as_deref(),
        Some("application/json")
    );
    let read = engine
        .artifact(&run, &id(&reference), None, None)
        .await
        .unwrap();
    assert!(read.eof);
    harness.check.assert_clean();
}

#[tokio::test]
async fn a_decide_call_reads_but_does_not_put() {
    let harness = Harness::new();
    let kept = Kept::default();
    let answers = Arc::new(Mutex::new(Answers::default()));
    let engine = engine(&harness, &kept, &answers, ArtifactLimits::default());
    let note = json!("a decision needs this");
    let (_, result) = noted(&engine, "r", note.clone()).await;
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    let answers = answers.lock().unwrap();
    assert_eq!(answers.writable, Some(false));
    assert_eq!(answers.read.as_ref().unwrap(), &note);
    let put = answers
        .put
        .as_ref()
        .expect("a read-only handle refuses a put");
    assert_eq!(put["code"], "conflict", "{put}");
    assert_eq!(put["data"]["reason"], "not_in_flight");
}

#[tokio::test]
async fn a_handle_kept_after_its_call_refuses_every_use() {
    let harness = Harness::new();
    let kept = Kept::default();
    let answers = Arc::new(Mutex::new(Answers::default()));
    let engine = engine(&harness, &kept, &answers, ArtifactLimits::default());
    let (run, result) = noted(&engine, "r", json!("kept")).await;
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    let reference = result.output.unwrap()["note"]["ref"]
        .as_str()
        .unwrap()
        .to_owned();
    let artifacts = kept.lock().unwrap().pop().unwrap();
    assert!(!artifacts.is_open());
    let invoke = artifacts.invoke().to_owned();
    let put = artifacts
        .put(PutKind::Text, None, b"late".to_vec())
        .await
        .unwrap_err();
    let read = artifacts
        .read(None, &id(&reference), 0, None)
        .await
        .unwrap_err();
    for error in [put, read] {
        assert_eq!(error.code.as_str(), "conflict", "{error:?}");
        assert_eq!(error.data_member("reason").unwrap(), "not_in_flight");
        assert_eq!(error.data_member("invoke").unwrap(), invoke.as_str());
    }
    // The late put stored nothing.
    let late = reins_core::store::ArtifactRecord::new(
        reins_protocol::common::ArtifactKind::Text,
        None,
        b"late".to_vec(),
    );
    assert!(harness
        .store
        .artifact(&run, late.descriptor.reference.as_str())
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn puts_per_call_are_bounded() {
    let harness = Harness::new();
    let kept = Kept::default();
    let answers = Arc::new(Mutex::new(Answers::default()));
    let engine = engine(
        &harness,
        &kept,
        &answers,
        ArtifactLimits::default().with_call_puts(1),
    );
    assert_eq!(engine.artifact_limits().call_puts, 1);
    let (_, result) = noted(&engine, "r", json!("one")).await;
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    let second = &result.output.unwrap()["note"]["second"];
    assert_eq!(second["code"], "validation_failed", "{second}");
    assert_eq!(second["data"]["reason"], "too_many");
    assert_eq!(second["data"]["limit"], 1);
    assert_eq!(second["data"]["bound"], "artifacts.call_puts");
    assert_eq!(second["data"]["size"], 2);
    // The settings are clamped into their bounds.
    let clamped = Engine::builder()
        .artifact_limits(
            ArtifactLimits::default()
                .with_put_bytes(0)
                .with_call_puts(u32::MAX)
                .with_call_bytes(0)
                .with_call_reads(0)
                .with_run_bytes(u64::MAX),
        )
        .build()
        .unwrap()
        .artifact_limits();
    assert_eq!(
        (
            clamped.put_bytes,
            clamped.call_puts,
            clamped.call_bytes,
            clamped.call_reads,
            clamped.run_bytes
        ),
        (4_096, 1_024, 1_048_576, 1, 4_294_967_296)
    );
    let defaults = Engine::builder().build().unwrap().artifact_limits();
    assert_eq!(defaults, ArtifactLimits::default());
    assert_eq!(
        (
            defaults.put_bytes,
            defaults.call_puts,
            defaults.call_bytes,
            defaults.call_reads,
            defaults.run_bytes
        ),
        (4_194_304, 64, 33_554_432, 1_024, 268_435_456)
    );
}

#[tokio::test]
async fn a_tool_reads_only_its_own_tree() {
    let harness = Harness::new();
    let kept = Kept::default();
    let answers = Arc::new(Mutex::new(Answers::default()));
    let engine = engine(&harness, &kept, &answers, ArtifactLimits::default());
    let (a, result) = noted(&engine, "a", json!("of a")).await;
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    let (_, result) = noted(&engine, "b", json!("of b")).await;
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    let a_ref = harness
        .store
        .artifact(&a, ArtifactIdOf::json("of a").as_str())
        .await
        .unwrap()
        .unwrap()
        .descriptor
        .reference;
    // A handle of B's (the one B's call had is closed, so make an open one of B's run).
    let b = kept.lock().unwrap().pop().unwrap();
    let fresh = Artifacts::new(
        Arc::new(harness.store.clone()),
        b.run().clone(),
        "probe",
        ArtifactLimits::default(),
        reins_core::artifacts::RunUsage::new(),
    );
    let error = fresh.read(Some(&a), &a_ref, 0, None).await.unwrap_err();
    assert_eq!(error.code.as_str(), "not_found", "{error:?}");
    let error = fresh.read(None, &a_ref, 0, None).await.unwrap_err();
    assert_eq!(error.code.as_str(), "not_found", "{error:?}");
}

/// The reference a JSON artifact with this content has.
struct ArtifactIdOf;

impl ArtifactIdOf {
    fn json(value: &str) -> ArtifactId {
        reins_core::store::ArtifactRecord::new(
            reins_protocol::common::ArtifactKind::Json,
            None,
            serde_json::to_vec(&json!(value)).unwrap(),
        )
        .descriptor
        .reference
    }
}

// ---------------------------------------------------------------------------------------------
// A put the store refuses (section 7.10, the design's durability row "put fails")

/// A memory store that refuses the first `refusals` artifact puts, as a full disk would.
struct Refusing {
    inner: MemoryStore,
    refusals: AtomicUsize,
}

#[async_trait]
impl Store for Refusing {
    async fn create(&self, commit: Commit) -> Result<u64, StoreError> {
        self.inner.create(commit).await
    }
    async fn load(&self, run: &RunId) -> Result<Option<StoredRun>, StoreError> {
        self.inner.load(run).await
    }
    async fn head(&self, run: &RunId) -> Result<Option<RunHead>, StoreError> {
        self.inner.head(run).await
    }
    async fn commit(&self, commit: Commit) -> Result<u64, StoreError> {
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
        // Newer toolchains call it `try_update`, which the minimum version does not have.
        #[allow(deprecated)]
        let refused = self
            .refusals
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                left.checked_sub(1)
            })
            .is_ok();
        if refused {
            return Err(StoreError::Unavailable("the disk is full".into()));
        }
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
    async fn final_runs(
        &self,
        ended_before_ms: u64,
        after: Option<&RunId>,
        limit: usize,
    ) -> Result<FinalRuns, StoreError> {
        self.inner.final_runs(ended_before_ms, after, limit).await
    }
    async fn delete_run(&self, run: &RunId) -> Result<(), StoreError> {
        self.inner.delete_run(run).await
    }
    async fn reclaim(&self, pages: u32) -> Result<Reclaimed, StoreError> {
        self.inner.reclaim(pages).await
    }
}

/// `keep`: puts `args.note` as text and returns its ref; a put that fails fails the tool with
/// `tool_failed` and the put's error as `data.cause`.
fn keep() -> FnTool {
    FnTool::new(
        spec(json!({
            "name": "keep",
            "description": "Keeps a note.",
            "input_schema": {"type": "object"},
            "effects": [],
            "idempotent": true
        })),
        |call, _, _| async move {
            let artifacts = call.artifacts.clone().expect("an engine gives a handle");
            let note = call.args["note"].as_str().unwrap().as_bytes().to_vec();
            match artifacts.put(PutKind::Text, None, note).await {
                Ok(put) => Ok(ToolOutput::new(json!({"ref": put.reference}))),
                Err(error) => Err(ErrorObject::new(
                    ErrorCode::ToolFailed,
                    "the note could not be kept",
                )
                .with_cause(&error)),
            }
        },
    )
}

/// Keeps `first`; when that fails, keeps `second` and finishes with its output.
fn keeping(call: DecideCall) -> Result<Decision, ErrorObject> {
    let next = match &call.event {
        ControllerEvent::Start => {
            json!({"type": "tool", "name": "keep", "args": {"note": "first"}})
        }
        ControllerEvent::Tool { result: Err(_), .. } => {
            json!({"type": "tool", "name": "keep", "args": {"note": "second"}})
        }
        ControllerEvent::Tool {
            result: Ok(output), ..
        } => json!({"type": "finish", "output": output.value}),
        other => {
            json!({"type": "fail", "error": {"code": "internal", "message": format!("unexpected {other:?}")}})
        }
    };
    Ok(Decision::new(call.state.clone(), action(next)))
}

#[tokio::test]
async fn a_put_the_store_refuses_fails_the_tool_and_leaves_no_ref() {
    let harness = Harness::new();
    let store = Arc::new(Refusing {
        inner: harness.store.clone(),
        refusals: AtomicUsize::new(1),
    });
    let engine = harness
        .builder()
        .store(store.clone() as Arc<dyn Store>)
        .controller("c", controller(FnController::new(keeping)))
        .tool(tool(keep()))
        .build()
        .unwrap();
    let run = engine
        .start(start_params(
            "r",
            json!({}),
            None,
            config(json!({
                "version": 1,
                "controller": {"kind": "builtin", "name": "c"},
                "tools": ["keep"],
                "policy": {"default": "allow"}
            })),
        ))
        .await
        .unwrap()
        .run;
    let result = settle(&engine, &run).await;
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    let events = all_events(&engine, &run).await;
    // The refused put failed the first call: `tool_failed` with the put's `internal` as cause.
    let failed: Vec<&Value> = events
        .iter()
        .filter(|event| event["type"] == "tool.failed")
        .collect();
    assert_eq!(failed.len(), 1, "{events:?}");
    let error = &failed[0]["error"];
    assert_eq!(error["code"], "tool_failed", "{error}");
    assert_eq!(error["data"]["cause"]["code"], "internal", "{error}");
    // The content of the refused put is not stored, and no event names its ref.
    let lost = ArtifactRecord::new(ArtifactKind::Text, None, b"first".to_vec())
        .descriptor
        .reference;
    assert!(harness
        .store
        .artifact(&run, lost.as_str())
        .await
        .unwrap()
        .is_none());
    assert!(!Value::Array(events.clone())
        .to_string()
        .contains(lost.as_str()));
    // The next call's put counted from zero and its ref resolves.
    let kept = result.output.unwrap()["ref"].as_str().unwrap().to_owned();
    let record = harness.store.artifact(&run, &kept).await.unwrap().unwrap();
    assert_eq!(record.content, b"second");
}

/// Waits, bounded, until nothing holds the store any more.
async fn released(store: &std::sync::Weak<dyn Store>) -> bool {
    for _ in 0..500 {
        if store.strong_count() == 0 {
            return true;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    false
}

/// `stall`: keeps its handle, then never returns.
fn stall(kept: Kept) -> FnTool {
    FnTool::new(
        spec(json!({
            "name": "stall",
            "description": "Never returns.",
            "input_schema": {"type": "object"},
            "effects": [],
            "idempotent": true
        })),
        move |call, _, _| {
            let kept = kept.clone();
            async move {
                kept.lock()
                    .unwrap()
                    .push(call.artifacts.clone().expect("an engine gives a handle"));
                std::future::pending::<()>().await;
                Ok(ToolOutput::new(json!({})))
            }
        },
    )
}

#[tokio::test]
async fn a_handle_kept_after_its_call_holds_no_store() {
    let harness = Harness::new();
    let kept = Kept::default();
    let answers = Arc::new(Mutex::new(Answers::default()));
    let store: Arc<dyn Store> = Arc::new(harness.store.clone());
    let weak = Arc::downgrade(&store);
    let engine = harness
        .builder()
        .store(store)
        .controller("c", controller(Reading(answers.clone())))
        .tool(tool(note(kept.clone())))
        .tool(tool(recall()))
        .build()
        .unwrap();
    let (_, result) = noted(&engine, "r", json!("kept")).await;
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    drop(engine);
    // The tool kept its handle; the call is over, so the handle lets the store go with the
    // engine (a process that drops an engine closes its database).
    assert_eq!(kept.lock().unwrap().len(), 1);
    assert!(released(&weak).await, "a kept handle still holds the store");
    let handle = kept.lock().unwrap()[0].clone();
    let error = handle
        .put(PutKind::Text, None, b"late".to_vec())
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::Conflict);
    assert_eq!(error.data.as_ref().unwrap()["reason"], "not_in_flight");
}

#[tokio::test]
async fn an_engine_dropped_mid_call_closes_the_calls_handle() {
    let harness = Harness::new();
    let kept = Kept::default();
    let store: Arc<dyn Store> = Arc::new(harness.store.clone());
    let weak = Arc::downgrade(&store);
    let engine = harness
        .builder()
        .store(store)
        .controller(
            "c",
            controller(FnController::new(|call: DecideCall| {
                Ok(Decision::new(
                    call.state.clone(),
                    action(json!({"type": "tool", "name": "stall", "args": {}})),
                ))
            })),
        )
        .tool(tool(stall(kept.clone())))
        .build()
        .unwrap();
    engine
        .start(start_params(
            "r",
            json!({}),
            None,
            config(json!({
                "version": 1,
                "controller": {"kind": "builtin", "name": "c"},
                "tools": ["stall"],
                "policy": {"default": "allow"}
            })),
        ))
        .await
        .unwrap();
    let mut rounds = 0;
    while kept.lock().unwrap().is_empty() {
        rounds += 1;
        assert!(rounds < 500, "the tool was never called");
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    // The call never returns: the engine goes away in the middle of it, and its handle with it.
    drop(engine);
    assert!(
        released(&weak).await,
        "an aborted call's handle still holds the store"
    );
    let handle = kept.lock().unwrap()[0].clone();
    assert!(!handle.is_open());
}
