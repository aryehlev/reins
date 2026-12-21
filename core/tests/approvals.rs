//! Approvals (sections 8.7, 10.3 and 10.4): durable pending requests, denials, duplicate and
//! stale answers, binding verification and deadlines.

mod support;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use reins_core::controller::{DecideCall, Decision, FnController};
use reins_core::engine::Engine;
use reins_core::store::Store;
use reins_core::testing::{Fault, FaultyStore};
use reins_core::tool::{FnTool, ToolOutput};
use reins_core::workspace::{Diff, MemoryWorkspaces, OpenWorkspace, Workspace, WorkspaceProvider};
use reins_protocol::common::{BaseHashes, EffectClasses, RunStatus, WorkspaceKind};
use reins_protocol::controller::{Action, ControllerEvent};
use reins_protocol::host::{ApprovalResponse, PendingRequest, ResolveResponse};
use reins_protocol::ident::{Digest, RevisionId, RunId, WorkspaceId};
use reins_protocol::{ErrorCode, ErrorObject};
use serde_json::{json, Map, Value};
use support::*;

fn action(value: Value) -> Action {
    serde_json::from_value(value).unwrap()
}

fn propose() -> Value {
    json!({"type": "tool", "name": "apply_patch", "args": {"patch": SECOND_PATCH}})
}

/// Propose the patch; finish when it applied; after a denial propose exactly the same call once
/// more; give up with `blocked` on any other error.
fn decide(call: DecideCall) -> Result<Decision, ErrorObject> {
    let mut state = call.state.clone();
    let next = match &call.event {
        ControllerEvent::Start => propose(),
        ControllerEvent::Tool {
            result: Ok(output), ..
        } => json!({"type": "finish", "output": output.value}),
        ControllerEvent::Tool {
            result: Err(error), ..
        } if error.code.as_str() == "denied" && !state.contains_key("retried") => {
            state.insert("retried".into(), json!(true));
            propose()
        }
        ControllerEvent::Tool {
            result: Err(error), ..
        } => {
            json!({"type": "fail", "error": {"code": "blocked", "message": "the patch was not applied", "data": {"cause": error.to_value()}}})
        }
        other => {
            json!({"type": "fail", "error": {"code": "internal", "message": format!("unexpected {}", other.event_type())}})
        }
    };
    Ok(Decision::new(state, action(next)))
}

/// An engine over the harness with the deciding controller and the (shared) counting patch tool.
fn engine(harness: &Harness, patch: &Counting) -> Engine {
    harness
        .builder()
        .controller("approve", controller(FnController::new(decide)))
        .tool(tool(patch.share()))
        .build()
        .unwrap()
}

async fn start(harness: &Harness, engine: &Engine, run: &str, rule: Value) -> RunId {
    let config = config(json!({
        "version": 1,
        "controller": {"kind": "builtin", "name": "approve"},
        "tools": ["apply_patch"],
        "policy": {"default": "deny", "rules": [rule]},
        "grants": ["fs.read", "fs.write", "exec"]
    }));
    let _ = harness;
    engine
        .start(start_params(
            run,
            json!({"task": TASK}),
            Some(shout_workspace(&all_grants())),
            config,
        ))
        .await
        .unwrap()
        .run
}

fn defer() -> Value {
    json!({"tool": "apply_patch", "paths": ["*.py"], "decision": "defer"})
}

/// Wait for the run to ask, and return the one pending approval.
async fn asked(engine: &Engine, run: &RunId) -> reins_protocol::host::PendingApproval {
    let result = settle(engine, run).await;
    assert_eq!(result.status, RunStatus::AwaitingApproval, "{result:?}");
    assert_eq!(result.pending.len(), 1);
    match result.pending[0].clone() {
        PendingRequest::Approval(approval) => approval,
        other => panic!("expected an approval request, got {other:?}"),
    }
}

fn allow() -> ResolveResponse {
    ResolveResponse::Approval(ApprovalResponse::allow())
}

fn deny() -> ResolveResponse {
    ResolveResponse::Approval(ApprovalResponse::deny())
}

