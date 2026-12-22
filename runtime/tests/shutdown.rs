//! What is left when a runtime has stopped: nothing. The host operations at work over HTTP get
//! what is left of the drain time and are then ended, whether or not their clients still wait;
//! no task of the runtime goes on using the store; and a worker process ends with the call or the
//! operation that was starting it.

mod support;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use reins_core::store::{
    ArtifactRecord, Commit, EffectRecord, MemoryStore, RunHead, Store, StoreError, StoredRun,
};
use reins_protocol::ident::{EffectId, RunId};
use reins_runtime::{serve, serve_http_until, RuntimeError, RuntimeOptions, Settings};
use serde_json::{json, Value};
use support::http::*;
use support::wire::run_id;
use support::{start_params, Host, WAIT};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

/// A store with one method whose calls wait while the test holds it, as they would for a slow
/// disk.
struct Gated {
    inner: MemoryStore,
    /// The method whose calls wait.
    held: watch::Sender<Option<&'static str>>,
    /// How many calls have waited so far.
    waited: watch::Sender<usize>,
    /// How often the active runs were listed.
    listings: AtomicUsize,
    /// What the second listing of the active runs waits for, without giving its thread back.
    blocked: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
}

impl Gated {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: MemoryStore::new(),
            held: watch::Sender::new(None),
            waited: watch::Sender::new(0),
            listings: AtomicUsize::new(0),
            blocked: Mutex::new(None),
        })
    }

    /// Let the calls of `method` wait from now on.
    fn hold(&self, method: &'static str) {
        self.held.send_replace(Some(method));
    }

    /// Let every call go on.
    fn open(&self) {
        self.held.send_replace(None);
    }

    async fn pass(&self, method: &'static str) {
        let mut held = self.held.subscribe();
        if *held.borrow_and_update() == Some(method) {
            self.waited.send_modify(|waited| *waited += 1);
            let _ = held.wait_for(|held| *held != Some(method)).await;
        }
    }

    /// Wait until `count` calls have waited.
    async fn waited(&self, count: usize) {
        let mut waited = self.waited.subscribe();
        tokio::time::timeout(WAIT, waited.wait_for(|waited| *waited >= count))
            .await
            .expect("the calls reach the store")
            .unwrap();
    }
}

#[async_trait]
impl Store for Gated {
    async fn create(&self, commit: Commit) -> Result<u64, StoreError> {
        self.pass("create").await;
        self.inner.create(commit).await
    }
    async fn load(&self, run: &RunId) -> Result<Option<StoredRun>, StoreError> {
        self.inner.load(run).await
    }
    async fn head(&self, run: &RunId) -> Result<Option<RunHead>, StoreError> {
        self.inner.head(run).await
    }
    async fn commit(&self, commit: Commit) -> Result<u64, StoreError> {
        self.pass("commit").await;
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
        self.pass("put_artifact").await;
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
        self.pass("release").await;
        self.inner.release(run, owner).await
    }
    async fn runs(&self) -> Result<Vec<RunId>, StoreError> {
        self.inner.runs().await
    }
    async fn active_runs(&self) -> Result<Vec<RunId>, StoreError> {
        if self.listings.fetch_add(1, Ordering::SeqCst) == 1 {
            let blocked = self.blocked.lock().unwrap().take();
            if let Some(blocked) = blocked {
                self.waited.send_modify(|waited| *waited += 1);
                let _ = blocked.recv();
            }
        }
        self.inner.active_runs().await
    }
}

async fn serve_with(store: &Arc<Gated>, http: Value, extra: Value) -> Server {
    let store = store.clone();
    Server::with_options(http, extra, move |options| options.with_store(store)).await
}

/// Post `body` to `target` as a client that leaves once the store holds its operation.
async fn post_and_leave(server: &Server, store: &Gated, target: &str, body: Value) {
    let count = *store.waited.borrow() + 1;
    tokio::select! {
        reply = server.post(target, body) => panic!("answered {}: {:?}", reply.status, reply.json()),
        () = store.waited(count) => {}
    }
}

/// A run whose first decide request is leased: nothing of it changes until it is answered.
async fn leased_run(server: &Server, run: &str) -> Value {
    server.announce(worker_provides()).await;
    let started = server.post("/v1/runs", remote_run(run, true)).await;
    assert_eq!(started.status, 200, "{:?}", started.json());
    server.leased().await
}

