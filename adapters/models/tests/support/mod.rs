//! A local HTTP/1.1 server for the adapter tests.
//!
//! It listens on 127.0.0.1 on a free port, answers each connection with the next scripted
//! response, records every request (method, path, headers, body) and reports when a client closes
//! a connection whose response is still being streamed. Nothing leaves the machine.

// Each test file uses a different part of this module.
#![allow(dead_code)]

pub mod wire;

use std::collections::{BTreeMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use reins_core::call::DeltaSink;
use reins_models::retry::Sleeper;
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, Notify};

/// One piece of a scripted response body.
#[derive(Clone, Debug)]
pub enum Part {
    /// Bytes to write.
    Bytes(Vec<u8>),
    /// Wait this long (real time) before the next piece.
    Pause(u64),
    /// Wait until the test calls [`MockServer::release`].
    Gate,
    /// Keep the connection open until the client closes it; nothing after this is written.
    Hang,
}

/// A scripted response.
#[derive(Clone, Debug)]
pub struct MockResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub parts: Vec<Part>,
}

impl MockResponse {
    /// A `text/event-stream` response with `body`, written in one piece.
    pub fn sse(body: impl Into<String>) -> Self {
        Self {
            status: 200,
            headers: vec![("content-type".into(), "text/event-stream".into())],
            parts: vec![Part::Bytes(body.into().into_bytes())],
        }
    }

    /// A `text/event-stream` response written in the given pieces.
    pub fn sse_parts(parts: Vec<Part>) -> Self {
        Self {
            status: 200,
            headers: vec![("content-type".into(), "text/event-stream".into())],
            parts,
        }
    }

    /// A JSON response with a status.
    pub fn json(status: u16, body: Value) -> Self {
        let bytes = serde_json::to_vec(&body).unwrap();
        Self {
            status,
            headers: vec![
                ("content-type".into(), "application/json".into()),
                ("content-length".into(), bytes.len().to_string()),
            ],
            parts: vec![Part::Bytes(bytes)],
        }
    }

    /// Add a header.
    pub fn header(mut self, name: &str, value: &str) -> Self {
        self.headers.push((name.to_owned(), value.to_owned()));
        self
    }
}

/// A request the server received.
#[derive(Clone, Debug)]
pub struct Recorded {
    pub method: String,
    pub path: String,
    /// Header names in lower case. A repeated header keeps its last value.
    pub headers: BTreeMap<String, String>,
    pub body: Vec<u8>,
}

impl Recorded {
    /// The body as JSON.
    pub fn json(&self) -> Value {
        serde_json::from_slice(&self.body).expect("the request body is JSON")
    }

    /// One header.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).map(String::as_str)
    }

    /// Everything the client sent, as text: request line, headers and body.
    pub fn everything(&self) -> String {
        let mut text = format!("{} {}\n", self.method, self.path);
        for (name, value) in &self.headers {
            text.push_str(&format!("{name}: {value}\n"));
        }
        text.push_str(&String::from_utf8_lossy(&self.body));
        text
    }
}

struct Shared {
    responses: Mutex<VecDeque<MockResponse>>,
    requests: Mutex<Vec<Recorded>>,
    gate: Notify,
    closed: mpsc::UnboundedSender<usize>,
}