fn data(error: &reins_core::Error, member: &str) -> Option<Value> {
    error
        .object()
        .data
        .as_ref()
        .and_then(|data| data.get(member))
        .cloned()
}

#[tokio::test]
async fn an_approval_is_resolved_by_a_new_engine_and_the_tool_runs_once() {
    let harness = Harness::new();
    let patch = Counting::new(apply_patch_tool());
    let first = engine(&harness, &patch);
    let run = start(&harness, &first, "approval", defer()).await;
    let approval = asked(&first, &run).await;
    assert_eq!(approval.tool.as_str(), "apply_patch");
    assert_eq!(approval.paths.as_ref().unwrap().as_slice(), ["shout.py"]);
    assert!(approval.patch_ref.is_some() && approval.args_hash.is_some());
    assert!(
        approval
            .base_hashes
            .as_ref()
            .unwrap()
            .contains_key("shout.py"),
        "a patch is bound to the file contents"
    );

    // The process that asked goes away; another one, over the same database and file system,
    // receives the answer.
    first.shutdown().await;
    let second = engine(&harness, &patch);
    assert_eq!(
        second.pending(&run).await.unwrap().len(),
        1,
        "the request is durable"
    );
    let resolved = second.resolve(&run, &approval.id, allow()).await.unwrap();
    assert_eq!(
        (resolved.run.as_str(), resolved.request.as_str()),
        ("approval", approval.id.as_str())
    );
    assert_eq!(resolved.status, RunStatus::Running);

    let result = settle(&second, &run).await;
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    assert_eq!(patch.executions(), 1);
    assert!(file(&harness, &run, "shout.py")
        .await
        .unwrap()
        .contains("if not text:"));
    let events = all_events(&second, &run).await;
    assert_eq!(count(&events, "run.resumed"), 1);
    assert_eq!(count(&events, "approval.resolved"), 1);
    assert_eq!(count(&events, "tool.started"), 1);
    let resolved = events
        .iter()
        .find(|event| event["type"] == "approval.resolved")
        .unwrap();
    assert_eq!(resolved["decision"], "allow");

    // Answering again with the same decision changes nothing; a different one is stale.
    let again = second
        .resolve(&run, &approval.id, allow())
        .await
        .unwrap_err();
    assert_eq!(code(&again), "already_resolved");
    let stale = second
        .resolve(&run, &approval.id, deny())
        .await
        .unwrap_err();
    assert_eq!(code(&stale), "request_not_pending");
    harness.check.assert_clean();
}

#[tokio::test]
async fn duplicate_and_stale_answers_while_the_run_is_live() {
    let harness = Harness::new();
    let patch = Counting::new(apply_patch_tool());
    let engine = engine(&harness, &patch);
    let run = start(&harness, &engine, "duplicate", defer()).await;
    let approval = asked(&engine, &run).await;

    let unknown = engine
        .resolve(&run, &"req_9".parse().unwrap(), allow())
        .await
        .unwrap_err();
    assert_eq!(code(&unknown), "not_found");
    let wrong_kind = engine
        .resolve(
            &run,
            &approval.id,
            ResolveResponse::Input(reins_protocol::host::InputResponse::new(json!(1))),
        )
        .await
        .unwrap_err();
    assert_eq!(code(&wrong_kind), "validation_failed");

    engine.resolve(&run, &approval.id, allow()).await.unwrap();
    let duplicate = engine
        .resolve(&run, &approval.id, allow())
        .await
        .unwrap_err();
    assert_eq!(code(&duplicate), "already_resolved");
    let stale = engine
        .resolve(&run, &approval.id, deny())
        .await
        .unwrap_err();
    assert_eq!(code(&stale), "request_not_pending");
    assert_eq!(data(&stale, "state"), Some(json!("resolved")));

    let result = settle(&engine, &run).await;
    assert_eq!(result.status, RunStatus::Completed);
    assert_eq!(patch.executions(), 1);
    let after = engine
        .resolve(&run, &approval.id, allow())
        .await
        .unwrap_err();
    assert_eq!(
        code(&after),
        "already_resolved",
        "the recorded answer stays the answer after the run ended"
    );
    harness.check.assert_clean();
}