/// Nothing of the runtime that stopped uses `store` any more, and it holds `runs` when its calls
/// go on.
async fn assert_unused(store: &Arc<Gated>, runs: &[&str]) {
    // The engine aborts the tasks of its runs without waiting for the step each is in.
    let begun = Instant::now();
    while Arc::strong_count(store) > 1 && begun.elapsed() < Duration::from_secs(5) {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let used = Arc::strong_count(store) - 1;
    store.open();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let stored: Vec<String> = store
        .runs()
        .await
        .unwrap()
        .iter()
        .map(|run| run.as_str().to_owned())
        .collect();
    assert_eq!(stored, runs, "the runs after the runtime stopped");
    assert_eq!(used, 0, "the runtime that stopped still uses the store");
}

/// A cancel holds its run while it is at work, which the engine's shutdown waits for.
#[tokio::test(flavor = "multi_thread")]
async fn an_operation_that_hangs_does_not_hold_up_the_shutdown() {
    let store = Gated::new();
    let server = serve_with(&store, json!({}), json!({})).await;
    leased_run(&server, "r1").await;
    store.hold("commit");
    post_and_leave(&server, &store, "/v1/runs/r1/cancel", json!({})).await;
    server.stop().await;
    assert_unused(&store, &["r1"]).await;
}

/// The connections and the operations share one drain time (5 s): the operation of a client that
/// waits until it is over gets no second one.
#[tokio::test(flavor = "multi_thread")]
async fn an_operation_whose_client_waits_ends_with_its_connection() {
    let store = Gated::new();
    let server = serve_with(&store, json!({}), json!({})).await;
    leased_run(&server, "r1").await;
    store.hold("commit");
    let (address, auth) = (server.address, server.host_auth());
    let client = tokio::spawn(async move {
        let headers = [("Authorization", auth.as_str())];
        send(address, "POST", "/v1/runs/r1/cancel", &headers, None).await
    });
    store.waited(1).await;
    let begun = Instant::now();
    server.stop().await;
    let took = begun.elapsed();
    assert!(took < Duration::from_secs(9), "the shutdown took {took:?}");
    assert_eq!(client.await.unwrap().status, 0, "closed without an answer");
    assert_unused(&store, &["r1"]).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_shutdown_lets_an_operation_finish_whose_client_left() {
    let store = Gated::new();
    let server = serve_with(&store, json!({}), json!({})).await;
    server.announce(worker_provides()).await;
    store.hold("create");
    post_and_leave(&server, &store, "/v1/runs", remote_run("r1", true)).await;
    let stop = server.stop();
    tokio::pin!(stop);
    let early = tokio::time::timeout(Duration::from_millis(500), &mut stop).await;
    assert!(early.is_err(), "the runtime stopped with a start at work");
    store.open();
    stop.await;
    assert_unused(&store, &["r1"]).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn no_run_is_created_after_the_runtime_stopped() {
    let store = Gated::new();
    let server = serve_with(&store, json!({}), json!({})).await;
    server.announce(worker_provides()).await;
    store.hold("create");
    post_and_leave(&server, &store, "/v1/runs", remote_run("r1", true)).await;
    server.stop().await;
    assert_unused(&store, &[]).await;
}

/// `http.limits.requests_in_flight` bounds the operations at work: a client that leaves does not
/// make room for another while its operation goes on.
#[tokio::test(flavor = "multi_thread")]
async fn an_operation_whose_client_left_is_still_in_flight() {
    let store = Gated::new();
    let limits = json!({"limits": {"requests_in_flight": 2}});
    let server = serve_with(&store, limits, json!({})).await;
    server.announce(worker_provides()).await;
    store.hold("create");
    for run in ["r1", "r2"] {
        post_and_leave(&server, &store, "/v1/runs", remote_run(run, true)).await;
    }
    for _ in 0..20 {
        let refused = tokio::time::timeout(
            Duration::from_secs(1),
            server.post("/v1/runs", remote_run("r3", true)),
        )
        .await
        .expect("a third operation is at work, the limit is 2");
        assert_eq!(refused.data()["reason"], "too_many_requests");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // The places are free again once the operations ended.
    store.open();
    let begun = Instant::now();
    while server.post("/v1/runs", remote_run("r3", true)).await.status != 200 {
        assert!(begun.elapsed() < WAIT, "no place is free");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    server.stop().await;
    assert_unused(&store, &["r1", "r2", "r3"]).await;
}

/// Lease the call of `ci.deploy`, which is not idempotent, of the new run `run` to a worker with
/// durable leases.
async fn leased_deploy(server: &Server, run: &str) -> Value {
    let announced = server
        .worker_post(
            &format!("/v1/workers/{WORKER}/hello"),
            Some(json!({
                "protocol": {"min": 1, "max": 1},
                "worker": {"name": "test-worker", "version": "0.0.0"},
                "capabilities": ["model", "tool", "finish", "fail", "durable_leases"],
                "provides": worker_provides(),
            })),
        )
        .await;
    assert_eq!(announced.status, 200, "{:?}", announced.json());
    let started = server.post("/v1/runs", remote_run(run, false)).await;
    assert_eq!(started.status, 200, "{:?}", started.json());
    decide_deploy(server).await;
    server.leased().await
}

/// Lease a decide request and answer it with the call of `ci.deploy`.
async fn decide_deploy(server: &Server) {
    let decide = server.leased().await;
    let action = json!({"type": "tool", "name": "ci.deploy", "args": {}});
    let reply = server
        .on_lease(
            decide["lease"].as_str().unwrap(),
            "reply",
            Some(decision(&decide["request"], action)),
        )
        .await;
    assert_eq!(reply.status, 200, "{:?}", reply.json());
}

/// A lease is watched until it may be forgotten, a minute with the default `http.lease_ms`: not
/// beyond the runtime, neither one it granted nor one it restored.
#[tokio::test(flavor = "multi_thread")]
async fn the_leases_of_a_runtime_that_stopped_are_no_longer_watched() {
    let store = Gated::new();
    let server = serve_with(&store, json!({}), json!({})).await;
    let call = leased_deploy(&server, "r1").await;
    server.stop().await;
    assert_unused(&store, &["r1"]).await;

    let server = serve_with(&store, json!({}), json!({})).await;
    let lease = call["lease"].as_str().unwrap();
    let renewed = server.on_lease(lease, "renew", None).await;
    assert_eq!(renewed.status, 200, "{:?}", renewed.json());
    server.stop().await;
    assert_unused(&store, &["r1"]).await;
}

/// A request that was taken for a worker is leased although the worker left, but not after the
/// runtime stopped: the mark of a lease nobody holds would be read by the next runtime.
#[tokio::test(flavor = "multi_thread")]
async fn no_lease_is_marked_after_the_runtime_stopped() {
    let store = Gated::new();
    let server = serve_with(&store, json!({}), json!({})).await;
    server.announce(worker_provides()).await;
    let started = server.post("/v1/runs", remote_run("r1", false)).await;
    assert_eq!(started.status, 200, "{:?}", started.json());
    decide_deploy(&server).await;
    store.hold("put_artifact");
    tokio::select! {
        call = server.leased() => panic!("leased {call}"),
        () = store.waited(1) => {}
    }
    server.stop().await;
    assert_unused(&store, &["r1"]).await;
    let call = store
        .events(&run_id("r1"), 0, 100)
        .await
        .unwrap()
        .into_iter()
        .find_map(|event| event["call"].as_str().map(str::to_owned))
        .expect("the call has an event");
    let mark = store
        .artifact(&run_id("r1"), &format!("x-lease/{call}"))
        .await
        .unwrap();
    assert_eq!(mark, None);
}

/// The recovery at the start may be in the middle of a step when the runtime is stopped: the
/// step ends before the runtime returns.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_recovery_ends_with_the_runtime() {
    let store = Gated::new();
    let (unblock, blocked) = std::sync::mpsc::channel();
    *store.blocked.lock().unwrap() = Some(blocked);
    let server = serve_with(&store, json!({}), json!({"recover": true})).await;
    store.waited(1).await;
    let stop = server.stop();
    tokio::pin!(stop);
    let early = tokio::time::timeout(Duration::from_millis(500), &mut stop).await;
    drop(unblock);
    assert!(early.is_err(), "the runtime stopped while it recovers runs");
    stop.await;
    assert_unused(&store, &[]).await;
}

/// What a runtime started before it found that it cannot serve, the retention sweeper and the
/// watch over a restored lease, ends with it.
#[tokio::test(flavor = "multi_thread")]
async fn a_runtime_that_cannot_listen_leaves_nothing_behind() {
    let store = Gated::new();
    let server = serve_with(&store, json!({}), json!({})).await;
    leased_deploy(&server, "r1").await;
    server.stop().await;

    let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let dir = tempfile::tempdir().unwrap();
    let settings = settings_json(
        dir.path(),
        &fake_token("host"),
        &fake_token("worker"),
        json!({"listen": taken.local_addr().unwrap()}),
        json!({"retention": {"runs_after_ms": 60_000}}),
    );
    let settings = Settings::from_json(&settings.to_string()).unwrap();
    let options = RuntimeOptions::new(settings).with_store(store.clone());
    let outcome = serve_http_until(options, std::future::pending::<()>()).await;
    assert!(
        matches!(outcome, Err(RuntimeError::Setup(_))),
        "{outcome:?}"
    );
    assert_unused(&store, &["r1"]).await;
}

/// Where the processes of a test worker report: each connects before it answers `hello`, which
/// it does once it got a byte, and keeps its connection for as long as it lives.
struct Gate {
    listener: TcpListener,
    /// The entry of the worker in `workers`.
    worker: Value,
}

impl Gate {
    async fn new(dir: &tempfile::TempDir) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let script =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/workers/tool_worker.py");
        let worker = json!({
            "command": ["python3", "-I", script],
            "env": {
                "WORKER_LOG": dir.path().join("worker.log"),
                "WORKER_GATE": port.to_string(),
                "WORKER_CAPABILITIES": "tool,artifacts",
            },
        });
        Self { listener, worker }
    }

    /// The next process of the worker, which waits to answer `hello`.
    async fn process(&self) -> TcpStream {
        tokio::time::timeout(WAIT, self.listener.accept())
            .await
            .expect("the worker starts")
            .unwrap()
            .0
    }
}

/// Wait until the process at the other end of `process` is gone.
async fn ended(mut process: TcpStream) {
    let mut byte = [0u8; 1];
    let read = tokio::time::timeout(WAIT, process.read(&mut byte))
        .await
        .expect("the worker process still runs");
    // Windows resets the connection of a process that was killed.
    assert!(matches!(read, Ok(0) | Err(_)), "{read:?}");
}

/// A run of the host controller `driver` with these workers and the tools `tools` of one of
/// them.
fn driven(run: &str, workers: Value, tools: &[&str]) -> Value {
    let config = json!({
        "version": 1,
        "controller": {"kind": "host", "name": "driver"},
        "workers": workers,
        "tools": tools,
        "policy": {"default": "allow"},
    });
    start_params(run, json!({}), config, None)
}

/// Send the `start` of `params`; the reply, which the runtime writes once the workers answered.
fn start_in_background(host: &Arc<Host>, params: Value) -> tokio::task::JoinHandle<Value> {
    let host = host.clone();
    tokio::spawn(async move { host.request("start", params).await })
}

/// The connection ends while a start waits for the handshake of its second worker: both workers
/// end with it, the one that is ready and the one that is not.
#[tokio::test]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn the_workers_of_an_unfinished_start_end_with_the_connection() {
    let dir = tempfile::tempdir().unwrap();
    let (first, second) = (Gate::new(&dir).await, Gate::new(&dir).await);
    let host = Host::start();
    host.hello(json!({"controllers": [{"name": "driver"}]}))
        .await;
    let workers = json!({"a": first.worker, "b": second.worker});
    let start = start_in_background(&host, driven("r1", workers, &[]));
    let mut ready = first.process().await;
    ready.write_all(b"\n").await.unwrap();
    let waiting = second.process().await;
    host.close().await;
    ended(waiting).await;
    ended(ready).await;
    start.abort();
}

/// A run is cancelled while its worker, which had exited, is being restarted for a call: the new
/// process ends with the call.
#[tokio::test]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn a_worker_that_is_restarted_for_a_call_ends_with_the_call() {
    let dir = tempfile::tempdir().unwrap();
    let gate = Gate::new(&dir).await;
    let host = Host::start();
    host.hello(json!({"controllers": [{"name": "driver"}]}))
        .await;
    let start = start_in_background(&host, driven("r1", json!({"tw": gate.worker}), &["die"]));
    let mut first = gate.process().await;
    first.write_all(b"\n").await.unwrap();
    let decide = host.next_request().await;
    assert!(start.await.unwrap().get("result").is_some());
    host.decide(
        &decide,
        json!({}),
        json!({"type": "tool", "name": "die", "args": {}}),
    )
    .await;
    ended(first).await;
    let restarted = gate.process().await;
    host.ok("cancel", json!({"run": "r1"})).await;
    assert_eq!(host.settle("r1").await["status"], "cancelled");
    ended(restarted).await;
    host.close().await;
    host.assert_clean();
}

/// A worker's `put_artifact` is at work when the runtime stops: nothing is stored afterwards.
#[tokio::test]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn no_artifact_of_a_worker_is_stored_after_the_runtime_stopped() {
    let dir = tempfile::tempdir().unwrap();
    let gate = Gate::new(&dir).await;
    let store = Gated::new();
    let host = Host::with(RuntimeOptions::new(Settings::default()).with_store(store.clone()));
    host.hello(json!({"controllers": [{"name": "driver"}]}))
        .await;
    let start = start_in_background(&host, driven("r1", json!({"tw": gate.worker}), &["save"]));
    let mut process = gate.process().await;
    process.write_all(b"\n").await.unwrap();
    let decide = host.next_request().await;
    assert!(start.await.unwrap().get("result").is_some());
    store.hold("put_artifact");
    host.decide(
        &decide,
        json!({}),
        json!({"type": "tool", "name": "save", "args": {"content": "late"}}),
    )
    .await;
    store.waited(1).await;
    host.close().await;
    ended(process).await;
    assert_unused(&store, &["r1"]).await;
}

