//! A minimal host of `reins-runtime` over its standard input and output (protocol section 8):
//! requests and their replies, the runtime's own requests to the host (`decide`, `invoke`) and its
//! notifications (`event`, `end`, `cancel`). Every line read is stamped with the instant it was
//! read, before it is parsed, so latencies measured from those stamps include the parse.
//!
//! A [`Handler`] answers the runtime's requests on the reading task itself, the way a host that
//! serves a controller answers without a detour through another task; what it declines to answer
//! is forwarded with everything else to [`Host::next`].

use std::collections::HashMap;
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{mpsc, oneshot};

use crate::BenchResult;

/// How long any single request may take before the bench gives up on it.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(120);

/// Answers a request of the runtime (`decide`, `invoke`) on the reading task: the reply message to
/// write, or `None` to forward the request to [`Host::next`]. The instant is when its line was read.
pub type Handler = Arc<dyn Fn(&Value, Instant) -> Option<Value> + Send + Sync>;

/// A message from the runtime that is not a reply to a request of the host.
#[derive(Debug)]
pub struct Inbound {
    /// The message as read.
    pub message: Value,
    /// When its line was read.
    pub at: Instant,
}

type Pending = Arc<Mutex<HashMap<String, oneshot::Sender<(Value, Instant)>>>>;
type Writer = Arc<tokio::sync::Mutex<Option<ChildStdin>>>;

/// A `reins-runtime` process and its host connection.
pub struct Host {
    child: Child,
    pid: u32,
    stdin: Writer,
    pending: Pending,
    next_id: AtomicU64,
    inbound: mpsc::UnboundedReceiver<Inbound>,
    reader: tokio::task::JoinHandle<()>,
}

/// One answered request: the reply's `result` or `error`, when the request was written and when
/// its reply was read.
#[derive(Debug)]
pub struct Answer {
    /// `Ok(result)` or `Err(error object)`.
    pub outcome: Result<Value, Value>,
    /// When the request was about to be written.
    pub sent: Instant,
    /// When the reply line was read.
    pub received: Instant,
}

async fn write_line(stdin: &Writer, message: &Value) -> std::io::Result<()> {
    let mut line = serde_json::to_vec(message).map_err(std::io::Error::other)?;
    line.push(b'\n');
    let mut guard = stdin.lock().await;
    let Some(pipe) = guard.as_mut() else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::BrokenPipe,
            "the connection to the runtime is closed",
        ));
    };
    pipe.write_all(&line).await?;
    pipe.flush().await
}

