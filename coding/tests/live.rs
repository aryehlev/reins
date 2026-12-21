//! A live smoke test against the Anthropic API. It is `#[ignore]`d and returns early without
//! `ANTHROPIC_API_KEY`; run it by hand with
//! `ANTHROPIC_API_KEY=... cargo test -p reins-coding --test live -- --ignored`.
//! It uses the adapter's default model and the exit test's repository.
//!
//! With `REINS_LIVE_RECORD_DIR` set, the run's model calls are recorded (through
//! `RecordingProvider`) to `<dir>/repair.jsonl`, scrubbed as `tests/recorded.rs` expects: the
//! run's temporary directory becomes `<temporary>`, the model is named `recorded-model`, and
//! nothing is written when the API key appears in it. Copied to `tests/fixtures/repair.jsonl`,
//! it replaces the recording that `tests/recorded.rs` replays.

mod support;

use std::path::PathBuf;
use std::sync::Arc;

use reins_coding::{require, CodingAgent};
use reins_core::agent::Task;
use reins_core::model::ModelProvider;
use reins_models::record::Recording;
use reins_models::{AnthropicProvider, RecordingProvider};
use reins_protocol::common::RunStatus;
use support::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "calls the Anthropic API; needs ANTHROPIC_API_KEY"]
async fn a_live_model_fixes_the_failing_test() {
    if std::env::var_os("ANTHROPIC_API_KEY").is_none() {
        eprintln!("ANTHROPIC_API_KEY is not set; the live test does nothing");
        return;
    }
    if !python() {
        return;
    }
    let repo = repo(true);
    let before = snapshot(&repo.original);
    let record_dir = std::env::var_os("REINS_LIVE_RECORD_DIR").map(PathBuf::from);
    let live: Arc<dyn ModelProvider> = Arc::new(AnthropicProvider::new());
    let recording = record_dir
        .as_ref()
        .map(|_| Arc::new(RecordingProvider::new(live.clone())));
    let model = match &recording {
        Some(recording) => recording.clone() as Arc<dyn ModelProvider>,
        None => live,
    };
    let agent = CodingAgent::builder(model, &repo.state)
        .profile(profile())
        .verify(require(["python.test"]))
        .max_steps(80)
        .build()
        .await
        .unwrap();
    let run = agent.start(Task::new(TASK), &repo.original).await.unwrap();
    let result = run.result().await.unwrap();
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    assert_eq!(snapshot(&repo.original), before);
    let verified = agent.diff(&run, &result).await.unwrap();
    verified.apply_to(&repo.original).unwrap();
    assert!(tests_pass(&repo.original));
    if let (Some(recording), Some(dir)) = (recording, record_dir) {
        let text = scrub(&recording.to_jsonl(), &repo);
        let key = std::env::var("ANTHROPIC_API_KEY").unwrap_or_default();
        assert!(
            key.is_empty() || !text.contains(&key),
            "the recording holds the API key; nothing is written"
        );
        std::fs::create_dir_all(&dir).unwrap();
        let temporary = dir.join(".repair.jsonl.tmp");
        std::fs::write(&temporary, text).unwrap();
        std::fs::rename(&temporary, dir.join("repair.jsonl")).unwrap();
        eprintln!("recorded {}", dir.join("repair.jsonl").display());
    }
}

/// The recording with the run's temporary directory replaced by `<temporary>` and every model
/// named `recorded-model` (as `tests/recorded.rs` writes its fixture).
fn scrub(text: &str, repo: &Repo) -> String {
    let mut text = text.to_owned();
    for dir in [repo.original.parent(), repo.state.parent()]
        .into_iter()
        .flatten()
    {
        text = text.replace(dir.to_str().unwrap(), "<temporary>");
    }
    text.lines()
        .map(|line| {
            let mut recording: Recording = serde_json::from_str(line).unwrap();
            if recording.model.is_some() {
                recording.model = Some("recorded-model".to_owned());
            }
            recording.to_line() + "\n"
        })
        .collect()
}
