//! A raw HTTP/1.1 client and an in-process runtime that serves the HTTP binding, for the tests
//! of protocol section 11. The client is deliberately minimal and independent of the server's
//! stack: one connection per request, `Connection: close`, `Content-Length` or chunked bodies,
//! and an incremental reader of event streams.

#![allow(dead_code)]

use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use reins_runtime::{serve_http_until, RuntimeError, RuntimeOptions, Settings};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::TcpStream;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

/// How long a test waits for one HTTP exchange before it fails.
pub const EXCHANGE: Duration = Duration::from_secs(30);

/// The worker name the test principals may serve.
pub const WORKER: &str = "ci-runner";

static TOKENS: AtomicU64 = AtomicU64::new(0);

/// A token for a test: obviously fake, unique in the process, of a valid length.
pub fn fake_token(role: &str) -> String {
    format!(
        "fake-test-token-{role}-{}-{:08}",
        std::process::id(),
        TOKENS.fetch_add(1, Ordering::SeqCst)
    )
}

/// One response.
#[derive(Debug)]
pub struct Reply {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Reply {
    /// A header, by its name in any case.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    /// The body as JSON, read as a client of the protocol reads it: up to 128 levels deep, where
    /// serde_json alone reads 127.
    pub fn json(&self) -> Value {
        match reins_protocol::codec::parse_body(&self.body) {
            Ok((body, None)) => Value::Object(body),
            Ok((_, Some(defect))) => panic!(
                "the body of a {} is not a message ({}): {:?}",
                self.status,
                defect.message,
                String::from_utf8_lossy(&self.body)
            ),
            Err(error) => panic!(
                "the body of a {} is not JSON ({error}): {:?}",
                self.status,
                String::from_utf8_lossy(&self.body)
            ),
        }
    }

    /// The error code of an error response.
    pub fn code(&self) -> String {
        self.json()["error"]["code"]
            .as_str()
            .unwrap_or_default()
            .to_owned()
    }

    /// `error.data` of an error response.
    pub fn data(&self) -> Value {
        self.json()["error"]["data"].clone()
    }

    /// Check what every protocol response carries: `Cache-Control: no-store`, and JSON for a
    /// response with a body (an event stream aside).
    pub fn assert_protocol(&self) {
        assert_eq!(self.header("cache-control"), Some("no-store"), "{self:?}");
        if self.status != 204 && self.header("content-type") != Some("text/event-stream") {
            assert_eq!(
                self.header("content-type"),
                Some("application/json"),
                "{self:?}"
            );
            let _ = self.json();
        }
        assert!(
            reins_protocol::http::STATUSES.contains(&self.status),
            "{} is not a status of section 11",
            self.status
        );
        if self.status >= 400 {
            let code = self.code();
            let expected = serde_json::from_value::<reins_protocol::ErrorCode>(json!(code))
                .expect("a registered code")
                .http_status();
            assert_eq!(self.status, expected, "the status of {code}");
        }
    }
}

/// A connection positioned at the response. The request body is written by a task of its own,
/// so that a server that answers before it read the whole body is seen; the write half stays
/// open until the connection is dropped (a server closes a connection whose client shut it).
pub struct Connection {
    reader: BufReader<OwnedReadHalf>,
    writer: JoinHandle<OwnedWriteHalf>,
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.writer.abort();
    }
}

/// Write a request and return the connection, positioned at the response.
async fn open(
    address: SocketAddr,
    method: &str,
    target: &str,
    headers: &[(&str, &str)],
    body: Option<&[u8]>,
) -> Connection {
    open_with(address, method, target, headers, body, None).await
}

/// As [`open`], with the size of the client's receive buffer (a slow reader's).
async fn open_with(
    address: SocketAddr,
    method: &str,
    target: &str,
    headers: &[(&str, &str)],
    body: Option<&[u8]>,
    receive_buffer: Option<u32>,
) -> Connection {
    let socket = tokio::net::TcpSocket::new_v4().expect("a socket");
    if let Some(size) = receive_buffer {
        socket.set_recv_buffer_size(size).expect("a receive buffer");
    }
    let stream = socket.connect(address).await.expect("connect");
    let (reader, mut writer) = stream.into_split();
    let mut head =
        format!("{method} {target} HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n");
    for (name, value) in headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    if let Some(body) = body {
        if !headers
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case("content-length"))
        {
            head.push_str(&format!("Content-Length: {}\r\n", body.len()));
        }
    }
    head.push_str("\r\n");
    let mut bytes = head.into_bytes();
    bytes.extend_from_slice(body.unwrap_or_default());
    let writer = tokio::spawn(async move {
        // The server may answer and close before it took the whole body (a body that is too
        // large); that is not the test's failure.
        let _ = writer.write_all(&bytes).await;
        writer
    });
    Connection {
        reader: BufReader::new(reader),
        writer,
    }
}

