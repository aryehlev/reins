//! A test host: drives `reins_runtime::serve` over in-memory pipes, validates every line the
//! runtime writes against the embedded schemas, and answers the requests the runtime sends to
//! a host that serves extensions.

#![allow(dead_code)]

pub mod http;
pub mod mcp_http;
pub mod wire;

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use reins_protocol::codec::{self, LineBuffer, MessageClass, Receiver};
use reins_protocol::schema::Definition;
use reins_runtime::{serve, RuntimeError, RuntimeOptions, Settings};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream, WriteHalf};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

/// How long a test waits for anything before it fails.
pub const WAIT: Duration = Duration::from_secs(20);

pub const TASK: &str = "Return an empty string if the input is empty.";
pub const SHOUT: &str = "def shout(text):\n    return text.upper() + \"!\"\n";
pub const FIRST_PATCH: &str = "--- a/shout.py\n+++ b/shout.py\n@@ -1,2 +1,4 @@\n def shout(text):\n+    if not text:\n+        return \"!\"\n     return text.upper() + \"!\"\n";
pub const SECOND_PATCH: &str = "--- a/shout.py\n+++ b/shout.py\n@@ -1,2 +1,4 @@\n def shout(text):\n+    if not text:\n+        return \"\"\n     return text.upper() + \"!\"\n";

type Pending = Arc<Mutex<HashMap<String, (String, oneshot::Sender<Value>)>>>;

/// One host connection to an in-process runtime.
pub struct Host {
    writer: tokio::sync::Mutex<Option<WriteHalf<DuplexStream>>>,
    pending: Pending,
    requests: tokio::sync::Mutex<mpsc::UnboundedReceiver<Value>>,
    notifications: tokio::sync::Mutex<mpsc::UnboundedReceiver<Value>>,
    /// Every line the runtime wrote, in order.
    pub lines: Arc<Mutex<Vec<Value>>>,
    problems: Arc<Mutex<Vec<String>>>,
    counter: AtomicU64,
    serving: Mutex<Option<JoinHandle<Result<(), RuntimeError>>>>,
    reading: Mutex<Option<JoinHandle<()>>>,
}

impl Host {
    /// A runtime with default settings.
    pub fn start() -> Arc<Host> {
        Self::with(RuntimeOptions::new(Settings::default()))
    }

    /// A runtime with these options.
    pub fn with(options: RuntimeOptions) -> Arc<Host> {
        let (host_side, runtime_side) = tokio::io::duplex(1 << 20);
        let (runtime_reader, runtime_writer) = tokio::io::split(runtime_side);
        let serving = tokio::spawn(serve(runtime_reader, runtime_writer, options));
        let (mut host_reader, host_writer) = tokio::io::split(host_side);
        let pending: Pending = Arc::default();
        let (request_sender, requests) = mpsc::unbounded_channel();
        let (notification_sender, notifications) = mpsc::unbounded_channel();
        let lines: Arc<Mutex<Vec<Value>>> = Arc::default();
        let problems: Arc<Mutex<Vec<String>>> = Arc::default();
        let reading = tokio::spawn({
            let pending = pending.clone();
            let lines = lines.clone();
            let problems = problems.clone();
            async move {
                let mut buffer = LineBuffer::new();
                let mut chunk = vec![0u8; 1 << 16];
                loop {
                    let count = match host_reader.read(&mut chunk).await {
                        Ok(0) | Err(_) => break,
                        Ok(count) => count,
                    };
                    buffer.push(&chunk[..count]);
                    while let Some(line) = buffer.next_line() {
                        let line = line.expect("the runtime writes well-formed lines");
                        let message: Value = serde_json::from_slice(&line).unwrap();
                        lines.lock().unwrap().push(message.clone());
                        let problem = |text: String| problems.lock().unwrap().push(text);
                        let frame = match codec::decode(&line, Receiver::Host) {
                            Ok(Some(frame)) => frame,
                            Ok(None) => {
                                problem("an empty line".into());
                                continue;
                            }
                            Err(rejection) => {
                                problem(format!("{message}: {}", rejection.error));
                                continue;
                            }
                        };
                        match frame.class() {
                            MessageClass::Request => {
                                if let Err(rejection) = frame.validate(frame.definition().unwrap())
                                {
                                    problem(format!("{message}: {}", rejection.error));
                                }
                                let _ = request_sender.send(message);
                            }
                            MessageClass::Notification => {
                                if let Err(rejection) = frame.validate(frame.definition().unwrap())
                                {
                                    problem(format!("{message}: {}", rejection.error));
                                }
                                let _ = notification_sender.send(message);
                            }
                            MessageClass::Reply => {
                                let id = message["id"].as_str().unwrap_or_default().to_owned();
                                let Some((op, waiter)) = pending.lock().unwrap().remove(&id) else {
                                    problem(format!("a reply to no request: {message}"));
                                    continue;
                                };
                                let definition = if frame.is_error_reply() {
                                    Definition::ERROR_REPLY
                                } else {
                                    Definition::host_reply(&op).unwrap()
                                };
                                if let Err(rejection) = frame.validate(definition) {
                                    problem(format!("{message}: {}", rejection.error));
                                }
                                let _ = waiter.send(message);
                            }
                            MessageClass::StreamItem => {
                                problem(format!("a stream item to a host: {message}"))
                            }
                        }
                    }
                }
            }
        });
        Arc::new(Host {
            writer: tokio::sync::Mutex::new(Some(host_writer)),
            pending,
            requests: tokio::sync::Mutex::new(requests),
            notifications: tokio::sync::Mutex::new(notifications),
            lines,
            problems,
            counter: AtomicU64::new(0),
            serving: Mutex::new(Some(serving)),
            reading: Mutex::new(Some(reading)),
        })
    }