#[tokio::test]
async fn a_denied_call_never_runs_and_its_identical_repetition_is_denied_without_asking() {
    let harness = Harness::new();
    let patch = Counting::new(apply_patch_tool());
    let engine = engine(&harness, &patch);
    let run = start(&harness, &engine, "denied", defer()).await;
    let approval = asked(&engine, &run).await;
    engine.resolve(&run, &approval.id, deny()).await.unwrap();

    let result = settle(&engine, &run).await;
    assert_eq!(result.status, RunStatus::Failed, "{result:?}");
    let error = result.error.unwrap();
    assert_eq!(error.code.as_str(), "blocked");
    let cause = &error.data.as_ref().unwrap()["cause"];
    assert_eq!(cause["code"], "denied");
    assert_eq!(
        cause["data"]["source"], "previous",
        "the repetition was denied by the earlier denial"
    );

    assert_eq!(patch.executions(), 0);
    let events = all_events(&engine, &run).await;
    assert_eq!(
        count(&events, "approval.requested"),
        1,
        "the repetition is not asked again"
    );
    assert_eq!(count(&events, "tool.started"), 0);
    let failures: Vec<&Value> = events
        .iter()
        .filter(|event| event["type"] == "tool.failed")
        .collect();
    assert_eq!(failures.len(), 2);
    assert_eq!(failures[0]["error"]["data"]["source"], "host");
    assert_eq!(failures[1]["error"]["data"]["source"], "previous");
    assert_eq!(file(&harness, &run, "shout.py").await.unwrap(), SHOUT);
    harness.check.assert_clean();
}

#[tokio::test]
async fn a_file_that_changed_before_the_allow_arrives_invalidates_the_approval() {
    let harness = Harness::new();
    let patch = Counting::new(apply_patch_tool());
    let engine = engine(&harness, &patch);
    let run = start(&harness, &engine, "invalidated", defer()).await;
    let approval = asked(&engine, &run).await;

    // Someone edits the file the patch is bound to.
    let workspace = harness
        .workspaces
        .get(&run, &"ws_1".parse().unwrap())
        .unwrap();
    workspace
        .write(
            "shout.py",
            Some(b"def shout(text):\n    return text\n".to_vec()),
        )
        .await
        .unwrap();

    let refused = engine
        .resolve(&run, &approval.id, allow())
        .await
        .unwrap_err();
    assert_eq!(code(&refused), "request_not_pending");
    assert_eq!(data(&refused, "state"), Some(json!("invalidated")));

    let result = settle(&engine, &run).await;
    assert_eq!(result.status, RunStatus::Failed);
    assert_eq!(
        result.error.unwrap().data.unwrap()["cause"]["code"],
        "request_invalidated"
    );
    assert_eq!(patch.executions(), 0);
    let events = all_events(&engine, &run).await;
    assert_eq!(count(&events, "approval.invalidated"), 1);
    assert_eq!(count(&events, "approval.resolved"), 0);
    assert_eq!(count(&events, "tool.started"), 0);
    let invalidated = events
        .iter()
        .find(|event| event["type"] == "approval.invalidated")
        .unwrap();
    assert_eq!(invalidated["paths"], json!(["shout.py"]));
    assert_eq!(
        file(&harness, &run, "shout.py").await.unwrap(),
        "def shout(text):\n    return text\n"
    );
    harness.check.assert_clean();
}

