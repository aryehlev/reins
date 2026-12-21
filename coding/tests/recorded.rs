//! The coding loop against a recorded model (offline): `fixtures/repair.jsonl` holds the model
//! calls of a run that fixes the exit test's repository (search, read, a wrong patch, the
//! repair, the right patch, a summary), as `reins_models::RecordingProvider` wrote them. A
//! sequential `ReplayProvider` answers the run's model calls from it; the tools, the checks and
//! the verified diff run for real. The fixture was recorded from the scripted model of the exit
//! test (`write_recorded_repair`); `tests/live.rs` records the same run against the live API
//! (`REINS_LIVE_RECORD_DIR`), whose scrubbed file can replace it.

#![cfg(feature = "tools")]

mod support;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use reins_coding::{require, CodingAgent};
use reins_core::agent::Task;
use reins_core::model::ModelProvider;
use reins_models::record::Recording;
use reins_models::{RecordingProvider, ReplayProvider};
use reins_protocol::common::RunStatus;
use reins_protocol::host::ResultResult;
use reins_protocol::ErrorCode;
use support::*;

/// The model name recordings use in place of the provider's model identifier.
const RECORDED_MODEL: &str = "recorded-model";

/// What the temporary directory of a recorded run is replaced with.
const TEMPORARY: &str = "<temporary>";

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/repair.jsonl")
}

async fn run_with(model: Arc<dyn ModelProvider>, repo: &Repo) -> ResultResult {
    let agent = CodingAgent::builder(model, &repo.state)
        .profile(profile())
        .verify(require(["python.test"]))
        .max_steps(80)
        .build()
        .await
        .unwrap();
    let before = snapshot(&repo.original);
    let run = agent.start(Task::new(TASK), &repo.original).await.unwrap();
    let result = run.result().await.unwrap();
    if result.status == RunStatus::Completed {
        // The checkout is untouched until the host applies the verified diff.
        assert_eq!(snapshot(&repo.original), before);
        let verified = agent.diff(&run, &result).await.unwrap();
        verified.apply_to(&repo.original).unwrap();
    }
    result
}

/// The replayed run completes: its verified diff applies to the checkout, whose tests then
/// pass, and every recorded call was used.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn a_recorded_model_fixes_the_failing_test() {
    if !python() {
        return;
    }
    let repo = repo(true);
    assert!(!tests_pass(&repo.original), "the fixture's test must fail");
    let replay = Arc::new(ReplayProvider::from_file(fixture()).unwrap().sequential());
    let result = run_with(replay.clone(), &repo).await;
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    assert_eq!(result.output.as_ref().unwrap()["checks"][0]["passed"], true);
    assert!(tests_pass(&repo.original));
    assert_eq!(replay.unused(), 0, "every recorded call is used");
}

/// A replay without the recording fails the run's first model call with `replay_miss`: the
/// recording is what answers the model calls of the test above.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn an_empty_replay_fails_the_run() {
    if !python() {
        return;
    }
    let repo = repo(true);
    let replay = Arc::new(ReplayProvider::from_jsonl("").unwrap().sequential());
    let result = run_with(replay, &repo).await;
    assert_eq!(result.status, RunStatus::Failed, "{result:?}");
    let error = result.error.expect("the run's error");
    assert_eq!(error.code, ErrorCode::ModelFailed, "{error:?}");
    assert_eq!(
        error
            .data_member("reason")
            .and_then(|reason| reason.as_str()),
        Some("replay_miss"),
        "{error:?}"
    );
}

/// The committed recording is scrubbed: every line is a recording of format 1 whose model, if
/// any, is `recorded-model`, and the file holds no temporary path, key-shaped string, bearer
/// token or e-mail address.
#[test]
fn the_recording_is_scrubbed() {
    let text = std::fs::read_to_string(fixture()).unwrap();
    let lines: Vec<&str> = text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect();
    assert!(lines.len() >= 6, "{} recorded calls", lines.len());
    for line in &lines {
        let recording: Recording = serde_json::from_str(line).unwrap();
        assert_eq!(recording.v, 1);
        assert!(
            recording
                .model
                .as_deref()
                .is_none_or(|model| model == RECORDED_MODEL),
            "model {:?}",
            recording.model
        );
    }
    if let Some(reason) = unscrubbed(&text) {
        panic!("fixtures/repair.jsonl: {reason}");
    }
}