    /// Write one raw line (a line feed is added).
    pub async fn send_line(&self, line: &str) {
        let mut writer = self.writer.lock().await;
        let writer = writer.as_mut().expect("the connection is open");
        writer.write_all(line.as_bytes()).await.unwrap();
        writer.write_all(b"\n").await.unwrap();
        writer.flush().await.unwrap();
    }

    /// Write one message.
    pub async fn send(&self, message: &Value) {
        self.send_line(&message.to_string()).await;
    }

    /// Send a request with this `id` and wait for its reply (the whole message).
    pub async fn request_with_id(&self, id: &str, op: &str, message: Value) -> Value {
        let (sender, receiver) = oneshot::channel();
        self.pending
            .lock()
            .unwrap()
            .insert(id.to_owned(), (op.to_owned(), sender));
        self.send(&message).await;
        tokio::time::timeout(WAIT, receiver)
            .await
            .unwrap_or_else(|_| panic!("no reply to {message}"))
            .expect("the reader is running")
    }

    /// Write one request of `op` per item of `params` back to back, without waiting for a
    /// reply in between, and then wait for every reply: the whole messages, in the order of
    /// `params`.
    pub async fn pipeline(&self, op: &str, params: Vec<Value>) -> Vec<Value> {
        let mut receivers = Vec::new();
        let mut lines = String::new();
        for params in params {
            let id = format!("h{}", self.counter.fetch_add(1, Ordering::Relaxed) + 1);
            let (sender, receiver) = oneshot::channel();
            self.pending
                .lock()
                .unwrap()
                .insert(id.clone(), (op.to_owned(), sender));
            receivers.push(receiver);
            lines.push_str(&json!({"v": 1, "id": id, "op": op, "params": params}).to_string());
            lines.push('\n');
        }
        {
            let mut writer = self.writer.lock().await;
            let writer = writer.as_mut().expect("the connection is open");
            writer.write_all(lines.as_bytes()).await.unwrap();
            writer.flush().await.unwrap();
        }
        let mut replies = Vec::new();
        for receiver in receivers {
            replies.push(
                tokio::time::timeout(WAIT, receiver)
                    .await
                    .expect("a reply to every pipelined request")
                    .expect("the reader is running"),
            );
        }
        replies
    }

    /// Send `op` with `params` and wait for the reply (the whole message).
    pub async fn request(&self, op: &str, params: Value) -> Value {
        let id = format!("h{}", self.counter.fetch_add(1, Ordering::Relaxed) + 1);
        let message = json!({"v": 1, "id": id, "op": op, "params": params});
        self.request_with_id(&id, op, message).await
    }

    /// The `result` of a request that must succeed.
    pub async fn ok(&self, op: &str, params: Value) -> Value {
        let reply = self.request(op, params.clone()).await;
        assert!(
            reply.get("result").is_some(),
            "{op} {params} failed: {reply}"
        );
        reply["result"].clone()
    }

    /// The `error` of a request that must fail.
    pub async fn err(&self, op: &str, params: Value) -> Value {
        let reply = self.request(op, params.clone()).await;
        assert!(
            reply.get("error").is_some(),
            "{op} {params} succeeded: {reply}"
        );
        reply["error"].clone()
    }