/// A program may drop the future that serves instead of completing its `shutdown`.
#[tokio::test(flavor = "multi_thread")]
async fn a_runtime_that_is_dropped_leaves_nothing_behind_over_http() {
    let store = Gated::new();
    let extra = json!({"recover": true, "retention": {"runs_after_ms": 60_000}});
    let server = serve_with(&store, json!({}), extra).await;
    leased_run(&server, "r1").await;
    server.abandon().await;
    assert_unused(&store, &["r1"]).await;
}

#[tokio::test]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn a_runtime_that_is_dropped_leaves_nothing_behind_on_a_pipe() {
    let dir = tempfile::tempdir().unwrap();
    let gate = Gate::new(&dir).await;
    let store = Gated::new();
    let host = Host::with(RuntimeOptions::new(Settings::default()).with_store(store.clone()));
    host.hello(json!({"controllers": [{"name": "driver"}]}))
        .await;
    let start = start_in_background(&host, driven("r1", json!({"tw": gate.worker}), &["pid"]));
    let mut process = gate.process().await;
    process.write_all(b"\n").await.unwrap();
    assert!(start.await.unwrap().get("result").is_some());
    host.ok("subscribe", json!({"run": "r1", "after": 0})).await;
    host.abandon().await;
    ended(process).await;
    assert_unused(&store, &["r1"]).await;
}