/// The server. It stops when dropped.
pub struct MockServer {
    url: String,
    shared: Arc<Shared>,
    closed: tokio::sync::Mutex<mpsc::UnboundedReceiver<usize>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl MockServer {
    /// Start a server that answers connection `n` with `responses[n]`.
    pub async fn start(responses: Vec<MockResponse>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (closed_sender, closed) = mpsc::unbounded_channel();
        let shared = Arc::new(Shared {
            responses: Mutex::new(responses.into()),
            requests: Mutex::new(Vec::new()),
            gate: Notify::new(),
            closed: closed_sender,
        });
        let task = tokio::spawn({
            let shared = shared.clone();
            async move {
                let mut index = 0;
                loop {
                    let Ok((stream, _)) = listener.accept().await else {
                        return;
                    };
                    tokio::spawn(serve(stream, shared.clone(), index));
                    index += 1;
                }
            }
        });
        Self {
            url,
            shared,
            closed: tokio::sync::Mutex::new(closed),
            task,
        }
    }

    /// The base URL, `http://127.0.0.1:<port>`.
    pub fn url(&self) -> &str {
        &self.url
    }

    /// The requests received so far.
    pub fn requests(&self) -> Vec<Recorded> {
        self.shared.requests.lock().unwrap().clone()
    }

    /// Let every response waiting at a [`Part::Gate`] continue.
    pub fn release(&self) {
        self.shared.gate.notify_waiters();
    }

    /// Wait (up to 10 s) until a client closed the connection of a hanging response; returns the
    /// index of that connection.
    pub async fn wait_closed(&self) -> usize {
        tokio::time::timeout(Duration::from_secs(10), self.closed.lock().await.recv())
            .await
            .expect("the client closes the connection")
            .expect("the server is running")
    }
}

async fn serve(mut stream: TcpStream, shared: Arc<Shared>, index: usize) {
    let Some(request) = read_request(&mut stream).await else {
        return;
    };
    shared.requests.lock().unwrap().push(request);
    let response = shared.responses.lock().unwrap().pop_front();
    let response = response.unwrap_or_else(|| {
        MockResponse::json(
            500,
            serde_json::json!({"error": {"type": "test_error", "message": "no scripted response left"}}),
        )
    });
    let mut head = format!(
        "HTTP/1.1 {} Scripted\r\nconnection: close\r\n",
        response.status
    );
    for (name, value) in &response.headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str("\r\n");
    if stream.write_all(head.as_bytes()).await.is_err() {
        return;
    }
    for part in response.parts {
        match part {
            Part::Bytes(bytes) => {
                if stream.write_all(&bytes).await.is_err() || stream.flush().await.is_err() {
                    let _ = shared.closed.send(index);
                    return;
                }
            }
            Part::Pause(ms) => tokio::time::sleep(Duration::from_millis(ms)).await,
            Part::Gate => shared.gate.notified().await,
            Part::Hang => {
                let mut buffer = [0u8; 1024];
                loop {
                    match stream.read(&mut buffer).await {
                        Ok(0) | Err(_) => {
                            let _ = shared.closed.send(index);
                            return;
                        }
                        Ok(_) => {}
                    }
                }
            }
        }
    }
    let _ = stream.shutdown().await;
}

async fn read_request(stream: &mut TcpStream) -> Option<Recorded> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    let head_end = loop {
        if let Some(end) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            break end;
        }
        let read = stream.read(&mut chunk).await.ok()?;
        if read == 0 {
            return None;
        }
        buffer.extend_from_slice(&chunk[..read]);
    };
    let head = String::from_utf8_lossy(&buffer[..head_end]).into_owned();
    let mut lines = head.split("\r\n");
    let mut request_line = lines.next()?.split(' ');
    let method = request_line.next()?.to_owned();
    let path = request_line.next()?.to_owned();
    let mut headers = BTreeMap::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_owned());
        }
    }
    let length: usize = headers
        .get("content-length")
        .and_then(|value| value.parse().ok())
        .unwrap_or(0);
    let mut body = buffer[head_end + 4..].to_vec();
    while body.len() < length {
        let read = stream.read(&mut chunk).await.ok()?;
        if read == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..read]);
    }
    Some(Recorded {
        method,
        path,
        headers,
        body,
    })
}

/// `event: <name>\ndata: <json>\n\n` for each pair.
pub fn sse_events(events: &[(&str, Value)]) -> String {
    events
        .iter()
        .map(|(name, data)| format!("event: {name}\ndata: {data}\n\n"))
        .collect()
}

/// `data: <json>\n\n` for each value, then `data: [DONE]\n\n`.
pub fn sse_data(chunks: &[Value]) -> String {
    let mut body: String = chunks
        .iter()
        .map(|data| format!("data: {data}\n\n"))
        .collect();
    body.push_str("data: [DONE]\n\n");
    body
}

/// A sink that keeps every delta.
pub fn collecting_sink() -> (DeltaSink, Arc<Mutex<Vec<Value>>>) {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let sink = DeltaSink::new({
        let seen = seen.clone();
        move |delta| seen.lock().unwrap().push(delta)
    });
    (sink, seen)
}

/// A sleeper that returns at once and remembers every requested pause.
#[derive(Default)]
pub struct RecordingSleeper {
    pub pauses: Mutex<Vec<u64>>,
}

impl RecordingSleeper {
    pub fn pauses(&self) -> Vec<u64> {
        self.pauses.lock().unwrap().clone()
    }
}

impl Sleeper for RecordingSleeper {
    fn sleep(&self, ms: u64) -> Pin<Box<dyn Future<Output = ()> + Send + 'static>> {
        self.pauses.lock().unwrap().push(ms);
        Box::pin(async {})
    }
}

/// A reqwest client for the mock server: no proxy from the environment, short connect timeout.
pub fn client() -> reqwest::Client {
    // The adapters' own builder (so the tests see its redirect policy), without proxies.
    reins_models::client_builder()
        .no_proxy()
        .connect_timeout(Duration::from_secs(5))
        .build()
        .unwrap()
}
