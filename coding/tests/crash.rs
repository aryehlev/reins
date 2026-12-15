//! Recovery of the coding loop at every persistence boundary.
//!
//! A short run of `coding.repair` over a directory workspace with the real workspace tools: the
//! baseline check fails, the model reads the file and proposes the patch, policy defers the
//! patch to the host, the host allows it, the model ends, the check passes and the loop
//! finishes. The store then fails, and separately "crashes" (the write takes effect but the
//! engine never learns so), at every single write of that run in turn; a fresh engine, with
//! fresh controller instances built by the registered factory, carries on over the same store
//! and state directory as a host would.
//!
//! In every case the result is identical, the patch was applied exactly once, the original
//! checkout is untouched, every message validates, a decide request sent again got the same
//! decision, and every decision replays identically on a controller that never saw the run.

mod support;

use std::collections::BTreeMap;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use reins_coding::register::repair_factory;
use reins_core::engine::Engine;
use reins_core::model::ScriptedProvider;
use reins_core::store::{MemoryStore, Store};
use reins_core::testing::{Fault, FaultyStore};
use reins_core::time::Clock;
use reins_protocol::common::{RunStatus, ToolSpec};
use reins_protocol::controller::Action;
use reins_protocol::host::{ApprovalResponse, ResolveResponse, ResultResult};
use reins_protocol::ident::RunId;
use reins_tools::StoreArtifacts;
use serde_json::{json, Value};
use support::rig::{params, Deployment};
use support::*;

fn options() -> Value {
    json!({"checks": ["python.test"]})
}

fn policy() -> Value {
    json!({"default": "allow", "rules": [{"tool": "workspace.apply_patch", "decision": "defer"}]})
}

fn provider() -> Arc<ScriptedProvider> {
    scripted(
        "coder",
        &[
            call("toolu_01", "workspace.read", json!({"path": "calc.py"})),
            call("toolu_02", "workspace.apply_patch", json!({"patch": PATCH})),
            out("Fixed add() to return a + b.", &[], "end"),
        ],
    )
}

/// Act as a host that allows every approval request, until the run is in a final state. Only
/// reads and resolves: `result` of a running run stores its partial diff, which would be a
/// write and make the boundaries depend on how often the host polls. Returns false when the
/// store went away (the injected fault) first.
async fn host(engine: &Engine, run: &RunId, faulty: &FaultyStore) -> bool {
    let mut after = 0;
    for _ in 0..4000 {
        if faulty.tripped() {
            return false;
        }
        let page = match engine.events(run, after, Some(1000), Some(10)).await {
            Ok(page) => page,
            Err(error) => {
                assert!(faulty.tripped(), "events failed without a fault: {error}");
                return false;
            }
        };
        after = page.next;
        if page.status.is_final() {
            return true;
        }
        if page.status != RunStatus::AwaitingApproval {
            continue;
        }
        let pending = match engine.pending(run).await {
            Ok(pending) => pending,
            Err(error) => {
                assert!(faulty.tripped(), "pending failed without a fault: {error}");
                return false;
            }
        };
        for request in pending {
            let allow = ResolveResponse::Approval(ApprovalResponse::allow());
            match engine.resolve(run, request.id(), allow).await {
                Ok(_) => {}
                Err(error) if error.code().as_str() == "already_resolved" => {}
                Err(error) => {
                    assert!(faulty.tripped(), "resolve failed without a fault: {error}");
                    return false;
                }
            }
        }
    }
    panic!("the host gave up waiting for {run}");
}

/// What must not depend on interruptions.
fn essence(result: &ResultResult) -> Value {
    let evidence: Vec<Value> = result
        .evidence
        .iter()
        .map(|item| json!([item.name, item.passed, item.revision, item.summary]))
        .collect();
    json!({
        "status": result.status,
        "output": result.output,
        "diffs": result.diffs,
        "evidence": evidence,
        "error": result.error,
        "steps": result.usage.steps,
    })
}

struct Case {
    result: ResultResult,
    events: Vec<Value>,
    /// Writes of the first engine.
    writes: usize,
    patches: usize,
    untouched: bool,
    deployment: Deployment,
}