/// A host that reads nothing: a write never ends. It counts as long as the runtime holds it.
struct Stuck(#[allow(dead_code)] Arc<()>);

impl tokio::io::AsyncWrite for Stuck {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
        _: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        std::task::Poll::Pending
    }
    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Pending
    }
    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Pending
    }
}

/// What a host that does not read is owed is dropped after 5 s, and its stream with it.
#[tokio::test]
async fn the_output_of_a_host_that_does_not_read_is_closed() {
    let held = Arc::new(());
    let hello = json!({"v": 1, "id": "h1", "op": "hello", "params": {}});
    let input = std::io::Cursor::new(format!("{hello}\n").into_bytes());
    let options = RuntimeOptions::new(Settings::default());
    tokio::time::timeout(WAIT, serve(input, Stuck(held.clone()), options))
        .await
        .expect("the runtime stops")
        .unwrap();
    assert_eq!(Arc::strong_count(&held), 1, "the output is still open");
}

/// A store that does not take a lease back keeps the runtime up for a bounded time only: the lease
/// runs out by itself.
#[tokio::test]
async fn a_store_that_takes_no_lease_back_does_not_keep_the_runtime_up() {
    let store = Gated::new();
    let server = serve_with(&store, json!({}), json!({})).await;
    leased_run(&server, "r1").await;
    store.hold("release");
    tokio::time::timeout(WAIT, server.stop())
        .await
        .expect("the runtime stops");
    store.waited(1).await;
    assert_unused(&store, &["r1"]).await;
}
