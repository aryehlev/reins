//! A host connection that reads only when a test asks it to ([`Wire`]), and a store that counts
//! and fails reads on request ([`Probe`]), for the adversarial tests.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use reins_core::store::{
    ArtifactRecord, Commit, EffectRecord, MemoryStore, RunHead, Store, StoreError, StoredRun,
};
use reins_protocol::codec::{self, LineBuffer, Receiver};
use reins_protocol::ident::{EffectId, RunId};
use reins_runtime::{serve, RuntimeError, RuntimeOptions, Settings};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream, ReadHalf, WriteHalf};
use tokio::task::JoinHandle;

use super::{start_params, WAIT};

/// A host connection that reads only when asked to.
pub struct Wire {
    pub writer: Option<WriteHalf<DuplexStream>>,
    reader: ReadHalf<DuplexStream>,
    buffer: LineBuffer,
    pub stash: VecDeque<Value>,
    serving: Option<JoinHandle<Result<(), RuntimeError>>>,
    counter: u64,
}

impl Wire {
    /// A runtime with these options behind a pipe that buffers `capacity` bytes each way.
    pub fn open(options: RuntimeOptions, capacity: usize) -> Wire {
        let (host_side, runtime_side) = tokio::io::duplex(capacity);
        let (runtime_reader, runtime_writer) = tokio::io::split(runtime_side);
        let serving = tokio::spawn(serve(runtime_reader, runtime_writer, options));
        let (reader, writer) = tokio::io::split(host_side);
        Wire {
            writer: Some(writer),
            reader,
            buffer: LineBuffer::new(),
            stash: VecDeque::new(),
            serving: Some(serving),
            counter: 0,
        }
    }

    pub fn with_store(store: &Arc<dyn Store>) -> Wire {
        Wire::open(
            RuntimeOptions::new(Settings::default()).with_store(store.clone()),
            1 << 20,
        )
    }

    pub async fn write(&mut self, bytes: &[u8]) {
        let writer = self.writer.as_mut().expect("the input is open");
        writer.write_all(bytes).await.unwrap();
        writer.flush().await.unwrap();
    }

    pub async fn send(&mut self, message: &Value) {
        self.write(format!("{message}\n").as_bytes()).await;
    }

    /// The next line the runtime wrote, which must be a valid message; `None` at the end.
    pub async fn read_line(&mut self) -> Option<Value> {
        let deadline = Instant::now() + WAIT;
        let mut chunk = vec![0u8; 1 << 16];
        loop {
            if let Some(line) = self.buffer.next_line() {
                let line = line.expect("the runtime writes lines within the limit");
                let frame = codec::decode(&line, Receiver::Host)
                    .unwrap_or_else(|rejection| {
                        panic!(
                            "{}: {}",
                            String::from_utf8_lossy(&line[..line.len().min(300)]),
                            rejection.error
                        )
                    })
                    .expect("no empty lines");
                let definition = frame.definition();
                if let Some(definition) = definition {
                    if frame.class() != codec::MessageClass::Reply {
                        frame.validate(definition).unwrap();
                    }
                }
                // As the codec read it: serde_json alone reads 127 levels, a message 128.
                return Some(frame.into_message());
            }
            let left = deadline.saturating_duration_since(Instant::now());
            let count = tokio::time::timeout(left, self.reader.read(&mut chunk))
                .await
                .expect("a line from the runtime")
                .unwrap();
            if count == 0 {
                assert_eq!(self.buffer.pending(), 0, "the output ends inside a line");
                return None;
            }
            self.buffer.push(&chunk[..count]);
        }
    }

    /// The first message, stashed or new, that satisfies `condition`.
    pub async fn take(&mut self, condition: impl Fn(&Value) -> bool) -> Value {
        if let Some(index) = self.stash.iter().position(&condition) {
            return self.stash.remove(index).unwrap();
        }
        loop {
            let message = self.read_line().await.expect("the output is open");
            if condition(&message) {
                return message;
            }
            self.stash.push_back(message);
        }
    }

    /// The reply to the host's request `id`.
    pub async fn reply(&mut self, id: &str) -> Value {
        self.take(|message| message["id"] == id && message.get("op").is_none())
            .await
    }

    /// The next request of the runtime with this `op`.
    pub async fn runtime_request(&mut self, op: &str) -> Value {
        self.take(|message| message["op"] == op && message.get("id").is_some())
            .await
    }

    pub fn next_id(&mut self) -> String {
        self.counter += 1;
        format!("w{}", self.counter)
    }

    pub async fn request(&mut self, op: &str, params: Value) -> Value {
        let id = self.next_id();
        self.send(&json!({"v": 1, "id": id, "op": op, "params": params}))
            .await;
        self.reply(&id).await
    }

    pub async fn ok(&mut self, op: &str, params: Value) -> Value {
        let reply = self.request(op, params.clone()).await;
        assert!(reply.get("result").is_some(), "{op} {params}: {reply}");
        reply["result"].clone()
    }

