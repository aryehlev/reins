//! Run-scoped HTTP principals (protocol section 11.2, revision 1.4): a principal whose settings
//! say `"runs": "own"` finds every run it did not start missing, on every route that names a
//! run; `remote_workers` limits the remote workers its runs may name; and the marks that record
//! who started a run over HTTP are created in the commit that creates the run.

mod support;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use reins_core::store::{
    ArtifactRecord, Commit, EffectRecord, MemoryStore, RunHead, Store, StoreError, StoredRun,
};
use reins_protocol::ident::{EffectId, RunId};
use serde_json::{json, Value};
use support::http::*;

/// Token files of the extra principals of these tests, in a directory of their own.
struct Tenants {
    dir: tempfile::TempDir,
    tokens: Vec<(String, String)>,
}

impl Tenants {
    fn new(names: &[&str]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let mut tokens = Vec::new();
        for name in names {
            let token = fake_token(name);
            std::fs::write(dir.path().join(format!("{name}.token")), &token).unwrap();
            tokens.push(((*name).to_owned(), token));
        }
        Self { dir, tokens }
    }

    /// The setting of the principal `name`: a host with a token file, and `extra`.
    fn principal(&self, name: &str, extra: Value) -> Value {
        let mut principal = json!({
            "tokens": [{"file": self.dir.path().join(format!("{name}.token"))}],
            "host": true
        });
        for (key, value) in extra.as_object().cloned().unwrap_or_default() {
            principal[key] = value;
        }
        principal
    }

    fn auth(&self, name: &str) -> String {
        let token = &self
            .tokens
            .iter()
            .find(|(known, _)| known == name)
            .expect("a principal of the test")
            .1;
        format!("Bearer {token}")
    }
}

/// A request with the `Authorization` header `auth`.
async fn call(
    server: &Server,
    auth: &str,
    method: &str,
    target: &str,
    body: Option<Value>,
) -> Reply {
    let body = body.map(|body| body.to_string());
    let mut headers = vec![("Authorization", auth)];
    if body.is_some() {
        headers.push(("Content-Type", "application/json"));
    }
    let reply = send(
        server.address,
        method,
        target,
        &headers,
        body.as_deref().map(str::as_bytes),
    )
    .await;
    reply.assert_protocol();
    reply
}

/// Every route that names a run, for `run` and the approval request `request`: the method, the
/// target, the body, and whether it opens an event stream.
fn routes(run: &str, request: &str) -> Vec<(&'static str, String, Option<Value>, bool)> {
    vec![
        ("GET", format!("/v1/runs/{run}/events?after=0"), None, false),
        ("GET", format!("/v1/runs/{run}/events?after=0"), None, true),
        ("GET", format!("/v1/runs/{run}/result"), None, false),
        (
            "GET",
            format!("/v1/runs/{run}/artifacts/x-owner"),
            None,
            false,
        ),
        (
            "POST",
            format!("/v1/runs/{run}/signal"),
            Some(json!({"input": {"note": "hello"}})),
            false,
        ),
        (
            "POST",
            format!("/v1/runs/{run}/requests/{request}/resolve"),
            Some(json!({"response": {"decision": "allow"}})),
            false,
        ),
        (
            "POST",
            format!("/v1/runs/{run}/cancel"),
            Some(json!({"reason": "not yours"})),
            false,
        ),
        (
            "POST",
            format!("/v1/runs/{run}/resume"),
            Some(json!({})),
            false,
        ),
    ]
}