/// The binding is verified again directly before execution: an allow that arrived while the
/// binding held does not execute once it no longer does.
#[tokio::test(flavor = "current_thread")]
async fn a_file_that_changed_after_the_allow_stops_the_execution() {
    let harness = Harness::new();
    let patch = Counting::new(apply_patch_tool());
    let engine = engine(&harness, &patch);
    let run = start(&harness, &engine, "changed", defer()).await;
    let approval = asked(&engine, &run).await;

    // On this single-threaded runtime the driver resumes only when the test yields, so the edit
    // lands between the accepted allow and the execution.
    engine.resolve(&run, &approval.id, allow()).await.unwrap();
    let workspace = harness
        .workspaces
        .get(&run, &"ws_1".parse().unwrap())
        .unwrap();
    workspace
        .write(
            "shout.py",
            Some(b"def shout(text):\n    return text\n".to_vec()),
        )
        .await
        .unwrap();

    let result = settle(&engine, &run).await;
    assert_eq!(result.status, RunStatus::Failed);
    assert_eq!(
        result.error.unwrap().data.unwrap()["cause"]["code"],
        "request_invalidated"
    );
    assert_eq!(patch.executions(), 0);
    let events = all_events(&engine, &run).await;
    assert_eq!(count(&events, "approval.resolved"), 1);
    assert_eq!(
        count(&events, "approval.invalidated"),
        0,
        "the request was resolved; the tool call fails instead"
    );
    assert_eq!(count(&events, "tool.started"), 0);
    let failed = events
        .iter()
        .find(|event| event["type"] == "tool.failed")
        .unwrap();
    assert_eq!(failed["error"]["code"], "request_invalidated");
    harness.check.assert_clean();
}

#[tokio::test]
async fn an_unanswered_approval_expires_at_its_deadline() {
    let harness = Harness::new();
    let patch = Counting::new(apply_patch_tool());
    let engine = engine(&harness, &patch);
    let rule = json!({"tool": "apply_patch", "decision": "defer", "deadline_ms": 60000});
    let run = start(&harness, &engine, "expiry", rule).await;
    let approval = asked(&engine, &run).await;
    let expires_at = approval
        .expires_at
        .clone()
        .expect("the deadline is visible to the host");
    assert_eq!(expires_at.as_str(), "2026-12-14T09:31:00.000Z");

    harness.clock.advance(59_999);
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    assert_eq!(
        engine.result(&run, None).await.unwrap().status,
        RunStatus::AwaitingApproval
    );

    harness.clock.advance(1);
    let result = ended(&engine, &run).await;
    assert_eq!(result.status, RunStatus::Failed, "{result:?}");
    assert_eq!(
        result.error.unwrap().data.unwrap()["cause"]["code"],
        "request_expired"
    );
    assert_eq!(patch.executions(), 0);
    let events = all_events(&engine, &run).await;
    assert_eq!(count(&events, "approval.expired"), 1);
    assert_eq!(count(&events, "tool.started"), 0);

    let late = engine
        .resolve(&run, &approval.id, allow())
        .await
        .unwrap_err();
    assert_eq!(code(&late), "request_not_pending");
    assert_eq!(data(&late, "state"), Some(json!("expired")));
    harness.check.assert_clean();
}

#[tokio::test]
async fn a_deadline_that_passed_while_no_engine_ran_is_applied_on_recovery() {
    let harness = Harness::new();
    let patch = Counting::new(apply_patch_tool());
    let first = engine(&harness, &patch);
    let rule = json!({"tool": "apply_patch", "decision": "defer", "deadline_ms": 1000});
    let run = start(&harness, &first, "expired-offline", rule).await;
    let approval = asked(&first, &run).await;
    first.shutdown().await;

    harness.clock.advance(5_000);
    let second = engine(&harness, &patch);
    let late = second
        .resolve(&run, &approval.id, allow())
        .await
        .unwrap_err();
    assert_eq!(code(&late), "request_not_pending");
    assert_eq!(data(&late, "state"), Some(json!("expired")));
    let result = settle(&second, &run).await;
    assert_eq!(result.status, RunStatus::Failed);
    assert_eq!(patch.executions(), 0);
    let _ = Map::<String, Value>::new();
    harness.check.assert_clean();
}

// ---------------------------------------------------------------------------------------------
// Digests that cannot be read

/// A memory workspace whose `hash` fails while `failing` is set, as a disk error would.
struct HashFails {
    inner: Arc<dyn Workspace>,
    failing: Arc<AtomicBool>,
}