impl Host {
    /// Start `runtime` with `args` and read its output. Its standard error goes to ours (the
    /// runtime is silent there unless `--log` is given, except for a reason it could not start).
    pub fn spawn(runtime: &Path, args: &[String], handler: Option<Handler>) -> BenchResult<Self> {
        let mut child = Command::new(runtime)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .map_err(|error| format!("cannot start {}: {error}", runtime.display()))?;
        let pid = child.id().ok_or("the runtime exited at once")?;
        let stdin: Writer = Arc::new(tokio::sync::Mutex::new(child.stdin.take()));
        let stdout = child.stdout.take().ok_or("no standard output")?;
        let pending: Pending = Arc::default();
        let (forward, inbound) = mpsc::unbounded_channel();
        let reader = {
            let pending = pending.clone();
            let stdin = stdin.clone();
            tokio::spawn(async move {
                let mut lines = BufReader::with_capacity(1 << 16, stdout).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let at = Instant::now();
                    let Ok(message) = serde_json::from_str::<Value>(&line) else {
                        eprintln!("reins-bench: the runtime wrote a line that is not JSON");
                        continue;
                    };
                    match message.get("op").and_then(Value::as_str) {
                        None => {
                            let id = message.get("id").and_then(Value::as_str).unwrap_or("");
                            let waiter = pending
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .remove(id);
                            if let Some(waiter) = waiter {
                                let _ = waiter.send((message, at));
                            }
                        }
                        Some("decide" | "invoke") => {
                            let reply = handler.as_ref().and_then(|handle| handle(&message, at));
                            match reply {
                                Some(reply) => {
                                    if write_line(&stdin, &reply).await.is_err() {
                                        break;
                                    }
                                }
                                None => {
                                    let _ = forward.send(Inbound { message, at });
                                }
                            }
                        }
                        Some(_) => {
                            let _ = forward.send(Inbound { message, at });
                        }
                    }
                }
            })
        };
        Ok(Self {
            child,
            pid,
            stdin,
            pending,
            next_id: AtomicU64::new(1),
            inbound,
            reader,
        })
    }

    /// The runtime's process ID.
    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// Send a request and wait for its reply.
    pub async fn call(&self, op: &str, params: Value) -> BenchResult<Answer> {
        let id = format!("h{}", self.next_id.fetch_add(1, Ordering::Relaxed));
        let (done, reply) = oneshot::channel();
        self.pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(id.clone(), done);
        let sent = Instant::now();
        write_line(
            &self.stdin,
            &json!({"v": 1, "id": id, "op": op, "params": params}),
        )
        .await?;
        let (message, received) = tokio::time::timeout(REQUEST_TIMEOUT, reply)
            .await
            .map_err(|_| format!("no reply to {op} within {REQUEST_TIMEOUT:?}"))?
            .map_err(|_| format!("the runtime closed the connection during {op}"))?;
        let outcome = match (message.get("result"), message.get("error")) {
            (Some(result), _) => Ok(result.clone()),
            (None, Some(error)) => Err(error.clone()),
            _ => return Err(format!("a reply to {op} without result or error").into()),
        };
        Ok(Answer {
            outcome,
            sent,
            received,
        })
    }

    /// Send a request and return its `result`; an error reply is an error of the bench.
    pub async fn request(&self, op: &str, params: Value) -> BenchResult<Value> {
        self.call(op, params)
            .await?
            .outcome
            .map_err(|error| format!("{op} failed: {error}").into())
    }

    /// `hello` with the capabilities the bench's controllers use and what this host serves (not
    /// `deadline`: they ignore `deadline_ms`).
    pub async fn hello(&self, provides: Value) -> BenchResult<Value> {
        let mut params = json!({
            "protocol": {"min": 1, "max": 1},
            "host": {"name": "reins-bench", "version": env!("CARGO_PKG_VERSION")},
            "capabilities": ["model", "tool", "finish", "fail", "input", "checkpoint", "signal",
                             "emit", "verify", "workspaces", "budget"],
        });
        if !provides.is_null() {
            params["provides"] = provides;
        }
        self.request("hello", params).await
    }

    /// Write a message (a reply or a stream item for one of the runtime's requests).
    pub async fn send(&self, message: &Value) -> BenchResult<()> {
        Ok(write_line(&self.stdin, message).await?)
    }

    /// The next forwarded message, waiting at most `timeout`.
    pub async fn next(&mut self, timeout: Duration) -> BenchResult<Inbound> {
        tokio::time::timeout(timeout, self.inbound.recv())
            .await
            .map_err(|_| format!("nothing from the runtime within {timeout:?}"))?
            .ok_or_else(|| "the runtime closed the connection".into())
    }

    /// Close standard input (the end of input shuts the runtime down cleanly) and wait for it to
    /// exit; kill it after `grace`.
    pub async fn close(mut self, grace: Duration) -> BenchResult<()> {
        self.stdin.lock().await.take();
        let status = match tokio::time::timeout(grace, self.child.wait()).await {
            Ok(status) => status?,
            Err(_) => {
                self.child.kill().await?;
                self.reader.abort();
                return Err(format!(
                    "the runtime (pid {}) did not exit within {grace:?} and was killed",
                    self.pid
                )
                .into());
            }
        };
        self.reader.abort();
        if !status.success() {
            return Err(format!("the runtime exited with {status}").into());
        }
        Ok(())
    }
}

/// The reply to a `decide` request.
pub fn decide_reply(request: &Value, state: Value, action: Value) -> Value {
    json!({"v": 1, "id": request["id"], "state": state, "action": action})
}

/// The resident set size of a process in KiB (`VmRSS` of `/proc/<pid>/status`, Linux).
pub fn rss_kib(pid: u32) -> BenchResult<u64> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status"))?;
    status
        .lines()
        .find_map(|line| line.strip_prefix("VmRSS:"))
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|number| number.parse().ok())
        .ok_or_else(|| format!("no VmRSS in /proc/{pid}/status").into())
}
