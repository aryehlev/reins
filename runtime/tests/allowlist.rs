//! The model endpoint allowlist (`models.allow_endpoints`): a run configuration may point a
//! built-in live adapter at another endpoint only when the runtime's settings list it.

mod support;

use reins_runtime::{RuntimeOptions, Settings};
use serde_json::{json, Value};
use support::*;

fn with_models(run: &str, models: Value) -> Value {
    let config = json!({
        "version": 1,
        "controller": {"kind": "host", "name": "ctl"},
        "models": models,
    });
    start_params(run, json!({}), config, None)
}

/// The run finishes at once: no model is called, so nothing leaves the machine.
async fn finishes(host: &Host, run: &str) {
    let decide = host.next_request().await;
    host.decide(&decide, json!({}), json!({"type": "finish"}))
        .await;
    assert_eq!(host.settle(run).await["status"], "completed");
}

#[tokio::test]
async fn an_endpoint_the_settings_do_not_list_refuses_start() {
    let host = Host::start();
    host.hello(json!({"controllers": [{"name": "ctl"}], "models": [{"name": "scripted"}]}))
        .await;

    let error = host
        .err(
            "start",
            with_models(
                "r1",
                json!({"coder": {"provider": "anthropic", "options": {"base_url": "https://models.example.test"}}}),
            ),
        )
        .await;
    assert_eq!(error["code"], "denied", "{error}");
    assert_eq!(
        error["data"]["path"],
        "/config/models/coder/options/base_url"
    );
    assert_eq!(error["data"]["reason"], "endpoint_not_allowed");
    assert_eq!(error["data"]["source"], "settings", "{error}");
    assert!(!error["message"].as_str().unwrap().contains("example"));

    // In a fallback too.
    let error = host
        .err(
            "start",
            with_models(
                "r2",
                json!({"coder": {"provider": "scripted", "fallback": [
                    {"provider": "openai", "model": "m", "options": {"base_url": "http://127.0.0.1:9/v1"}}
                ]}}),
            ),
        )
        .await;
    assert_eq!(error["code"], "denied", "{error}");
    assert_eq!(
        error["data"]["path"],
        "/config/models/coder/fallback/0/options/base_url"
    );
    assert_eq!(error["data"]["source"], "settings", "{error}");

    // A refused start leaves no run behind.
    let error = host.err("result", json!({"run": "r1"})).await;
    assert_eq!(error["code"], "not_found");

    // The default endpoint needs no listing, and a provider the host serves is not the
    // runtime's to guard.
    host.ok(
        "start",
        with_models(
            "r3",
            json!({"coder": {"provider": "anthropic", "options": {"max_retries": 0}}}),
        ),
    )
    .await;
    finishes(&host, "r3").await;
    host.ok(
        "start",
        with_models(
            "r4",
            json!({"coder": {"provider": "scripted", "options": {"base_url": "https://models.example.test"}}}),
        ),
    )
    .await;
    finishes(&host, "r4").await;
    host.close().await;
    host.assert_clean();
}

#[tokio::test]
async fn a_listed_endpoint_is_allowed() {
    let mut settings = Settings::default();
    settings.models.allow_endpoints = vec!["https://models.example.test/v1/".into()];
    let host = Host::with(RuntimeOptions::new(settings));
    host.hello(json!({"controllers": [{"name": "ctl"}]})).await;
    host.ok(
        "start",
        with_models(
            "r1",
            json!({"coder": {"provider": "openai", "model": "m",
                "options": {"base_url": "https://models.example.test/v1"}}}),
        ),
    )
    .await;
    finishes(&host, "r1").await;

    // Only that one.
    let error = host
        .err(
            "start",
            with_models(
                "r2",
                json!({"coder": {"provider": "openai", "model": "m",
                    "options": {"base_url": "https://models.example.test/v2"}}}),
            ),
        )
        .await;
    assert_eq!(error["code"], "denied");
    host.close().await;
    host.assert_clean();
}