    pub async fn err(&mut self, op: &str, params: Value) -> Value {
        let reply = self.request(op, params.clone()).await;
        assert!(reply.get("error").is_some(), "{op} {params}: {reply}");
        reply["error"].clone()
    }

    pub async fn hello(&mut self, capabilities: Value, provides: Value) {
        self.ok(
            "hello",
            json!({
                "protocol": {"min": 1, "max": 1},
                "host": {"name": "adversarial-host", "version": "0.0.1"},
                "capabilities": capabilities,
                "provides": provides,
            }),
        )
        .await;
    }

    /// `hello` with every capability, serving the controller `ctl`.
    pub async fn hello_ctl(&mut self) {
        self.hello(
            every_capability(),
            json!({"controllers": [{"name": "ctl"}]}),
        )
        .await;
    }

    /// Answer a decide request.
    pub async fn decide(&mut self, request: &Value, action: Value) {
        self.send(&json!({"v": 1, "id": request["id"], "state": {}, "action": action}))
            .await;
    }

    /// Start a run of the host controller `ctl` and return its first decide request.
    pub async fn start_ctl(&mut self, run: &str) -> Value {
        self.ok("start", hosted(run, json!({}))).await;
        self.take(|message| message["op"] == "decide" && message["run"] == run)
            .await
    }

    /// Start a run of `ctl` and finish it with `output`.
    pub async fn finished_run(&mut self, run: &str, output: Value) {
        let decide = self.start_ctl(run).await;
        self.decide(&decide, json!({"type": "finish", "output": output}))
            .await;
        let result = self
            .ok("result", json!({"run": run, "wait_ms": 10_000}))
            .await;
        assert_eq!(result["status"], "completed", "{result}");
    }

    /// End the input and wait for the runtime to stop; every message it wrote meanwhile.
    pub async fn close(mut self) -> Vec<Value> {
        if let Some(mut writer) = self.writer.take() {
            writer.shutdown().await.unwrap();
        }
        self.ended().await
    }

    /// Wait for the runtime to stop on its own; every message it wrote meanwhile.
    pub async fn ended(mut self) -> Vec<Value> {
        let mut rest: Vec<Value> = self.stash.drain(..).collect();
        while let Some(message) = self.read_line().await {
            rest.push(message);
        }
        let serving = self.serving.take().unwrap();
        tokio::time::timeout(WAIT, serving)
            .await
            .expect("the runtime stops")
            .unwrap()
            .unwrap();
        rest
    }
}

pub fn every_capability() -> Value {
    json!([
        "model",
        "tool",
        "finish",
        "fail",
        "input",
        "checkpoint",
        "signal",
        "emit",
        "verify",
        "workspaces",
        "budget"
    ])
}

/// A `start` of the host controller `ctl` with `extra` merged into the configuration.
pub fn hosted(run: &str, extra: Value) -> Value {
    let mut config = json!({"version": 1, "controller": {"kind": "host", "name": "ctl"}});
    for (key, value) in extra.as_object().unwrap() {
        config[key] = value.clone();
    }
    start_params(run, json!({"goal": "test"}), config, None)
}

/// A store that counts artifact reads and can be told to fail event reads.
pub struct Probe {
    inner: MemoryStore,
    pub artifact_reads: AtomicUsize,
    pub fail_events: std::sync::atomic::AtomicBool,
}

impl Probe {
    pub fn new() -> Arc<Probe> {
        Arc::new(Probe {
            inner: MemoryStore::new(),
            artifact_reads: AtomicUsize::new(0),
            fail_events: std::sync::atomic::AtomicBool::new(false),
        })
    }
}

#[async_trait]
impl Store for Probe {
    async fn create(&self, commit: Commit) -> Result<u64, StoreError> {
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
        if self.fail_events.load(Ordering::SeqCst) {
            return Err(StoreError::Unavailable(
                "the disk of the test store is gone".into(),
            ));
        }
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
        self.artifact_reads.fetch_add(1, Ordering::SeqCst);
        self.inner.artifact(run, reference).await
    }
    async fn put_artifact(&self, run: &RunId, artifact: ArtifactRecord) -> Result<(), StoreError> {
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
    async fn active_runs(&self) -> Result<Vec<RunId>, StoreError> {
        self.inner.active_runs().await
    }
}

pub fn run_id(run: &str) -> RunId {
    serde_json::from_value(json!(run)).unwrap()
}

/// Wait until `count` stops changing for `quiet`, and return it.
pub async fn settled(count: &AtomicUsize, quiet: Duration) -> usize {
    let deadline = Instant::now() + WAIT;
    let mut last = count.load(Ordering::SeqCst);
    let mut since = Instant::now();
    while Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
        let now = count.load(Ordering::SeqCst);
        if now != last {
            last = now;
            since = Instant::now();
        } else if since.elapsed() >= quiet {
            return now;
        }
    }
    panic!("the count never settled: {last}");
}