#[async_trait]
impl Workspace for HashFails {
    fn id(&self) -> &WorkspaceId {
        self.inner.id()
    }
    fn kind(&self) -> WorkspaceKind {
        self.inner.kind()
    }
    fn grants(&self) -> EffectClasses {
        self.inner.grants()
    }
    fn base_revision(&self) -> RevisionId {
        self.inner.base_revision()
    }
    async fn revision(&self) -> Result<RevisionId, ErrorObject> {
        self.inner.revision().await
    }
    async fn read(&self, path: &str) -> Result<Option<Vec<u8>>, ErrorObject> {
        self.inner.read(path).await
    }
    async fn list(&self) -> Result<Vec<String>, ErrorObject> {
        self.inner.list().await
    }
    async fn hash(&self, path: &str) -> Result<Option<Digest>, ErrorObject> {
        if self.failing.load(Ordering::SeqCst) {
            return Err(ErrorObject::new(
                ErrorCode::Internal,
                format!("the disk failed while reading {path}"),
            ));
        }
        self.inner.hash(path).await
    }
    async fn write(&self, path: &str, content: Option<Vec<u8>>) -> Result<RevisionId, ErrorObject> {
        self.inner.write(path, content).await
    }
    async fn apply_diff(
        &self,
        diff: &str,
        expected: &BaseHashes,
    ) -> Result<RevisionId, ErrorObject> {
        self.inner.apply_diff(diff, expected).await
    }
    async fn revert(&self, diff: &str, expected: &BaseHashes) -> Result<RevisionId, ErrorObject> {
        self.inner.revert(diff, expected).await
    }
    async fn diff(&self, from: &RevisionId) -> Result<Diff, ErrorObject> {
        self.inner.diff(from).await
    }
    async fn fork(&self, id: WorkspaceId) -> Result<Arc<dyn Workspace>, ErrorObject> {
        self.inner.fork(id).await
    }
}

struct HashFailsProvider {
    inner: Arc<MemoryWorkspaces>,
    failing: Arc<AtomicBool>,
}

#[async_trait]
impl WorkspaceProvider for HashFailsProvider {
    async fn open(&self, request: OpenWorkspace) -> Result<Arc<dyn Workspace>, ErrorObject> {
        Ok(Arc::new(HashFails {
            inner: self.inner.open(request).await?,
            failing: self.failing.clone(),
        }))
    }
}

/// An engine like [`engine`] whose workspaces fail to hash while the switch is set.
fn hash_failing_engine(harness: &Harness, patch: &Counting, failing: &Arc<AtomicBool>) -> Engine {
    harness
        .builder()
        .workspaces(Arc::new(HashFailsProvider {
            inner: harness.workspaces.clone(),
            failing: failing.clone(),
        }))
        .controller("approve", controller(FnController::new(decide)))
        .tool(tool(patch.share()))
        .build()
        .unwrap()
}

/// The digest of a file a patch touches cannot be read when the call is authorized: the call is
/// rejected with the workspace's error instead of being bound to "the file does not exist", and
/// the patch never runs.
#[tokio::test]
async fn a_digest_that_cannot_be_read_rejects_the_call() {
    let harness = Harness::new();
    let patch = Counting::new(apply_patch_tool());
    let failing = Arc::new(AtomicBool::new(true));
    let engine = hash_failing_engine(&harness, &patch, &failing);
    let rule = json!({"tool": "apply_patch", "decision": "allow"});
    let run = start(&harness, &engine, "unreadable-digest", rule).await;
    let result = ended(&engine, &run).await;
    assert_eq!(result.status, RunStatus::Failed, "{result:?}");
    let cause = result.error.unwrap().data.unwrap()["cause"].clone();
    assert_eq!(cause["code"], "internal");
    assert_eq!(cause["message"], "the disk failed while reading shout.py");
    assert_eq!(patch.executions(), 0);
    let events = all_events(&engine, &run).await;
    assert_eq!(count(&events, "tool.started"), 0);
    assert_eq!(count(&events, "approval.requested"), 0);
    assert_eq!(file(&harness, &run, "shout.py").await.unwrap(), SHOUT);
    harness.check.assert_clean();
}