/// One route of [`routes`] as `auth`.
async fn route(
    server: &Server,
    auth: &str,
    (method, target, body, stream): &(&'static str, String, Option<Value>, bool),
) -> Reply {
    if *stream {
        let headers = [("Authorization", auth), ("Accept", "text/event-stream")];
        let reply = send(server.address, method, target, &headers, None).await;
        reply.assert_protocol();
        reply
    } else {
        call(server, auth, method, target, body.clone()).await
    }
}

/// Start the remote run `run` as `auth`, lease its first decision and call `ci.run`, which the
/// policy defers to an approval; returns the approval request.
async fn run_with_approval(server: &Server, auth: &str, run: &str) -> String {
    let started = call(
        server,
        auth,
        "POST",
        "/v1/runs",
        Some(remote_run(run, true)),
    )
    .await;
    assert_eq!(started.status, 200, "{:?}", started.json());
    let lease = server.leased().await;
    let request = &lease["request"];
    assert_eq!(request["op"], "decide", "{lease}");
    let reply = server
        .on_lease(
            lease["lease"].as_str().unwrap(),
            "reply",
            Some(decision(
                request,
                json!({"type": "tool", "name": "ci.run", "args": {"suite": "unit"}}),
            )),
        )
        .await;
    assert_eq!(reply.status, 200, "{:?}", reply.json());
    let approval = server.wait_event(run, "approval.requested").await;
    approval["id"].as_str().unwrap().to_owned()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_principal_limited_to_its_own_runs_finds_every_other_run_missing() {
    let tenants = Tenants::new(&["alice", "bob"]);
    let http = json!({"principals": {
        "alice": tenants.principal("alice", json!({"runs": "own"})),
        "bob": tenants.principal("bob", json!({"runs": "own", "act_for_others": true}))
    }});
    let server = Server::with(http, json!({})).await;
    server.announce(worker_provides()).await;
    let alice = tenants.auth("alice");
    let bob = tenants.auth("bob");
    let request = run_with_approval(&server, &alice, "a1").await;

    // Every route that names Alice's run answers Bob exactly as for a run that does not exist.
    for (known, unknown) in routes("a1", &request)
        .iter()
        .zip(routes("a9", &request).iter())
    {
        let theirs = route(&server, &bob, known).await;
        let missing = route(&server, &bob, unknown).await;
        assert_eq!(
            theirs.status,
            404,
            "{} {}: {:?}",
            known.0,
            known.1,
            theirs.json()
        );
        assert_eq!(theirs.code(), "not_found", "{}", known.1);
        assert_eq!(theirs.data(), json!({"run": "a1"}), "{}", known.1);
        assert_eq!(missing.status, 404, "{}", unknown.1);
        let expected = String::from_utf8(missing.body.clone())
            .unwrap()
            .replace("a9", "a1");
        assert_eq!(
            String::from_utf8(theirs.body.clone()).unwrap(),
            expected,
            "{}",
            known.1
        );
    }
    // Bob neither cancelled nor resolved anything: the run still waits for its approval.
    let result = server.settle("a1").await;
    assert_eq!(result["status"], "awaiting_approval", "{result}");
    // A start with Alice's run ID reveals that the ID is taken, and changes nothing.
    let taken = call(
        &server,
        &bob,
        "POST",
        "/v1/runs",
        Some(remote_run("a1", false)),
    )
    .await;
    assert_eq!((taken.status, taken.code()), (409, "conflict".into()));
    assert_eq!(taken.data()["reason"], "run_exists");
    assert_eq!(server.settle("a1").await, result);

    // Alice reaches her run on every route; so does the principal that may name every run.
    let owner = call(
        &server,
        &alice,
        "GET",
        "/v1/runs/a1/artifacts/x-owner",
        None,
    )
    .await;
    assert_eq!(owner.status, 200, "{:?}", owner.json());
    assert_eq!(owner.json()["encoding"], "utf8", "{:?}", owner.json());
    let content: Value = serde_json::from_str(owner.json()["content"].as_str().unwrap()).unwrap();
    assert_eq!(content, json!({"principal": "alice"}));
    for host in [alice.as_str(), server.host_auth().as_str()] {
        for known in routes("a1", &request).iter().take(4) {
            if known.3 {
                let headers = [("Authorization", host)];
                let events = stream(server.address, &known.1, &headers).await;
                assert_eq!(events.status, 200, "{}", known.1);
                continue;
            }
            let reply = route(&server, host, known).await;
            assert_eq!(
                reply.status, 200,
                "{} {}: {:?}",
                known.0, known.1, reply.body
            );
        }
    }
    let signal = call(
        &server,
        &alice,
        "POST",
        "/v1/runs/a1/signal",
        Some(json!({"input": {"note": "mine"}})),
    )
    .await;
    assert_eq!(signal.status, 200, "{:?}", signal.json());
    let resolved = call(
        &server,
        &alice,
        "POST",
        &format!("/v1/runs/a1/requests/{request}/resolve"),
        Some(json!({"response": {"decision": "deny"}})),
    )
    .await;
    assert_eq!(resolved.status, 200, "{:?}", resolved.json());

    // Bob's own run is his, and missing for Alice.
    let started = call(
        &server,
        &bob,
        "POST",
        "/v1/runs",
        Some(remote_run("b1", false)),
    )
    .await;
    assert_eq!(started.status, 200, "{:?}", started.json());
    let mine = call(&server, &bob, "GET", "/v1/runs/b1/result", None).await;
    assert_eq!(mine.status, 200, "{:?}", mine.json());
    let theirs = call(&server, &alice, "GET", "/v1/runs/b1/result", None).await;
    assert_eq!(theirs.status, 404, "{:?}", theirs.json());
    let cancelled = call(
        &server,
        &alice,
        "POST",
        "/v1/runs/a1/cancel",
        Some(json!({"reason": "done"})),
    )
    .await;
    assert_eq!(cancelled.status, 200, "{:?}", cancelled.json());
    server.stop().await;
}

/// `act_for_others` governs the identity of a `resolve`, not which runs a principal may name:
/// a run it may not name is missing before the identity is looked at, with or without it.
#[tokio::test(flavor = "multi_thread")]
async fn a_principal_that_acts_for_others_cannot_resolve_a_run_it_may_not_name() {
    let tenants = Tenants::new(&["alice", "mallory", "trent"]);
    let http = json!({"principals": {
        "alice": tenants.principal("alice", json!({"runs": "own"})),
        "mallory": tenants.principal("mallory", json!({"runs": "own", "act_for_others": true})),
        "trent": tenants.principal("trent", json!({"runs": "own"}))
    }});
    let server = Server::with(http, json!({})).await;
    server.announce(worker_provides()).await;
    let request = run_with_approval(&server, &tenants.auth("alice"), "a2").await;
    for identity in [json!("alice"), json!("mallory"), Value::Null] {
        let mut response = json!({"decision": "allow"});
        if !identity.is_null() {
            response["identity"] = identity.clone();
        }
        let reply = call(
            &server,
            &tenants.auth("mallory"),
            "POST",
            &format!("/v1/runs/a2/requests/{request}/resolve"),
            Some(json!({"response": response})),
        )
        .await;
        assert_eq!(reply.status, 404, "{identity}: {:?}", reply.json());
        assert_eq!(reply.data(), json!({"run": "a2"}));
    }
    // Without act_for_others, another identity on a run it may not name is still a missing
    // run, not a refused identity.
    let reply = call(
        &server,
        &tenants.auth("trent"),
        "POST",
        &format!("/v1/runs/a2/requests/{request}/resolve"),
        Some(json!({"response": {"decision": "allow", "identity": "alice"}})),
    )
    .await;
    assert_eq!(reply.status, 404, "{:?}", reply.json());
    assert_eq!(reply.data(), json!({"run": "a2"}));
    assert_eq!(server.settle("a2").await["status"], "awaiting_approval");
    server.stop().await;
}

/// A store that records the artifacts of every create commit and counts the artifacts stored
/// outside a commit; with `strip`, it drops the owner mark of every create commit, as a store
/// written before revision 1.4 holds runs without one.
struct Recording {
    inner: MemoryStore,
    strip: bool,
    created: Mutex<Vec<(String, Vec<ArtifactRecord>)>>,
    put: Mutex<Vec<String>>,
}

impl Recording {
    fn new(strip: bool) -> Arc<Self> {
        Arc::new(Self {
            inner: MemoryStore::new(),
            strip,
            created: Mutex::new(Vec::new()),
            put: Mutex::new(Vec::new()),
        })
    }
}

#[async_trait]
impl Store for Recording {
    async fn create(&self, mut commit: Commit) -> Result<u64, StoreError> {
        if self.strip {
            commit
                .artifacts
                .retain(|artifact| artifact.descriptor.reference.as_str() != "x-owner");
        }
        self.created
            .lock()
            .unwrap()
            .push((commit.run.as_str().to_owned(), commit.artifacts.clone()));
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
        self.put
            .lock()
            .unwrap()
            .push(artifact.descriptor.reference.as_str().to_owned());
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

/// The origin, the owner and the announcement of the remote worker are stored in the commit
/// that creates the run: no write of its own can be lost between them and the run.
#[tokio::test(flavor = "multi_thread")]
async fn marks_are_created_with_the_run() {
    let store = Recording::new(false);
    let shared: Arc<dyn Store> = store.clone();
    let server = Server::with_options(json!({}), json!({}), move |options| {
        options.with_store(shared)
    })
    .await;
    server.announce(worker_provides()).await;
    let started = server.post("/v1/runs", remote_run("m1", false)).await;
    assert_eq!(started.status, 200, "{:?}", started.json());
    // The run waits for its remote controller: nothing else stores an artifact meanwhile.
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(*store.put.lock().unwrap(), Vec::<String>::new());
    let created = store.created.lock().unwrap().clone();
    assert_eq!(created.len(), 1, "one create commit");
    let (run, marks) = &created[0];
    assert_eq!(run, "m1");
    let mut references: Vec<&str> = marks
        .iter()
        .map(|mark| mark.descriptor.reference.as_str())
        .collect();
    references.sort_unstable();
    assert_eq!(
        references,
        ["x-origin", "x-owner", "x-remote-worker/ci-runner"]
    );
    let owner = marks
        .iter()
        .find(|mark| mark.descriptor.reference.as_str() == "x-owner")
        .unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&owner.content).unwrap(),
        json!({"principal": "host"})
    );
    server.stop().await;
}

/// A run without an owner mark (started on a pipe, or before revision 1.4) does not exist for a
/// principal limited to its own runs, and exists for one that may name every run.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_from_before_owner_marks_is_invisible_to_restricted_principals() {
    let tenants = Tenants::new(&["alice"]);
    let store = Recording::new(true);
    let shared: Arc<dyn Store> = store.clone();
    let http = json!({"principals": {"alice": tenants.principal("alice", json!({"runs": "own"}))}});
    let server =
        Server::with_options(http, json!({}), move |options| options.with_store(shared)).await;
    server.announce(worker_provides()).await;
    // Alice starts it, but the store keeps no owner, as for a run of revision 1.3.
    let alice = tenants.auth("alice");
    let started = call(
        &server,
        &alice,
        "POST",
        "/v1/runs",
        Some(remote_run("old", false)),
    )
    .await;
    assert_eq!(started.status, 200, "{:?}", started.json());
    for target in [
        "/v1/runs/old/result",
        "/v1/runs/old/events?after=0",
        "/v1/runs/old/artifacts/x-origin",
    ] {
        let reply = call(&server, &alice, "GET", target, None).await;
        assert_eq!(reply.status, 404, "{target}: {:?}", reply.json());
        assert_eq!(reply.data(), json!({"run": "old"}));
        let host = server.get(target).await;
        assert_eq!(host.status, 200, "{target}: {:?}", host.json());
    }
    server.stop().await;
}

/// `remote_workers` lists the remote workers the runs of a principal may name: a start that
/// names another is denied by the settings (the shape of section 8.3), before any run exists.
#[tokio::test(flavor = "multi_thread")]
async fn remote_workers_outside_the_list_are_denied_by_settings() {
    let tenants = Tenants::new(&["alice", "carol"]);
    let http = json!({"principals": {
        "alice": tenants.principal("alice", json!({"remote_workers": [WORKER]})),
        "carol": tenants.principal("carol", json!({"remote_workers": ["gpu-box"]}))
    }});
    let server = Server::with(http, json!({})).await;
    server.announce(worker_provides()).await;
    let denied = call(
        &server,
        &tenants.auth("carol"),
        "POST",
        "/v1/runs",
        Some(remote_run("c1", false)),
    )
    .await;
    assert_eq!(denied.code(), "denied", "{:?}", denied.json());
    assert_eq!(
        denied.data(),
        json!({
            "source": "settings",
            "reason": "remote_worker_not_allowed",
            "path": format!("/config/workers/{WORKER}")
        })
    );
    let missing = server.get("/v1/runs/c1/result").await;
    assert_eq!(missing.status, 404, "no run was created");
    let allowed = call(
        &server,
        &tenants.auth("alice"),
        "POST",
        "/v1/runs",
        Some(remote_run("a3", false)),
    )
    .await;
    assert_eq!(allowed.status, 200, "{:?}", allowed.json());
    // Absent, the list allows any remote worker (the default host principal).
    let any = server.post("/v1/runs", remote_run("h1", false)).await;
    assert_eq!(any.status, 200, "{:?}", any.json());
    server.stop().await;
}