/// Read a status line and the headers.
async fn read_head(reader: &mut BufReader<OwnedReadHalf>) -> Option<(u16, Vec<(String, String)>)> {
    let mut line = String::new();
    reader.read_line(&mut line).await.ok()?;
    if line.is_empty() {
        return None;
    }
    let status = line.split_whitespace().nth(1)?.parse().ok()?;
    let mut headers = Vec::new();
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).await.ok()?;
        let line = line.trim_end();
        if line.is_empty() {
            break;
        }
        let (name, value) = line.split_once(':')?;
        headers.push((name.trim().to_owned(), value.trim().to_owned()));
    }
    Some((status, headers))
}

fn is_chunked(headers: &[(String, String)]) -> bool {
    headers.iter().any(|(name, value)| {
        name.eq_ignore_ascii_case("transfer-encoding") && value.eq_ignore_ascii_case("chunked")
    })
}

/// The next chunk of a chunked body; `None` at its end or when the connection ended.
async fn read_chunk(reader: &mut BufReader<OwnedReadHalf>) -> Option<Vec<u8>> {
    let mut line = String::new();
    if reader.read_line(&mut line).await.ok()? == 0 {
        return None;
    }
    let size = usize::from_str_radix(line.trim().split(';').next()?, 16).ok()?;
    if size == 0 {
        return None;
    }
    let mut chunk = vec![0; size + 2];
    reader.read_exact(&mut chunk).await.ok()?;
    chunk.truncate(size);
    Some(chunk)
}

