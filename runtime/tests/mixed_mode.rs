//! A runtime that serves a pipe host and HTTP at once (protocol section 11.4): what the pipe host
//! serves (controllers, tools, models, policies) is never offered to a run that an HTTP operation
//! starts or recovers, nor to a run started over HTTP whoever recovers it.

mod support;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use reins_core::store::{
    ArtifactRecord, Commit, EffectRecord, MemoryStore, RunHead, Store, StoreError, StoredRun,
};
use reins_protocol::ident::{EffectId, RunId};
use reins_runtime::{RuntimeOptions, Settings};
use serde_json::{json, Value};
use support::http::*;

/// What the pipe host of these tests serves: a controller, a tool of its own, a tool with the
/// name of one the remote worker provides, a model and a policy.
fn host_provides() -> Value {
    json!({
        "controllers": [{"name": "ctl"}],
        "tools": [support::plain_tool("host.secret", true), support::plain_tool("ci.run", true)],
        "models": [{"name": "host-model"}],
        "policies": [{"name": "pol"}]
    })
}

/// A runtime that serves a pipe and HTTP on one store, with its pipe host after `hello`.
struct Mixed {
    host: Arc<support::Host>,
    address: SocketAddr,
    host_auth: String,
    worker_auth: String,
    _dir: tempfile::TempDir,
}

impl Mixed {
    async fn start(store: Arc<dyn Store>) -> Mixed {
        let dir = tempfile::tempdir().unwrap();
        let host_token = fake_token("host");
        let worker_token = fake_token("worker");
        let settings = settings_json(
            dir.path(),
            &host_token,
            &worker_token,
            json!({"stdio": true}),
            json!({}),
        );
        let settings = Settings::from_json(&settings.to_string()).expect("valid settings");
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let host = support::Host::with(
            RuntimeOptions::new(settings)
                .with_http_listener(listener)
                .with_store(store),
        );
        host.hello_with(
            json!(["finish", "tool", "model", "remote_workers"]),
            host_provides(),
        )
        .await;
        let mixed = Mixed {
            host,
            address,
            host_auth: format!("Bearer {host_token}"),
            worker_auth: format!("Bearer {worker_token}"),
            _dir: dir,
        };
        let announced = mixed
            .post(
                false,
                &format!("/v1/workers/{WORKER}/hello"),
                json!({"protocol": {"min": 1, "max": 1}, "worker": {"name": "w", "version": "1"},
                    "capabilities": ["tool", "finish", "model"], "provides": worker_provides()}),
            )
            .await;
        assert_eq!(announced.status, 200, "{:?}", announced.json());
        mixed
    }

    async fn post(&self, host: bool, target: &str, body: Value) -> Reply {
        let auth = if host {
            &self.host_auth
        } else {
            &self.worker_auth
        };
        let body = body.to_string();
        let reply = send(
            self.address,
            "POST",
            target,
            &[
                ("Authorization", auth.as_str()),
                ("Content-Type", "application/json"),
            ],
            Some(body.as_bytes()),
        )
        .await;
        reply.assert_protocol();
        reply
    }

    /// The next leased request of the remote worker.
    async fn leased(&self) -> Value {
        let reply = self
            .post(
                false,
                &format!("/v1/workers/{WORKER}/lease"),
                json!({"wait_ms": 10000}),
            )
            .await;
        assert_eq!(reply.status, 200, "{:?}", reply.json());
        reply.json()
    }

    async fn reply(&self, lease: &Value, body: Value) -> Reply {
        let target = format!(
            "/v1/workers/{WORKER}/leases/{}/reply",
            lease["lease"].as_str().unwrap()
        );
        self.post(false, &target, body).await
    }