/// The check of the test above recognizes what must not be committed.
#[test]
fn unscrubbed_text_is_recognized() {
    for (text, reason) in [
        ("File \"/tmp/.tmpAbC/state/test_calc.py\"", "temporary path"),
        ("key sk-ant-api03-fake-NOT-A-REAL-key", "key-shaped"),
        ("Authorization: Bearer fake-token", "bearer"),
        ("write to someone@example.com", "e-mail"),
    ] {
        let found = unscrubbed(text).unwrap_or_default();
        assert!(found.contains(reason), "{text}: {found:?}");
    }
    for text in [
        "<temporary>/state",
        "task-list",
        "a @decorator",
        "user@localhost",
    ] {
        assert_eq!(unscrubbed(text), None, "{text}");
    }
}

/// Why `text` is not fit to commit: a temporary path, a key-shaped string (`sk-` at the start
/// of a word), a bearer token or an e-mail address.
fn unscrubbed(text: &str) -> Option<String> {
    let temporary = std::env::temp_dir();
    for path in [
        "/tmp/",
        "/var/folders/",
        temporary.to_str().unwrap_or("/tmp/"),
    ] {
        if text.contains(path) {
            return Some(format!("it holds the temporary path {path}"));
        }
    }
    if text.contains("Bearer ") {
        return Some("it holds a bearer token".to_owned());
    }
    let bytes = text.as_bytes();
    for (at, _) in text.match_indices("sk-") {
        if (at == 0 || !bytes[at - 1].is_ascii_alphanumeric())
            && bytes.get(at + 3).is_some_and(u8::is_ascii_alphanumeric)
        {
            return Some(format!("it holds a key-shaped string at byte {at}"));
        }
    }
    for (at, _) in text.match_indices('@') {
        let local = at > 0 && bytes[at - 1].is_ascii_alphanumeric();
        let domain: String = text[at + 1..]
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '.' || *c == '-')
            .collect();
        let dotted = domain
            .trim_end_matches('.')
            .rsplit_once('.')
            .is_some_and(|(name, top)| {
                !name.is_empty() && top.len() >= 2 && top.chars().all(|c| c.is_ascii_alphabetic())
            });
        if local && dotted {
            return Some(format!("it holds an e-mail address at byte {at}"));
        }
    }
    None
}

/// Writes `fixtures/repair.jsonl` from the exit test's scripted model, through a
/// `RecordingProvider`. Run with `REINS_WIRE_WRITE=1` after changing the loop's requests:
/// `cargo test -p reins-coding --test recorded -- --ignored write_recorded_repair`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "writes tests/fixtures/repair.jsonl; set REINS_WIRE_WRITE=1"]
async fn write_recorded_repair() {
    if std::env::var("REINS_WIRE_WRITE").as_deref() != Ok("1") || !python() {
        eprintln!("REINS_WIRE_WRITE is not 1 (or python3 is missing); skipped");
        return;
    }
    let repo = repo(true);
    let recording = Arc::new(RecordingProvider::new(scripted("coder", &fix_script())));
    let result = run_with(recording.clone(), &repo).await;
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    let text = scrub(&recording.to_jsonl(), &repo);
    if let Some(reason) = unscrubbed(&text) {
        panic!("the recording is not written: {reason}");
    }
    std::fs::create_dir_all(fixture().parent().unwrap()).unwrap();
    let temporary = fixture().with_extension("jsonl.tmp");
    std::fs::write(&temporary, text).unwrap();
    std::fs::rename(&temporary, fixture()).unwrap();
}

/// The recording with the run's temporary directory replaced and every model named
/// `recorded-model`.
fn scrub(text: &str, repo: &Repo) -> String {
    let mut text = text.to_owned();
    for dir in [repo.original.parent(), repo.state.parent()]
        .into_iter()
        .flatten()
    {
        text = text.replace(dir.to_str().unwrap(), TEMPORARY);
    }
    text.lines()
        .map(|line| {
            let mut recording: Recording = serde_json::from_str(line).unwrap();
            if recording.model.is_some() {
                recording.model = Some(RECORDED_MODEL.to_owned());
            }
            recording.to_line() + "\n"
        })
        .collect()
}