    /// `hello` with every capability and `provides`.
    pub async fn hello(&self, provides: Value) -> Value {
        self.hello_with(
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
            ]),
            provides,
        )
        .await
    }

    /// `hello` with these capabilities and `provides`.
    pub async fn hello_with(&self, capabilities: Value, provides: Value) -> Value {
        let mut params = json!({
            "protocol": {"min": 1, "max": 1},
            "host": {"name": "test-host", "version": "0.0.1"},
            "capabilities": capabilities,
        });
        if !provides.is_null() {
            params["provides"] = provides;
        }
        self.ok("hello", params).await
    }

    /// The next request the runtime sent to the host.
    pub async fn next_request(&self) -> Value {
        let mut requests = self.requests.lock().await;
        tokio::time::timeout(WAIT, requests.recv())
            .await
            .expect("a request from the runtime")
            .expect("the connection is open")
    }

    /// The next request, if one arrives within `wait`.
    pub async fn try_next_request(&self, wait: Duration) -> Option<Value> {
        let mut requests = self.requests.lock().await;
        tokio::time::timeout(wait, requests.recv())
            .await
            .ok()
            .flatten()
    }

    /// The next notification (`event`, `end`, `cancel`).
    pub async fn next_notification(&self) -> Value {
        let mut notifications = self.notifications.lock().await;
        tokio::time::timeout(WAIT, notifications.recv())
            .await
            .expect("a notification from the runtime")
            .expect("the connection is open")
    }

    /// The next notification that satisfies `condition`, skipping others.
    pub async fn notification_where(&self, condition: impl Fn(&Value) -> bool) -> Value {
        loop {
            let notification = self.next_notification().await;
            if condition(&notification) {
                return notification;
            }
        }
    }

    /// Answer a request of the runtime with a value: `{"v":1,"id":...,"value":...}`.
    pub async fn reply_value(&self, request: &Value, value: Value) {
        self.send(&json!({"v": 1, "id": request["id"], "value": value}))
            .await;
    }

    /// Answer a request of the runtime with an error.
    pub async fn reply_error(&self, request: &Value, code: &str, message: &str) {
        self.send(
            &json!({"v": 1, "id": request["id"], "error": {"code": code, "message": message}}),
        )
        .await;
    }

    /// Answer a decide request.
    pub async fn decide(&self, request: &Value, state: Value, action: Value) {
        self.send(&json!({"v": 1, "id": request["id"], "state": state, "action": action}))
            .await;
    }

    /// Poll `result` until the run leaves `running`.
    pub async fn settle(&self, run: &str) -> Value {
        for _ in 0..400 {
            let result = self.ok("result", json!({"run": run, "wait_ms": 50})).await;
            if result["status"] != "running" {
                return result;
            }
        }
        panic!("the run {run} did not settle");
    }

    /// Every durable event of the run.
    pub async fn events(&self, run: &str) -> Vec<Value> {
        let mut events = Vec::new();
        let mut after = 0;
        loop {
            let page = self
                .ok("events", json!({"run": run, "after": after, "limit": 1000}))
                .await;
            let batch = page["events"].as_array().unwrap().clone();
            if batch.is_empty() {
                return events;
            }
            after = page["next"].as_u64().unwrap();
            events.extend(batch);
        }
    }

    /// The types of these events.
    pub fn types(events: &[Value]) -> Vec<String> {
        events
            .iter()
            .map(|event| event["type"].as_str().unwrap().to_owned())
            .collect()
    }

    /// Close the connection (end of input) and wait for the runtime to stop.
    pub async fn close(&self) {
        if let Some(mut writer) = self.writer.lock().await.take() {
            writer.shutdown().await.unwrap();
        }
        self.finished().await;
    }

    /// Drop the future that serves this connection, whose input stays open.
    pub async fn abandon(&self) {
        let serving = self.serving.lock().unwrap().take().expect("it serves");
        serving.abort();
        let _ = serving.await;
    }

    /// Wait for the runtime to stop and for its output to end.
    pub async fn finished(&self) {
        let serving = self.serving.lock().unwrap().take();
        if let Some(serving) = serving {
            tokio::time::timeout(WAIT, serving)
                .await
                .expect("the runtime stops")
                .unwrap()
                .unwrap();
        }
        let reading = self.reading.lock().unwrap().take();
        if let Some(reading) = reading {
            tokio::time::timeout(WAIT, reading)
                .await
                .expect("the runtime's output ends")
                .unwrap();
        }
    }

    /// Fail when any line the runtime wrote did not validate.
    pub fn assert_clean(&self) {
        let problems = self.problems.lock().unwrap();
        assert!(problems.is_empty(), "invalid messages: {problems:#?}");
        assert!(!self.lines.lock().unwrap().is_empty());
    }
}

/// A `start` with a run ID, an input, a configuration and an optional workspace.
pub fn start_params(run: &str, input: Value, config: Value, workspace: Option<Value>) -> Value {
    let mut task = json!({"input": input});
    if let Some(workspace) = workspace {
        task["workspace"] = workspace;
    }
    json!({"run": run, "task": task, "config": config})
}

/// The in-memory workspace of the examples (`x_memory`, shout.py).
pub fn shout_workspace(grants: &[&str]) -> Value {
    json!({
        "kind": "x_memory",
        "options": {"files": {"shout.py": SHOUT}},
        "grants": grants,
    })
}

/// The prototype's `check_patch` declaration.
pub fn check_patch_spec() -> Value {
    json!({
        "name": "check_patch",
        "description": "Apply a unified diff to a scratch copy of the workspace and run the tests.",
        "input_schema": {"type": "object", "properties": {"patch": {"type": "string", "description": "Unified diff against shout.py.", "maxLength": 20000}}, "required": ["patch"], "additionalProperties": false},
        "output_schema": {"type": "object", "properties": {"passed": {"type": "boolean", "description": "True when every test passed."}, "failure": {"type": "string", "description": "The first failure, when one test failed."}}, "required": ["passed"], "additionalProperties": false},
        "effects": ["fs.read", "exec"],
        "idempotent": true,
        "isolation": "process"
    })
}

/// A tool declaration with no effects.
pub fn plain_tool(name: &str, idempotent: bool) -> Value {
    json!({
        "name": name,
        "description": "A test tool.",
        "input_schema": {"type": "object"},
        "effects": [],
        "idempotent": idempotent,
    })
}
