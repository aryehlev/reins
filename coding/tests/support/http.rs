//! A local HTTP/1.1 server for the provider tests: it listens on 127.0.0.1 on a free port,
//! answers connection `n` with the `n`-th scripted body (`text/event-stream`), and records every
//! request body. Nothing leaves the machine.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

struct Shared {
    bodies: Mutex<VecDeque<String>>,
    requests: Mutex<Vec<(String, Vec<u8>)>>,
}

/// The server. It stops when dropped.
pub struct MockServer {
    url: String,
    shared: Arc<Shared>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl MockServer {
    /// Start a server answering with these server-sent-event bodies, in order.
    pub async fn start(bodies: Vec<String>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let shared = Arc::new(Shared {
            bodies: Mutex::new(bodies.into()),
            requests: Mutex::new(Vec::new()),
        });
        let task = tokio::spawn({
            let shared = shared.clone();
            async move {
                while let Ok((stream, _)) = listener.accept().await {
                    tokio::spawn(serve(stream, shared.clone()));
                }
            }
        });
        Self { url, shared, task }
    }

    /// `http://127.0.0.1:<port>`.
    pub fn url(&self) -> &str {
        &self.url
    }

    /// The request paths and JSON bodies received so far.
    pub fn requests(&self) -> Vec<(String, Value)> {
        self.shared
            .requests
            .lock()
            .unwrap()
            .iter()
            .map(|(path, body)| (path.clone(), serde_json::from_slice(body).unwrap()))
            .collect()
    }

    /// How many scripted bodies are left.
    pub fn left(&self) -> usize {
        self.shared.bodies.lock().unwrap().len()
    }
}

async fn serve(mut stream: TcpStream, shared: Arc<Shared>) {
    let Some((path, body)) = read_request(&mut stream).await else {
        return;
    };
    shared.requests.lock().unwrap().push((path, body));
    let next = shared.bodies.lock().unwrap().pop_front();
    let response = match next {
        Some(body) => format!(
            "HTTP/1.1 200 OK\r\nconnection: close\r\ncontent-type: text/event-stream\r\n\r\n{body}"
        ),
        None => {
            let body =
                r#"{"error": {"type": "test_error", "message": "no scripted response left"}}"#;
            format!(
                "HTTP/1.1 500 Scripted\r\nconnection: close\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
                body.len()
            )
        }
    };
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.shutdown().await;
}

async fn read_request(stream: &mut TcpStream) -> Option<(String, Vec<u8>)> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 8192];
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
    let path = head.split(' ').nth(1)?.to_owned();
    let length = head
        .lines()
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.trim().eq_ignore_ascii_case("content-length"))
        .and_then(|(_, value)| value.trim().parse::<usize>().ok())
        .unwrap_or(0);
    let mut body = buffer[head_end + 4..].to_vec();
    while body.len() < length {
        let read = stream.read(&mut chunk).await.ok()?;
        if read == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..read]);
    }
    Some((path, body))
}