/// A patch that creates a file is bound to "the file does not exist". When the digest cannot be
/// read as the allow arrives, that is no proof the binding holds: the approval is invalidated
/// (reading the failure as "absent" would have let the patch run).
#[tokio::test]
async fn a_digest_that_cannot_be_read_when_the_allow_arrives_invalidates_the_approval() {
    const CREATE: &str = "--- /dev/null\n+++ b/new.py\n@@ -0,0 +1 @@\n+x = 1\n";
    fn create(call: DecideCall) -> Result<Decision, ErrorObject> {
        let next = match &call.event {
            ControllerEvent::Start => {
                json!({"type": "tool", "name": "apply_patch", "args": {"patch": CREATE}})
            }
            ControllerEvent::Tool {
                result: Ok(output), ..
            } => json!({"type": "finish", "output": output.value}),
            _ => {
                json!({"type": "fail", "error": {"code": "blocked", "message": "the file was not created"}})
            }
        };
        Ok(Decision::new(call.state.clone(), action(next)))
    }
    let harness = Harness::new();
    let patch = Counting::new(apply_patch_tool());
    let failing = Arc::new(AtomicBool::new(false));
    let engine = harness
        .builder()
        .workspaces(Arc::new(HashFailsProvider {
            inner: harness.workspaces.clone(),
            failing: failing.clone(),
        }))
        .controller("approve", controller(FnController::new(create)))
        .tool(tool(patch.share()))
        .build()
        .unwrap();
    let run = start(&harness, &engine, "unreadable-binding", defer()).await;
    let approval = asked(&engine, &run).await;
    assert_eq!(
        approval.base_hashes.clone().unwrap().get("new.py"),
        Some(&None),
        "bound to: the file does not exist"
    );

    failing.store(true, Ordering::SeqCst);
    let refused = engine
        .resolve(&run, &approval.id, allow())
        .await
        .unwrap_err();
    assert_eq!(code(&refused), "request_not_pending");
    assert_eq!(data(&refused, "state"), Some(json!("invalidated")));
    failing.store(false, Ordering::SeqCst);

    let result = settle(&engine, &run).await;
    assert_eq!(result.status, RunStatus::Failed, "{result:?}");
    assert_eq!(patch.executions(), 0);
    assert_eq!(file(&harness, &run, "new.py").await, None);
    let events = all_events(&engine, &run).await;
    assert_eq!(count(&events, "approval.invalidated"), 1);
    assert_eq!(count(&events, "tool.started"), 0);
    harness.check.assert_clean();
}

