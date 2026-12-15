//! A live smoke test against the Anthropic API. It is `#[ignore]`d and returns early without
//! `ANTHROPIC_API_KEY`; run it by hand with
//! `ANTHROPIC_API_KEY=... cargo test -p reins-coding --test live -- --ignored`.
//! It uses the adapter's default model and the exit test's repository.

mod support;

use std::sync::Arc;

use reins_coding::{require, CodingAgent};
use reins_core::agent::Task;
use reins_models::AnthropicProvider;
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
    let agent = CodingAgent::builder(Arc::new(AnthropicProvider::new()), &repo.state)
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
}
