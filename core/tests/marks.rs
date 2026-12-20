//! Run marks (revision 1.4): `Engine::start_marked` stores the embedding's marks in the commit
//! that creates the run, so a run never exists without them; marks that break the rules (a
//! reference outside `x-`, too many, too large, the same reference twice) are refused with
//! `internal` and create nothing. The crash matrix (`crash_matrix.rs`, case `discard`) checks that
//! the marks exist exactly when the run does at every fault.

mod support;

use reins_core::controller::{DecideCall, Decision, FnController};
use reins_core::engine::{Engine, MAX_MARK_BYTES, MAX_RUN_MARKS};
use reins_core::store::{ArtifactRecord, Store};
use reins_protocol::common::{ArtifactKind, RunStatus};
use reins_protocol::host::StartParams;
use reins_protocol::ErrorObject;
use serde_json::{json, Map};
use support::*;

fn finish(_call: DecideCall) -> Result<Decision, ErrorObject> {
    Ok(Decision::new(
        Map::new(),
        serde_json::from_value(json!({"type": "finish", "output": {"done": true}})).unwrap(),
    ))
}

fn engine(harness: &Harness) -> Engine {
    harness
        .builder()
        .controller("c", controller(FnController::new(finish)))
        .build()
        .unwrap()
}

fn params(name: &str) -> StartParams {
    start_params(
        name,
        json!({}),
        None,
        config(json!({"version": 1, "controller": {"kind": "builtin", "name": "c"}})),
    )
}

fn mark(reference: &str, content: Vec<u8>) -> ArtifactRecord {
    let mut mark = ArtifactRecord::new(ArtifactKind::Text, Some("text/plain"), content);
    mark.descriptor.reference = reference.parse().unwrap();
    mark
}

#[tokio::test]
async fn marks_are_created_with_the_run() {
    let harness = Harness::new();
    let engine = engine(&harness);
    let mut origin = ArtifactRecord::json(&json!({"transport": "pipe"}));
    origin.descriptor.reference = "x-origin".parse().unwrap();
    let owner = mark("x-owner", b"principal-a".to_vec());
    let run = engine
        .start_marked(params("marked"), vec![origin.clone(), owner.clone()])
        .await
        .unwrap()
        .run;
    for expected in [&origin, &owner] {
        let found = harness
            .store
            .artifact(&run, expected.descriptor.reference.as_str())
            .await
            .unwrap()
            .expect("the mark is stored with the run");
        assert_eq!(found.content, expected.content);
    }
    assert_eq!(ended(&engine, &run).await.status, RunStatus::Completed);
    // The first commit of the run holds them: its log starts with run.started.
    assert_eq!(all_events(&engine, &run).await[0]["type"], "run.started");

    // The bounds themselves are accepted.
    let most: Vec<ArtifactRecord> = (0..MAX_RUN_MARKS)
        .map(|index| mark(&format!("x-mark-{index}"), vec![b'm'; 8]))
        .collect();
    engine.start_marked(params("most"), most).await.unwrap();
    let largest = mark("x-large", vec![b'l'; MAX_MARK_BYTES]);
    let run = engine
        .start_marked(params("largest"), vec![largest])
        .await
        .unwrap()
        .run;
    let found = harness
        .store
        .artifact(&run, "x-large")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(found.content.len(), MAX_MARK_BYTES);
    harness.check.assert_clean();
}

/// What a refused set of marks is, the marks, and the `bound`, `limit` and `size` the error names.
type Refusal = (
    &'static str,
    Vec<ArtifactRecord>,
    Option<(&'static str, usize, usize)>,
);

#[tokio::test]
async fn marks_that_break_the_rules_create_nothing() {
    let harness = Harness::new();
    let engine = engine(&harness);
    let too_many: Vec<ArtifactRecord> = (0..=MAX_RUN_MARKS)
        .map(|index| mark(&format!("x-mark-{index}"), vec![b'm'; 8]))
        .collect();
    let cases: Vec<Refusal> = vec![
        (
            "a reference outside x-",
            vec![ArtifactRecord::json(&json!({"transport": "pipe"}))],
            None,
        ),
        (
            "too many marks",
            too_many,
            Some(("run_marks", MAX_RUN_MARKS, MAX_RUN_MARKS + 1)),
        ),
        (
            "a mark too large",
            vec![mark("x-large", vec![b'l'; MAX_MARK_BYTES + 1])],
            Some(("mark_bytes", MAX_MARK_BYTES, MAX_MARK_BYTES + 1)),
        ),
        (
            "the same reference twice",
            vec![
                mark("x-twice", b"1".to_vec()),
                mark("x-twice", b"2".to_vec()),
            ],
            None,
        ),
    ];
    for (index, (what, marks, bound)) in cases.into_iter().enumerate() {
        let name = format!("refused_{index}");
        let error = engine
            .start_marked(params(&name), marks)
            .await
            .expect_err(what);
        assert_eq!(code(&error), "internal", "{what}: {error}");
        if let Some((name, limit, size)) = bound {
            assert_eq!(error.data_member("bound"), Some(&json!(name)), "{what}");
            assert_eq!(error.data_member("limit"), Some(&json!(limit)), "{what}");
            assert_eq!(error.data_member("size"), Some(&json!(size)), "{what}");
        }
        assert!(
            harness.store.load(&run_id(&name)).await.unwrap().is_none(),
            "{what}: no run was created"
        );
    }
    assert!(harness.store.runs().await.unwrap().is_empty());
}