/// An idempotent tool the host allowed whose result was never recorded is executed again by the
/// next engine, although its first execution changed the workspace the approval was bound to:
/// the binding is verified before the first start, and the execution again after the started
/// mark is the same allowed action (sections 10.3 and 10.4). The store fails, then separately
/// "crashes", at every write after the request.
#[tokio::test]
async fn an_allowed_idempotent_tool_runs_again_after_a_fault() {
    const WRITTEN: &str = "def shout(text):\n    return text\n";
    fn write(call: DecideCall) -> Result<Decision, ErrorObject> {
        let next = match &call.event {
            ControllerEvent::Start => {
                json!({"type": "tool", "name": "write", "args": {"content": WRITTEN}})
            }
            ControllerEvent::Tool {
                result: Ok(output), ..
            } => json!({"type": "finish", "output": output.value}),
            ControllerEvent::Tool {
                result: Err(error), ..
            } => {
                json!({"type": "fail", "error": {"code": "blocked", "message": "the file was not written", "data": {"cause": error.to_value()}}})
            }
            other => {
                json!({"type": "fail", "error": {"code": "internal", "message": format!("unexpected {}", other.event_type())}})
            }
        };
        Ok(Decision::new(call.state.clone(), action(next)))
    }
    let writer = FnTool::new(
        spec(json!({
            "name": "write",
            "description": "Set shout.py.",
            "input_schema": {"type": "object", "properties": {"content": {"type": "string"}}, "required": ["content"]},
            "effects": ["fs.read", "fs.write"],
            "idempotent": true
        })),
        |call, _progress, _cancel| async move {
            let workspace = call
                .workspace
                .clone()
                .ok_or_else(|| ErrorObject::new(ErrorCode::ToolFailed, "no workspace"))?;
            let content = call.args["content"].as_str().unwrap_or_default();
            workspace
                .write("shout.py", Some(content.as_bytes().to_vec()))
                .await?;
            Ok(ToolOutput::new(
                json!({"revision": workspace.revision().await?}),
            ))
        },
    );
    let writer = Counting::new(writer);
    let build = |harness: &Harness, store: Arc<dyn Store>| {
        harness
            .builder()
            .store(store)
            .controller("write", controller(FnController::new(write)))
            .tool(tool(writer.share()))
            .build()
            .unwrap()
    };
    let begin = |harness: Harness| async move {
        let engine = build(&harness, Arc::new(harness.store.clone()));
        let config = config(json!({
            "version": 1,
            "controller": {"kind": "builtin", "name": "write"},
            "tools": ["write"],
            "policy": {"default": "deny", "rules": [{"tool": "write", "decision": "defer"}]},
            "grants": ["fs.read", "fs.write"]
        }));
        let run = engine
            .start(start_params(
                "rewrite",
                json!({"task": TASK}),
                Some(shout_workspace(&all_grants())),
                config,
            ))
            .await
            .unwrap()
            .run;
        let approval = asked(&engine, &run).await;
        engine.shutdown().await;
        (harness, run, approval)
    };

    // The writes from the answer to the end.
    let (harness, run, approval) = begin(Harness::new()).await;
    let counting = Arc::new(FaultyStore::counting(Arc::new(harness.store.clone())));
    let engine = build(&harness, counting.clone());
    engine.resolve(&run, &approval.id, allow()).await.unwrap();
    assert_eq!(settle(&engine, &run).await.status, RunStatus::Completed);
    let writes = counting.writes();
    assert!(writes >= 4, "{writes}");

    for boundary in 1..=writes {
        for fault in [Fault::Fail, Fault::Crash] {
            let case = format!("{fault:?} at write {boundary} of {writes}");
            let before = writer.executions();
            let (harness, run, approval) = begin(Harness::new()).await;
            let faulty = Arc::new(FaultyStore::new(
                Arc::new(harness.store.clone()),
                boundary,
                fault,
            ));
            let first = build(&harness, faulty.clone());
            let _ = first.resolve(&run, &approval.id, allow()).await;
            for _ in 0..400 {
                let ended = harness
                    .store
                    .head(&run)
                    .await
                    .unwrap()
                    .and_then(|head| head.status)
                    .is_some_and(RunStatus::is_final);
                if faulty.tripped() || ended {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            assert!(faulty.tripped(), "{case}: the fault happened");
            drop(first);
            harness.clock.advance(3_600_000);

            let second = build(&harness, Arc::new(harness.store.clone()));
            second.resume(&run).await.unwrap();
            match second.resolve(&run, &approval.id, allow()).await {
                Ok(_) => {}
                Err(error) => assert!(
                    matches!(
                        code(&error).as_str(),
                        "already_resolved" | "request_not_pending"
                    ),
                    "{case}: {error}"
                ),
            }
            let result = settle(&second, &run).await;
            assert_eq!(result.status, RunStatus::Completed, "{case}: {result:?}");
            assert_eq!(
                file(&harness, &run, "shout.py").await.as_deref(),
                Some(WRITTEN),
                "{case}"
            );
            let events = all_events(&second, &run).await;
            assert_eq!(count(&events, "tool.failed"), 0, "{case}");
            assert_eq!(count(&events, "approval.resolved"), 1, "{case}");
            assert!(writer.executions() > before, "{case}");
            harness.check.assert_clean();
        }
    }
}
