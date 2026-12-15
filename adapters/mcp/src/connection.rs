//! One server process and the JSON-RPC connection over its standard input and output.
//!
//! * Requests carry integer ids from 1 up; a response is matched to its request by that id. A
//!   response for an id that is not waiting (a request given up on, or one never sent) is
//!   discarded with a diagnostic.
//! * A line that is not a JSON-RPC 2.0 message ends the connection: every request in flight
//!   fails and the process is killed. A response that is malformed in itself fails only its
//!   request.
//! * Requests from the server are answered: `ping` with an empty result, anything else with
//!   "method not found" (this client declares no capabilities).
//! * Notifications: `notifications/progress` goes to the progress sink of its request,
//!   `notifications/message` to the diagnostics, the rest is ignored.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use reins_core::call::DeltaSink;
use reins_protocol::codec::{LineBuffer, LineError};
use serde_json::{json, Map, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, ChildStdout};
use tokio::sync::{mpsc, oneshot, Notify};
use tokio::task::JoinHandle;

use crate::config::Diagnostics;
use crate::jsonrpc::{self, Incoming, RpcError};
use crate::process::{self, GroupGuard, Launch, Signal};

/// The answer to a request.
#[derive(Debug)]
pub(crate) enum Reply {
    /// The result.
    Result(Value),
    /// An error response.
    Error(RpcError),
    /// A response that cannot be used.
    Malformed(String),
    /// The connection ended before a response arrived.
    Gone(Ended),
}

/// Why a connection ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Ended {
    /// The server closed its output or exited.
    Exited,
    /// The server wrote something that is not a JSON-RPC message; it was killed.
    Fault(String),
    /// The client stopped it.
    Stopped,
}

impl Ended {
    /// A description for messages.
    pub fn describe(&self, label: &str) -> String {
        match self {
            Ended::Exited => format!("{label} exited"),
            Ended::Fault(reason) => {
                format!("{label} wrote output that is not a JSON-RPC message ({reason}) and was stopped")
            }
            Ended::Stopped => format!("{label} was stopped"),
        }
    }
}

/// A request that was sent.
pub(crate) struct Call {
    /// Its id.
    pub id: u64,
    /// Where its reply arrives.
    pub reply: oneshot::Receiver<Reply>,
}

struct State {
    next_id: u64,
    pending: HashMap<u64, oneshot::Sender<Reply>>,
    progress: HashMap<u64, DeltaSink>,
    ended: Option<Ended>,
    /// Whether a JSON array of messages (a batch, MCP 2025-03-26 only) is accepted.
    batches: bool,
}

struct Shared {
    label: String,
    diagnostics: Option<Diagnostics>,
    state: Mutex<State>,
}