/// Send one request and read the whole response. A connection that closes without a response
/// is a status of 0.
pub async fn send(
    address: SocketAddr,
    method: &str,
    target: &str,
    headers: &[(&str, &str)],
    body: Option<&[u8]>,
) -> Reply {
    tokio::time::timeout(EXCHANGE, async {
        let mut connection = open(address, method, target, headers, body).await;
        let reader = &mut connection.reader;
        let Some((status, headers)) = read_head(reader).await else {
            return Reply {
                status: 0,
                headers: Vec::new(),
                body: Vec::new(),
            };
        };
        let mut body = Vec::new();
        if is_chunked(&headers) {
            while let Some(chunk) = read_chunk(reader).await {
                body.extend(chunk);
            }
        } else if let Some(length) = headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
            .and_then(|(_, value)| value.parse::<usize>().ok())
        {
            body.resize(length, 0);
            let _ = reader.read_exact(&mut body).await;
        } else {
            let _ = reader.read_to_end(&mut body).await;
        }
        Reply {
            status,
            headers,
            body,
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{method} {target} was not answered in time"))
}

/// One message of an event stream.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Message {
    pub id: Option<String>,
    pub event: Option<String>,
    pub data: Option<Value>,
    pub retry: Option<u64>,
    pub comment: bool,
}

/// An event stream being read.
pub struct EventStream {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    connection: Connection,
    text: String,
    chunked: bool,
    ended: bool,
}

impl EventStream {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    /// The next message, or `None` when the stream ended (or `wait` passed).
    pub async fn next(&mut self, wait: Duration) -> Option<Message> {
        tokio::time::timeout(wait, self.next_message())
            .await
            .ok()
            .flatten()
    }

    async fn next_message(&mut self) -> Option<Message> {
        loop {
            if let Some(end) = self.text.find("\n\n") {
                let block: String = self.text.drain(..end + 2).collect();
                let mut message = Message::default();
                for line in block.lines() {
                    if let Some(comment) = line.strip_prefix(':') {
                        let _ = comment;
                        message.comment = true;
                    } else if let Some((field, value)) = line.split_once(": ") {
                        match field {
                            "id" => message.id = Some(value.to_owned()),
                            "event" => message.event = Some(value.to_owned()),
                            "data" => {
                                message.data =
                                    Some(serde_json::from_str(value).expect("data is JSON"));
                            }
                            "retry" => message.retry = value.parse().ok(),
                            other => panic!("unexpected field {other}"),
                        }
                    }
                }
                return Some(message);
            }
            if self.ended {
                return None;
            }
            let chunk = if self.chunked {
                read_chunk(&mut self.connection.reader).await
            } else {
                let mut buffer = vec![0; 8192];
                match self.connection.reader.read(&mut buffer).await {
                    Ok(0) | Err(_) => None,
                    Ok(count) => {
                        buffer.truncate(count);
                        Some(buffer)
                    }
                }
            };
            match chunk {
                Some(chunk) => self
                    .text
                    .push_str(&String::from_utf8(chunk).expect("UTF-8")),
                None => self.ended = true,
            }
        }
    }

    /// Whether the server ended the stream.
    pub fn ended(&self) -> bool {
        self.ended && !self.text.contains("\n\n")
    }

    /// Every remaining message until the stream ends.
    pub async fn rest(&mut self, wait: Duration) -> Vec<Message> {
        let mut messages = Vec::new();
        while let Some(message) = self.next(wait).await {
            messages.push(message);
        }
        messages
    }

    /// The underlying connection, to read nothing more from it.
    pub fn into_inner(self) -> Connection {
        self.connection
    }
}

/// Open an event stream (`GET` with `Accept: text/event-stream`).
pub async fn stream(address: SocketAddr, target: &str, headers: &[(&str, &str)]) -> EventStream {
    stream_with(address, target, headers, None).await
}

/// As [`stream`], with the size of the client's receive buffer.
pub async fn stream_with(
    address: SocketAddr,
    target: &str,
    headers: &[(&str, &str)],
    receive_buffer: Option<u32>,
) -> EventStream {
    let mut all = vec![("Accept", "text/event-stream")];
    all.extend_from_slice(headers);
    let mut connection = open_with(address, "GET", target, &all, None, receive_buffer).await;
    let (status, headers) = tokio::time::timeout(EXCHANGE, read_head(&mut connection.reader))
        .await
        .expect("the stream answers in time")
        .expect("a response");
    let chunked = is_chunked(&headers);
    EventStream {
        status,
        headers,
        connection,
        text: String::new(),
        chunked,
        ended: false,
    }
}

/// An in-process runtime that serves HTTP, with a host principal, a worker principal for
/// [`WORKER`], and the token files of both.
pub struct Server {
    pub address: SocketAddr,
    pub host_token: String,
    pub worker_token: String,
    pub dir: tempfile::TempDir,
    stop: std::sync::Mutex<Option<oneshot::Sender<()>>>,
    task: std::sync::Mutex<Option<JoinHandle<Result<(), RuntimeError>>>>,
}

/// The settings of a test server, as JSON, with `http` merged from `http` and the rest of
/// `extra` at the top. A principal in `http.principals` is merged member by member into the
/// default one of its name (`host` or `runner`), or added.
pub fn settings_json(
    dir: &std::path::Path,
    host: &str,
    worker: &str,
    http: Value,
    extra: Value,
) -> Value {
    let host_file = dir.join("host.token");
    let worker_file = dir.join("worker.token");
    std::fs::write(&host_file, format!("{host}\n")).unwrap();
    std::fs::write(&worker_file, worker).unwrap();
    let mut http_settings = json!({
        "listen": "127.0.0.1:0",
        "principals": {
            "host": {"tokens": [{"file": host_file}], "host": true},
            "runner": {"tokens": [{"file": worker_file}], "workers": [WORKER]}
        }
    });
    for (key, value) in http.as_object().cloned().unwrap_or_default() {
        if key == "principals" {
            for (name, principal) in value.as_object().cloned().unwrap_or_default() {
                let slot = &mut http_settings["principals"][&name];
                if slot.is_null() {
                    *slot = json!({});
                }
                for (member, value) in principal.as_object().cloned().unwrap_or_default() {
                    slot[member] = value;
                }
            }
        } else {
            http_settings[key] = value;
        }
    }
    let mut settings = json!({"http": http_settings});
    for (key, value) in extra.as_object().cloned().unwrap_or_default() {
        settings[key] = value;
    }
    settings
}

impl Server {
    /// A server with the default test settings.
    pub async fn start() -> Server {
        Self::with(json!({}), json!({})).await
    }

    /// A server whose `http` settings are merged with `http` and whose other settings are
    /// `extra`.
    pub async fn with(http: Value, extra: Value) -> Server {
        Self::with_options(http, extra, |options| options).await
    }

    /// As [`Server::with`], with a change to the options (a store, for instance).
    pub async fn with_options(
        http: Value,
        extra: Value,
        change: impl FnOnce(RuntimeOptions) -> RuntimeOptions,
    ) -> Server {
        let dir = tempfile::tempdir().unwrap();
        let host_token = fake_token("host");
        let worker_token = fake_token("worker");
        let settings = settings_json(dir.path(), &host_token, &worker_token, http, extra);
        let settings = Settings::from_json(&settings.to_string()).expect("valid settings");
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let options = change(RuntimeOptions::new(settings).with_http_listener(listener));
        let (stop, stopped) = oneshot::channel::<()>();
        let task = tokio::spawn(serve_http_until(options, async move {
            let _ = stopped.await;
        }));
        let mut server = Server {
            address,
            host_token,
            worker_token,
            dir,
            stop: std::sync::Mutex::new(Some(stop)),
            task: std::sync::Mutex::new(Some(task)),
        };
        server.ready().await;
        server
    }

    /// Wait until the endpoint answers; a runtime that stopped instead fails the test with its
    /// error.
    async fn ready(&mut self) {
        for _ in 0..200 {
            let finished = self
                .task
                .get_mut()
                .unwrap()
                .as_ref()
                .is_some_and(JoinHandle::is_finished);
            if finished {
                let outcome = self.task.get_mut().unwrap().take().unwrap().await;
                panic!("the runtime did not start: {outcome:?}");
            }
            if TcpStream::connect(self.address).await.is_ok() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the endpoint does not listen");
    }

    pub fn host_auth(&self) -> String {
        format!("Bearer {}", self.host_token)
    }

    pub fn worker_auth(&self) -> String {
        format!("Bearer {}", self.worker_token)
    }

    /// A `GET` of the host principal.
    pub async fn get(&self, target: &str) -> Reply {
        let auth = self.host_auth();
        let reply = send(
            self.address,
            "GET",
            target,
            &[("Authorization", &auth)],
            None,
        )
        .await;
        reply.assert_protocol();
        reply
    }

    /// A `POST` of the host principal with a JSON body.
    pub async fn post(&self, target: &str, body: Value) -> Reply {
        let auth = self.host_auth();
        let body = body.to_string();
        let reply = send(
            self.address,
            "POST",
            target,
            &[
                ("Authorization", &auth),
                ("Content-Type", "application/json"),
            ],
            Some(body.as_bytes()),
        )
        .await;
        reply.assert_protocol();
        reply
    }

    /// A `POST` of the worker principal with a JSON body (`None`: no body).
    pub async fn worker_post(&self, target: &str, body: Option<Value>) -> Reply {
        let auth = self.worker_auth();
        let reply = match body {
            Some(body) => {
                let body = body.to_string();
                send(
                    self.address,
                    "POST",
                    target,
                    &[
                        ("Authorization", &auth),
                        ("Content-Type", "application/json"),
                    ],
                    Some(body.as_bytes()),
                )
                .await
            }
            None => {
                send(
                    self.address,
                    "POST",
                    target,
                    &[("Authorization", &auth)],
                    None,
                )
                .await
            }
        };
        reply.assert_protocol();
        reply
    }

    /// An event stream of the host principal.
    pub async fn stream(&self, target: &str, headers: &[(&str, &str)]) -> EventStream {
        let auth = self.host_auth();
        let mut all = vec![("Authorization", auth.as_str())];
        all.extend_from_slice(headers);
        stream(self.address, target, &all).await
    }

    /// Announce [`WORKER`] with `provides`, offering every protocol capability the runtime
    /// implements (`deadline` included, revision 1.4), and not the worker capability
    /// `durable_leases`.
    pub async fn announce(&self, provides: Value) -> Reply {
        let reply = self
            .worker_post(
                &format!("/v1/workers/{WORKER}/hello"),
                Some(json!({
                    "protocol": {"min": 1, "max": 1},
                    "worker": {"name": "test-worker", "version": "0.0.0"},
                    "capabilities": ["model", "tool", "finish", "fail", "input", "checkpoint",
                        "signal", "emit", "verify", "workspaces", "budget", "deadline"],
                    "provides": provides,
                })),
            )
            .await;
        assert_eq!(reply.status, 200, "{:?}", reply.json());
        reply
    }

    /// `lease` of [`WORKER`], waiting up to `wait_ms`.
    pub async fn lease(&self, wait_ms: u64) -> Reply {
        self.worker_post(
            &format!("/v1/workers/{WORKER}/lease"),
            Some(json!({"wait_ms": wait_ms})),
        )
        .await
    }

    /// `lease` until a request is leased.
    pub async fn leased(&self) -> Value {
        for _ in 0..20 {
            let reply = self.lease(5000).await;
            match reply.status {
                200 => return reply.json(),
                204 => continue,
                other => panic!("lease answered {other}: {:?}", reply.json()),
            }
        }
        panic!("nothing was leased");
    }

    /// A step on a lease: `reply`, `delta` or `renew`.
    pub async fn on_lease(&self, lease: &str, step: &str, body: Option<Value>) -> Reply {
        self.worker_post(&format!("/v1/workers/{WORKER}/leases/{lease}/{step}"), body)
            .await
    }

    /// The first durable event of `run` of the type `kind`, long-polling for it.
    pub async fn wait_event(&self, run: &str, kind: &str) -> Value {
        let mut after = 0;
        for _ in 0..100 {
            let page = self
                .get(&format!("/v1/runs/{run}/events?after={after}&wait_ms=5000"))
                .await;
            assert_eq!(page.status, 200, "{:?}", page.json());
            let page = page.json();
            if let Some(event) = page["events"]
                .as_array()
                .unwrap()
                .iter()
                .find(|event| event["type"] == kind)
            {
                return event.clone();
            }
            after = page["next"].as_u64().expect("a cursor");
        }
        panic!("no {kind} event in {run}: {:?}", self.events(run).await);
    }

    /// Every durable event of `run` so far.
    pub async fn events(&self, run: &str) -> Vec<Value> {
        let mut events = Vec::new();
        let mut after = 0;
        loop {
            let page = self
                .get(&format!("/v1/runs/{run}/events?after={after}&limit=1000"))
                .await;
            assert_eq!(page.status, 200, "{:?}", page.json());
            let page = page.json();
            let batch = page["events"].as_array().unwrap().clone();
            if batch.is_empty() {
                return events;
            }
            events.extend(batch);
            after = page["next"].as_u64().expect("a cursor");
        }
    }

    /// The result of `run` once it is not `running`.
    pub async fn settle(&self, run: &str) -> Value {
        for _ in 0..100 {
            let reply = self
                .get(&format!("/v1/runs/{run}/result?wait_ms=5000"))
                .await;
            assert_eq!(reply.status, 200, "{:?}", reply.json());
            let result = reply.json();
            if result["status"] != "running" {
                return result;
            }
        }
        panic!("the run {run} did not settle");
    }

    /// Drop the future that serves, which is never told to stop.
    pub async fn abandon(&self) {
        let task = self.task.lock().unwrap().take().expect("it serves");
        task.abort();
        let _ = task.await;
    }

    /// Stop the server (as SIGTERM would) and wait until it stopped.
    pub async fn stop(&self) {
        if let Some(stop) = self.stop.lock().unwrap().take() {
            let _ = stop.send(());
        }
        let task = self.task.lock().unwrap().take();
        if let Some(task) = task {
            tokio::time::timeout(EXCHANGE, task)
                .await
                .expect("the server stops in time")
                .expect("the server task")
                .expect("the server stops cleanly");
        }
    }
}

/// The `provides` of the test worker: the controller `triage` and the tools `ci.run`
/// (idempotent) and `ci.deploy` (not idempotent).
pub fn worker_provides() -> Value {
    json!({
        "controllers": [{"name": "triage"}],
        "tools": [
            {"name": "ci.run", "description": "Run the suite.",
             "input_schema": {"type": "object"}, "effects": ["net"], "idempotent": true},
            {"name": "ci.deploy", "description": "Deploy, once.",
             "input_schema": {"type": "object"}, "effects": ["net"], "idempotent": false}
        ],
        "models": [{"name": "remote-model"}]
    })
}

/// `start` params of a run whose controller is `triage` of the remote worker, with its tools
/// allowed (or deferred to an approval with `defer`).
pub fn remote_run(run: &str, defer: bool) -> Value {
    let decision = if defer { "defer" } else { "allow" };
    json!({
        "run": run,
        "task": {"input": {"task": "Find out why the nightly build fails."}},
        "config": {
            "version": 1,
            "controller": {"kind": "worker", "name": "triage", "worker": WORKER},
            "tools": ["ci.run", "ci.deploy"],
            "workers": {WORKER: {"kind": "remote"}},
            "policy": {"default": "deny", "rules": [
                {"tool": "ci.run", "decision": decision},
                {"tool": "ci.deploy", "decision": decision}
            ]},
            "grants": ["net"]
        }
    })
}

/// A decide reply to `request` with `action`.
pub fn decision(request: &Value, action: Value) -> Value {
    json!({"v": 1, "id": request["id"], "state": {}, "action": action})
}