/// Run the scenario with the store breaking at write `n` of the first engine (`None`: never),
/// then a fresh engine without a fault finishing it.
async fn case(fault: Option<(usize, Fault)>) -> Case {
    let repo = repo(false);
    let before = snapshot(&repo.original);
    let deployment = Deployment::new(provider());
    let store = MemoryStore::new();
    let run = RunId::new("run_crash").unwrap();
    let mut first_writes = None;
    for stage in [fault, None] {
        let faulty = Arc::new(match stage {
            Some((n, kind)) => FaultyStore::new(Arc::new(store.clone()), n, kind),
            None => FaultyStore::counting(Arc::new(store.clone())),
        });
        let (engine, _) = deployment
            .engine(faulty.clone() as Arc<dyn Store>, &repo.state)
            .await;
        let label = format!("{fault:?}, stage {stage:?}");
        let alive = match store.load(&run).await.unwrap() {
            None => {
                let started = engine
                    .start(params(
                        run.as_str(),
                        &repo.original,
                        "coding.repair",
                        options(),
                        policy(),
                        &["python.test"],
                        60,
                    ))
                    .await;
                assert_eq!(
                    started.is_err(),
                    matches!(stage, Some((1, _))),
                    "{label}: start fails exactly when its own write does"
                );
                started.is_ok()
            }
            Some(stored) => {
                let now = deployment.clock.now_ms();
                if stored
                    .lease
                    .as_ref()
                    .is_some_and(|lease| lease.expires_at_ms > now)
                {
                    // The dead owner's lease still holds.
                    deployment.clock.advance(AFTER_LEASE_MS);
                }
                let resumed = engine.resume(&run).await;
                assert!(resumed.is_ok() || faulty.tripped(), "{label}: {resumed:?}");
                resumed.is_ok()
            }
        };
        let finished = alive && host(&engine, &run, &faulty).await;
        first_writes.get_or_insert(faulty.writes());
        if stage.is_none() {
            assert!(finished, "{label}: the last engine finishes the run");
            let result = engine.result(&run, None).await.unwrap();
            let events = events(&engine, &run).await;
            engine.shutdown().await;
            return Case {
                result,
                events,
                writes: first_writes.unwrap_or(0),
                patches: deployment.patches.load(Ordering::SeqCst),
                untouched: snapshot(&repo.original) == before,
                deployment,
            };
        }
        if !faulty.tripped() {
            assert!(finished, "{label}: the run ended before the fault was due");
        }
        // The process dies.
        engine.shutdown().await;
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    unreachable!("the last stage returns")
}

/// A decide request sent again (after a recovery) got the same decision, and every decision
/// replays identically on a controller that never saw the run.
fn replay(case: &Case, label: &str) {
    let decisions = case.deployment.decisions.lock().unwrap().clone();
    assert!(!decisions.is_empty(), "{label}");
    let mut by_id: BTreeMap<String, usize> = BTreeMap::new();
    for (index, (call, decision)) in decisions.iter().enumerate() {
        if let Some(first) = by_id.get(call.id.as_str()) {
            let (earlier_call, earlier) = &decisions[*first];
            assert_eq!(earlier_call, call, "{label}: request {} changed", call.id);
            assert_eq!(earlier, decision, "{label}: decision {} changed", call.id);
        } else {
            by_id.insert(call.id.to_string(), index);
        }
    }
    let sink = StoreArtifacts::new(Arc::new(MemoryStore::new()));
    let specs: Vec<ToolSpec> = case
        .deployment
        .tools(sink)
        .iter()
        .map(|tool| tool.spec())
        .collect();
    let options = options();
    let fresh = repair_factory(&specs)(options.as_object()).unwrap();
    let runtime = tokio::runtime::Handle::current();
    for (call, decision) in &decisions {
        let again =
            tokio::task::block_in_place(|| runtime.block_on(fresh.decide(call.clone()))).unwrap();
        assert_eq!(&again, decision, "{label}: replay of {}", call.id);
    }
}

fn kinds(events: &[Value], kind: &str) -> usize {
    events.iter().filter(|event| event["type"] == kind).count()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failure_or_crash_at_any_write_gives_the_same_verified_fix() {
    let baseline = case(None).await;
    let result = &baseline.result;
    assert_eq!(result.status, RunStatus::Completed, "{result:#?}");
    assert_eq!(result.output.as_ref().unwrap()["attempts"], 1);
    assert_eq!(baseline.patches, 1);
    assert!(baseline.untouched);
    assert_eq!(kinds(&baseline.events, "approval.requested"), 1);
    assert!(result
        .evidence
        .iter()
        .any(|item| item.passed && item.revision.as_ref() == Some(&result.diffs[0].revision)));
    baseline.deployment.check.assert_clean();
    replay(&baseline, "baseline");
    let finishes = baseline
        .deployment
        .decisions
        .lock()
        .unwrap()
        .iter()
        .filter(|(_, decision)| matches!(decision.action, Action::Finish { .. }))
        .count();
    assert_eq!(finishes, 1);
    let writes = baseline.writes;
    assert!(
        writes > 8,
        "the run writes at several boundaries ({writes})"
    );
    eprintln!("the baseline run writes {writes} times");
    let expected = essence(result);

    let mut reconciled = std::collections::BTreeSet::new();
    for n in 1..=writes {
        for fault in [Fault::Fail, Fault::Crash] {
            let label = format!("write {n} of {writes}, {fault:?}");
            let outcome = case(Some((n, fault))).await;
            assert_eq!(essence(&outcome.result), expected, "{label}");
            assert_eq!(outcome.patches, 1, "{label}: the patch ran exactly once");
            assert!(outcome.untouched, "{label}: the original changed");
            for (index, event) in outcome.events.iter().enumerate() {
                assert_eq!(event["seq"], json!(index as u64 + 1), "{label}");
            }
            assert_eq!(kinds(&outcome.events, "run.completed"), 1, "{label}");
            assert_eq!(
                outcome.events.last().unwrap()["type"],
                "run.completed",
                "{label}"
            );
            assert_eq!(kinds(&outcome.events, "approval.resolved"), 1, "{label}");
            outcome.deployment.check.assert_clean();
            replay(&outcome, &label);
            reconciled.extend(
                outcome
                    .events
                    .iter()
                    .filter(|event| {
                        event["type"] == "effect.reconciled"
                            && event["tool"] == "workspace.apply_patch"
                    })
                    .map(|event| event["outcome"].as_str().unwrap_or_default().to_owned()),
            );
        }
    }
    // Both kinds of interruption of the patch happened: before it was applied, and after it
    // was applied but before its result was recorded.
    assert!(reconciled.contains("not_applied"), "{reconciled:?}");
    assert!(reconciled.contains("applied"), "{reconciled:?}");
}