impl Shared {
    fn say(&self, line: &str) {
        if let Some(diagnostics) = &self.diagnostics {
            diagnostics(&format!("[{}] {line}", self.label));
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// End the connection (once): every request in flight fails with `how`.
    fn end(&self, how: Ended) {
        let pending = {
            let mut state = self.lock();
            if state.ended.is_some() {
                return;
            }
            state.ended = Some(how.clone());
            state.progress.clear();
            std::mem::take(&mut state.pending)
        };
        for (_, reply) in pending {
            let _ = reply.send(Reply::Gone(how.clone()));
        }
    }

    fn deliver(&self, id: &Value, reply: Reply) {
        let waiting = id.as_u64().and_then(|id| {
            let mut state = self.lock();
            state.progress.remove(&id);
            state.pending.remove(&id)
        });
        match waiting {
            Some(waiting) => {
                let _ = waiting.send(reply);
            }
            None => self.say(&format!(
                "discarded a response for the id {id}, which no request is waiting for"
            )),
        }
    }

    fn progress(&self, params: Option<&Value>) {
        let Some(params) = params.and_then(Value::as_object) else {
            return;
        };
        let Some(token) = params.get("progressToken").and_then(Value::as_u64) else {
            return;
        };
        let Some(progress) = params.get("progress").filter(|value| value.is_number()) else {
            self.say("discarded a progress notification without a numeric progress");
            return;
        };
        let sink = self.lock().progress.get(&token).cloned();
        let Some(sink) = sink else { return };
        let mut delta = json!({"progress": progress});
        if let Some(total) = params.get("total").filter(|value| value.is_number()) {
            delta["total"] = total.clone();
        }
        if let Some(message) = params.get("message").and_then(Value::as_str) {
            delta["message"] = Value::String(message.to_owned());
        }
        sink.send(delta);
    }

    fn log_message(&self, params: Option<&Value>) {
        let params = params.and_then(Value::as_object);
        let level = params
            .and_then(|params| params.get("level"))
            .and_then(Value::as_str)
            .unwrap_or("info");
        let logger = params
            .and_then(|params| params.get("logger"))
            .and_then(Value::as_str)
            .map(|logger| format!(" {logger}"))
            .unwrap_or_default();
        let data = params
            .and_then(|params| params.get("data"))
            .map(|data| match data {
                Value::String(text) => text.clone(),
                other => other.to_string(),
            })
            .unwrap_or_default();
        let data = crate::content::cut(&data, process::STDERR_LINE_BYTES);
        self.say(&format!("log {level}{logger}: {data}"));
    }
}

/// The controls of the task that owns the process.
#[derive(Default)]
struct Controls {
    close_input: Notify,
    terminate: Notify,
    kill: Notify,
}

/// A running server process and its connection.
pub(crate) struct Connection {
    shared: Arc<Shared>,
    outbox: mpsc::UnboundedSender<String>,
    controls: Arc<Controls>,
    supervisor: tokio::sync::Mutex<Option<JoinHandle<()>>>,
    pid: Option<u32>,
}

impl Connection {
    /// Start the process and the tasks that serve its streams. `grace` is how long a server that
    /// closed its output has to exit before it is terminated.
    pub fn start(
        launch: &Launch,
        label: String,
        diagnostics: Option<Diagnostics>,
        grace: Duration,
    ) -> Result<Arc<Self>, String> {
        let mut child = launch.spawn()?;
        let pid = child.id();
        let stdin = child
            .stdin
            .take()
            .ok_or("the standard input is not piped")?;
        let stdout = child
            .stdout
            .take()
            .ok_or("the standard output is not piped")?;
        let stderr = child.stderr.take();
        let shared = Arc::new(Shared {
            label,
            diagnostics,
            state: Mutex::new(State {
                next_id: 1,
                pending: HashMap::new(),
                progress: HashMap::new(),
                ended: None,
                batches: false,
            }),
        });
        let stderr = stderr.map(|stderr| {
            let shared = shared.clone();
            tokio::spawn(async move {
                process::pass_stderr(stderr, |line| shared.say(&format!("stderr: {line}"))).await;
            })
        });
        let controls = Arc::new(Controls::default());
        let (outbox, queue) = mpsc::unbounded_channel::<String>();
        tokio::spawn(write(stdin, queue, controls.clone()));
        let supervisor = tokio::spawn(supervise(
            child,
            stdout,
            stderr,
            shared.clone(),
            outbox.clone(),
            controls.clone(),
            grace,
        ));
        Ok(Arc::new(Self {
            shared,
            outbox,
            controls,
            supervisor: tokio::sync::Mutex::new(Some(supervisor)),
            pid,
        }))
    }

    /// The process ID of the server (or of its launcher, which executes it in its place).
    pub fn pid(&self) -> Option<u32> {
        self.pid
    }

    /// Why the connection ended, once it has.
    pub fn ended(&self) -> Option<Ended> {
        self.shared.lock().ended.clone()
    }

    /// Accept JSON arrays of messages from now on (a session of MCP 2025-03-26).
    pub fn accept_batches(&self) {
        self.shared.lock().batches = true;
    }

    /// Send a request. With `progress`, the request asks for progress notifications
    /// (`_meta.progressToken`, which is the request's id) and they go to `progress`. Fails when
    /// the connection has ended: the request was not sent.
    pub fn call(
        &self,
        method: &str,
        mut params: Map<String, Value>,
        progress: Option<DeltaSink>,
    ) -> Result<Call, Ended> {
        let (sender, reply) = oneshot::channel();
        let id = {
            let mut state = self.shared.lock();
            if let Some(ended) = &state.ended {
                return Err(ended.clone());
            }
            let id = state.next_id;
            state.next_id += 1;
            state.pending.insert(id, sender);
            if let Some(progress) = progress {
                state.progress.insert(id, progress);
                let meta = params
                    .entry("_meta")
                    .or_insert_with(|| Value::Object(Map::new()));
                if let Value::Object(meta) = meta {
                    meta.insert("progressToken".to_owned(), Value::from(id));
                }
            }
            id
        };
        let _ = self.outbox.send(jsonrpc::request(id, method, params));
        Ok(Call { id, reply })
    }

    /// Send a notification.
    pub fn notify(&self, method: &str, params: Option<Map<String, Value>>) {
        if self.ended().is_none() {
            let _ = self.outbox.send(jsonrpc::notification(method, params));
        }
    }

    /// Give up on the request `id`: a response that arrives later is discarded. When it was
    /// still waiting, the server is told with `notifications/cancelled`.
    pub fn cancel(&self, id: u64, reason: &str) {
        let waiting = {
            let mut state = self.shared.lock();
            state.progress.remove(&id);
            state.pending.remove(&id).is_some() && state.ended.is_none()
        };
        if waiting {
            let mut params = Map::new();
            params.insert("requestId".to_owned(), Value::from(id));
            params.insert("reason".to_owned(), Value::String(reason.to_owned()));
            let _ = self.outbox.send(jsonrpc::notification(
                "notifications/cancelled",
                Some(params),
            ));
        }
    }

    /// Forget the request `id` without telling the server (it was answered, or the connection
    /// ended).
    pub fn forget(&self, id: u64) {
        let mut state = self.shared.lock();
        state.progress.remove(&id);
        state.pending.remove(&id);
    }

    /// Stop the server the way MCP prescribes for stdio: close its input, give it `grace` to
    /// exit, then SIGTERM its process group, then after another `grace` SIGKILL. Requests in
    /// flight fail with [`Ended::Stopped`]. Returns once the process is reaped.
    pub async fn stop(&self, grace: Duration) {
        self.shared.end(Ended::Stopped);
        self.controls.close_input.notify_one();
        let Some(mut supervisor) = self.supervisor.lock().await.take() else {
            return;
        };
        if tokio::time::timeout(grace, &mut supervisor).await.is_ok() {
            return;
        }
        self.controls.terminate.notify_one();
        if tokio::time::timeout(grace, &mut supervisor).await.is_ok() {
            return;
        }
        self.controls.kill.notify_one();
        let _ = supervisor.await;
    }

    /// Kill the server at once.
    pub async fn kill(&self) {
        self.shared.end(Ended::Stopped);
        self.controls.kill.notify_one();
        if let Some(supervisor) = self.supervisor.lock().await.take() {
            let _ = supervisor.await;
        }
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        // Nothing can use the server any more: end it. The supervisor reaps it and kills its
        // group.
        self.shared.end(Ended::Stopped);
        self.controls.kill.notify_one();
    }
}

/// Write queued lines to the server's input until it is closed.
async fn write(
    mut stdin: tokio::process::ChildStdin,
    mut queue: mpsc::UnboundedReceiver<String>,
    controls: Arc<Controls>,
) {
    loop {
        let line = tokio::select! {
            line = queue.recv() => line,
            () = controls.close_input.notified() => None,
        };
        let Some(line) = line else { break };
        if stdin.write_all(line.as_bytes()).await.is_err() || stdin.flush().await.is_err() {
            break;
        }
    }
    // Dropping stdin closes the server's input.
}

/// How long the supervisor waits, once the server is gone, for the rest of its standard error.
const STDERR_FLUSH: Duration = Duration::from_millis(500);

async fn supervise(
    mut child: Child,
    stdout: ChildStdout,
    stderr: Option<JoinHandle<()>>,
    shared: Arc<Shared>,
    outbox: mpsc::UnboundedSender<String>,
    controls: Arc<Controls>,
    grace: Duration,
) {
    let mut guard = GroupGuard(child.id());
    let killed = read(stdout, &shared, &outbox, &controls, child.id()).await;
    if killed {
        process::kill(&mut child).await;
    } else {
        wind_down(&mut child, &shared, &controls, grace).await;
    }
    guard.0 = None;
    if let Some(stderr) = stderr {
        let _ = tokio::time::timeout(STDERR_FLUSH, stderr).await;
    }
}

/// Read the server's output until it ends or the server must be killed; true when it must.
async fn read(
    mut stdout: ChildStdout,
    shared: &Shared,
    outbox: &mpsc::UnboundedSender<String>,
    controls: &Controls,
    pid: Option<u32>,
) -> bool {
    let mut buffer = LineBuffer::new();
    let mut chunk = vec![0u8; 64 * 1024];
    loop {
        let read = tokio::select! {
            read = stdout.read(&mut chunk) => read,
            () = controls.terminate.notified() => {
                process::signal_group(pid, Signal::Terminate);
                continue;
            }
            () = controls.kill.notified() => {
                shared.end(Ended::Stopped);
                return true;
            }
        };
        let count = match read {
            Ok(0) | Err(_) => break,
            Ok(count) => count,
        };
        buffer.push(&chunk[..count]);
        while let Some(line) = buffer.next_line() {
            if let Err(reason) = receive(line, shared, outbox) {
                shared.say(&format!(
                    "wrote output that is not a JSON-RPC message ({reason}); its requests fail and it is stopped"
                ));
                shared.end(Ended::Fault(reason));
                return true;
            }
        }
    }
    if !buffer.into_remainder().is_empty() {
        shared.say("ended its output in the middle of a line");
    }
    shared.end(Ended::Exited);
    false
}

/// Handle one line. `Err` is a fault of the connection.
fn receive(
    line: Result<Vec<u8>, LineError>,
    shared: &Shared,
    outbox: &mpsc::UnboundedSender<String>,
) -> Result<(), String> {
    let line = line.map_err(|error| error.to_string())?;
    if line.iter().all(u8::is_ascii_whitespace) {
        return Ok(());
    }
    let value: Value =
        serde_json::from_slice(&line).map_err(|error| format!("not JSON: {error}"))?;
    match value {
        Value::Array(messages) => {
            if !shared.lock().batches {
                return Err("a JSON array; batches exist only in MCP 2025-03-26".to_owned());
            }
            if messages.is_empty() {
                return Err("an empty batch".to_owned());
            }
            for message in messages {
                handle(jsonrpc::classify(message)?, shared, outbox);
            }
            Ok(())
        }
        value => {
            handle(jsonrpc::classify(value)?, shared, outbox);
            Ok(())
        }
    }
}

fn handle(message: Incoming, shared: &Shared, outbox: &mpsc::UnboundedSender<String>) {
    match message {
        Incoming::Response { id, outcome } => {
            let reply = match outcome {
                Ok(result) => Reply::Result(result),
                Err(error) => Reply::Error(error),
            };
            shared.deliver(&id, reply);
        }
        Incoming::BadResponse { id, reason } => shared.deliver(&id, Reply::Malformed(reason)),
        Incoming::Request { id, method, .. } => {
            let line = if method == "ping" {
                jsonrpc::response(&id, json!({}))
            } else {
                shared.say(&format!(
                    "sent the request {method:?}, which this client does not serve"
                ));
                jsonrpc::error_response(
                    &id,
                    jsonrpc::METHOD_NOT_FOUND,
                    &format!("the client does not serve {method}"),
                )
            };
            let _ = outbox.send(line);
        }
        Incoming::Notification { method, params } => match method.as_str() {
            "notifications/progress" => shared.progress(params.as_ref()),
            "notifications/message" => shared.log_message(params.as_ref()),
            _ => {}
        },
    }
}

/// The server closed its output: give it `grace` to exit, then SIGTERM, then SIGKILL. Whatever
/// is left of its process group is killed once it has exited.
async fn wind_down(child: &mut Child, shared: &Shared, controls: &Controls, grace: Duration) {
    let group = child.id();
    let mut terminated = false;
    loop {
        tokio::select! {
            () = process::exited(child) => {
                // The group of the server is still reserved while it is not reaped: kill what is
                // left of it first, then reap.
                process::signal_group(group, Signal::Kill);
                if let Ok(status) = child.wait().await {
                    shared.say(&format!("exited: {status}"));
                }
                return;
            }
            () = controls.terminate.notified(), if !terminated => {
                process::signal_group(group, Signal::Terminate);
                terminated = true;
            }
            () = controls.kill.notified() => break,
            () = tokio::time::sleep(grace) => {
                if terminated {
                    break;
                }
                process::signal_group(group, Signal::Terminate);
                terminated = true;
            }
        }
    }
    shared.say("did not exit after closing its output; it is killed");
    process::kill(child).await;
}