    /// Fail when the pipe host was sent a request.
    async fn assert_pipe_host_asked_nothing(&self) {
        let asked = self.host.try_next_request(Duration::from_millis(300)).await;
        assert!(asked.is_none(), "the pipe host was asked {asked:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_http_start_is_served_nothing_the_pipe_host_serves() {
    let mixed = Mixed::start(Arc::new(MemoryStore::new())).await;

    // The remote worker and the pipe host both provide ci.run; only the worker's counts for a
    // run started over HTTP, so the name is not provided twice.
    let started = mixed.post(true, "/v1/runs", remote_run("r1", false)).await;
    assert_eq!(started.status, 200, "{:?}", started.json());

    // A tool or a model only the pipe host provides is unknown to a run started over HTTP, as
    // on a pipe whose host does not provide it.
    let mut secret = remote_run("r2", false);
    secret["config"]["tools"] = json!(["host.secret"]);
    secret["config"]["policy"] = json!({"default": "allow"});
    let refused = mixed.post(true, "/v1/runs", secret).await;
    assert_eq!(refused.status, 422, "{:?}", refused.json());
    assert_eq!(refused.code(), "validation_failed");
    assert_eq!(refused.data()["stage"], "config");
    assert!(
        refused.json()["error"]["message"]
            .as_str()
            .unwrap()
            .contains("unknown tool host.secret"),
        "{:?}",
        refused.json()
    );
    let mut model = remote_run("r3", false);
    model["config"]["models"] = json!({"main": {"provider": "host-model", "model": "m"}});
    let refused = mixed.post(true, "/v1/runs", model).await;
    assert_eq!(refused.status, 422, "{:?}", refused.json());
    assert!(
        refused.json()["error"]["message"]
            .as_str()
            .unwrap()
            .contains("unknown model provider host-model"),
        "{:?}",
        refused.json()
    );
    for run in ["r2", "r3"] {
        let reply = send(
            mixed.address,
            "GET",
            &format!("/v1/runs/{run}/result"),
            &[("Authorization", mixed.host_auth.as_str())],
            None,
        )
        .await;
        assert_eq!(reply.code(), "not_found", "{run}: {:?}", reply.json());
    }

    // The call of ci.run goes to the remote worker, never to the pipe host.
    let decide = mixed.leased().await;
    let reply = mixed
        .reply(
            &decide,
            decision(
                &decide["request"],
                json!({"type": "tool", "name": "ci.run", "args": {}}),
            ),
        )
        .await;
    assert_eq!(reply.status, 200, "{:?}", reply.json());
    let call = mixed.leased().await;
    assert_eq!(call["request"]["capability"], "tool:ci.run", "{call}");
    mixed.assert_pipe_host_asked_nothing().await;
    mixed.host.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_recovery_over_http_is_served_nothing_the_pipe_host_serves_and_an_http_run_never_is() {
    let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let first = Mixed::start(store.clone()).await;
    // A run of the pipe host, with its controller and its tool, waits for a decision.
    let params = support::start_params(
        "piped",
        json!({"goal": "test"}),
        json!({"version": 1, "controller": {"kind": "host", "name": "ctl"},
            "tools": ["host.secret"], "policy": {"default": "allow"}}),
        None,
    );
    first.host.ok("start", params).await;
    let decide = first.host.next_request().await;
    assert_eq!(decide["op"], "decide", "{decide}");
    // A run started over HTTP waits for its remote controller.
    let started = first
        .post(true, "/v1/runs", remote_run("httped", false))
        .await;
    assert_eq!(started.status, 200, "{:?}", started.json());
    let leased = first.leased().await;
    assert_eq!(leased["request"]["run"], "httped");
    first.host.close().await;

    // Another process on the same store, with a pipe host that serves the same.
    let second = Mixed::start(store.clone()).await;
    // Recovered over HTTP, the run of the pipe host cannot have its controller.
    let resumed = second.post(true, "/v1/runs/piped/resume", json!({})).await;
    assert_eq!(resumed.status, 500, "{:?}", resumed.json());
    assert_eq!(resumed.code(), "internal");
    assert!(
        resumed.json()["error"]["message"]
            .as_str()
            .unwrap()
            .contains("cannot be recovered here"),
        "{:?}",
        resumed.json()
    );
    second.assert_pipe_host_asked_nothing().await;

    // Recovered by the pipe host, the run started over HTTP is still served nothing by it: ci.run
    // comes from the remote worker alone, and the call is leased.
    let resumed = second.host.ok("resume", json!({"run": "httped"})).await;
    assert_eq!(resumed["run"], "httped", "{resumed}");
    let decide = second.leased().await;
    assert_eq!(decide["request"]["run"], "httped", "{decide}");
    let reply = second
        .reply(
            &decide,
            decision(
                &decide["request"],
                json!({"type": "tool", "name": "ci.run", "args": {}}),
            ),
        )
        .await;
    assert_eq!(reply.status, 200, "{:?}", reply.json());
    let call = second.leased().await;
    assert_eq!(call["request"]["capability"], "tool:ci.run", "{call}");
    second.assert_pipe_host_asked_nothing().await;

    // The pipe host recovers its own run with its own controller.
    second.host.ok("resume", json!({"run": "piped"})).await;
    let decide = second.host.next_request().await;
    assert_eq!(decide["op"], "decide", "{decide}");
    assert_eq!(decide["run"], "piped");
    second
        .host
        .decide(
            &decide,
            json!({}),
            json!({"type": "finish", "output": "done"}),
        )
        .await;
    let result = second.host.settle("piped").await;
    assert_eq!(result["status"], "completed", "{result}");
    second.host.close().await;
}

/// A store that refuses the mark of a run started over HTTP.
struct NoMark(MemoryStore);

#[async_trait]
impl Store for NoMark {
    async fn create(&self, commit: Commit) -> Result<u64, StoreError> {
        self.0.create(commit).await
    }
    async fn load(&self, run: &RunId) -> Result<Option<StoredRun>, StoreError> {
        self.0.load(run).await
    }
    async fn head(&self, run: &RunId) -> Result<Option<RunHead>, StoreError> {
        self.0.head(run).await
    }
    async fn commit(&self, commit: Commit) -> Result<u64, StoreError> {
        self.0.commit(commit).await
    }
    async fn events(
        &self,
        run: &RunId,
        after: u64,
        limit: usize,
    ) -> Result<Vec<Value>, StoreError> {
        self.0.events(run, after, limit).await
    }
    async fn effect(
        &self,
        run: &RunId,
        effect: &EffectId,
    ) -> Result<Option<EffectRecord>, StoreError> {
        self.0.effect(run, effect).await
    }
    async fn artifact(
        &self,
        run: &RunId,
        reference: &str,
    ) -> Result<Option<ArtifactRecord>, StoreError> {
        self.0.artifact(run, reference).await
    }
    async fn put_artifact(&self, run: &RunId, artifact: ArtifactRecord) -> Result<(), StoreError> {
        if artifact.descriptor.reference.as_str() == "x-origin" {
            return Err(StoreError::Unavailable("the test store refuses it".into()));
        }
        self.0.put_artifact(run, artifact).await
    }
    async fn acquire(
        &self,
        run: &RunId,
        owner: &str,
        now_ms: u64,
        until_ms: u64,
    ) -> Result<u64, StoreError> {
        self.0.acquire(run, owner, now_ms, until_ms).await
    }
    async fn release(&self, run: &RunId, owner: &str) -> Result<(), StoreError> {
        self.0.release(run, owner).await
    }
    async fn runs(&self) -> Result<Vec<RunId>, StoreError> {
        self.0.runs().await
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_run_started_over_http_whose_mark_cannot_be_stored_is_cancelled() {
    let store: Arc<dyn Store> = Arc::new(NoMark(MemoryStore::new()));
    let server = Server::with_options(json!({}), json!({}), move |options| {
        options.with_store(store)
    })
    .await;
    server.announce(worker_provides()).await;
    let started = server.post("/v1/runs", remote_run("unmarked", false)).await;
    assert_eq!(started.status, 200, "{:?}", started.json());
    let result = server.settle("unmarked").await;
    assert_eq!(result["status"], "cancelled", "{result}");
    let events = server.events("unmarked").await;
    let cancelled = events
        .iter()
        .find(|event| event["type"] == "run.cancelled")
        .expect("run.cancelled");
    assert!(
        cancelled["reason"]
            .as_str()
            .unwrap_or_default()
            .contains("started over HTTP"),
        "{cancelled}"
    );
    server.stop().await;
}
