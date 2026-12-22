//! The `http` transport of the Rust runner (protocol section 11).
//!
//! The runtime runs as a process serving its HTTP endpoint only (`--http 127.0.0.1:0`), with the
//! runner's principals and tokens generated for the scenario ([`Server`]). The host side stays
//! the pipe host of [`crate::peer`], unchanged: a [`Bridge`] sits between it and the endpoint and
//! speaks the pipe protocol to it. A host operation line becomes the HTTP request of section 11.4
//! and its answer a reply line; `subscribe` becomes an event stream (section 11.5), reconnected
//! with `Last-Event-ID`, whose events become `event` notifications and whose end after the run's
//! final event an `end` notification; `hello` becomes the announcement of the remote worker
//! `conformance-host` (section 11.6), whose leased requests become request lines, and whose
//! replies and deltas the host writes go to their leases. So every reply, event and request is
//! still classified and validated by the pipe host as section 2.7 requires, and an answer
//! outside the protocol (another status, a body that is not JSON, a code of another status) is a
//! problem of the scenario. The client is a minimal HTTP/1.1 client of its own over
//! `std::net`: one connection per request, `Connection: close`, `Content-Length` or chunked
//! bodies.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};

use crate::peer::{lock, CallError, Host, KINDS};

/// The remote worker name the host announces.
pub const HOST_WORKER: &str = "conformance-host";

/// How long a request may take beyond the wait it asks for.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// How long an event stream may be silent before it is taken to be dead (section 11.5).
const STREAM_SILENCE: Duration = Duration::from_millis(reins_protocol::http::STREAM_SILENCE_MS);

/// How long an event stream keeps trying to reconnect.
const RECONNECT_TIMEOUT: Duration = Duration::from_secs(60);

/// The run's final event types, after which an event stream ends.
const FINAL_EVENTS: [&str; 3] = ["run.completed", "run.failed", "run.cancelled"];

/// A principal of the runtime's `http.principals` settings.
pub struct Principal {
    pub name: &'static str,
    pub host: bool,
    pub workers: Vec<String>,
    pub act_for_others: bool,
    pub process_workers: bool,
    /// `"runs": "own"`: the principal reaches only the runs it started (section 11.2, revision
    /// 1.4).
    pub own_runs: bool,
}

/// An obviously fake token of the test: random, never written anywhere but the token file the
/// settings name.
pub fn new_token() -> String {
    let mut bytes = [0u8; 28];
    getrandom::fill(&mut bytes).expect("the operating system's random source");
    let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    format!("test-token-{hex}")
}

/// A runtime process serving HTTP on a loopback port.
pub struct Server {
    runtime: PathBuf,
    dir: PathBuf,
    cwd: PathBuf,
    args: Vec<String>,
    tokens: HashMap<String, String>,
    child: Mutex<Option<Child>>,
    address: Mutex<String>,
}

impl Server {
    /// Write the settings and token files under `dir` and start the runtime in `cwd`.
    pub fn start(
        runtime: &Path,
        dir: &Path,
        cwd: &Path,
        args: &[String],
        principals: &[Principal],
        http: Value,
    ) -> Result<Server, String> {
        std::fs::create_dir_all(dir).map_err(|error| format!("{}: {error}", dir.display()))?;
        let mut tokens = HashMap::new();
        let mut entries = Map::new();
        for principal in principals {
            let token = new_token();
            let path = dir.join(format!("{}.token", principal.name));
            write_private(&path, &format!("{token}\n"))?;
            tokens.insert(principal.name.to_owned(), token);
            let mut entry = json!({"tokens": [{"file": path}]});
            if principal.host {
                entry["host"] = json!(true);
            }
            if !principal.workers.is_empty() {
                entry["workers"] = json!(principal.workers);
            }
            if principal.act_for_others {
                entry["act_for_others"] = json!(true);
            }
            if principal.process_workers {
                entry["process_workers"] = json!(true);
            }
            if principal.own_runs {
                entry["runs"] = json!("own");
            }
            entries.insert(principal.name.to_owned(), entry);
        }
        let mut settings_http = json!({"principals": entries});
        for (key, value) in http.as_object().cloned().unwrap_or_default() {
            settings_http[key] = value;
        }
        let settings = json!({"http": settings_http});
        write_private(
            &dir.join("settings.json"),
            &serde_json::to_string_pretty(&settings).expect("settings serialize"),
        )?;
        let server = Server {
            runtime: runtime.to_owned(),
            dir: dir.to_owned(),
            cwd: cwd.to_owned(),
            args: args.to_vec(),
            tokens,
            child: Mutex::new(None),
            address: Mutex::new(String::new()),
        };
        server.launch("127.0.0.1:0")?;
        Ok(server)
    }

    /// The token of a principal.
    pub fn token(&self, principal: &str) -> String {
        self.tokens.get(principal).cloned().unwrap_or_default()
    }

    /// `host:port` of the endpoint.
    pub fn address(&self) -> String {
        lock(&self.address).clone()
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn address_file(&self) -> PathBuf {
        self.dir.join("address")
    }

    fn stderr_file(&self) -> PathBuf {
        self.dir.join("stderr.log")
    }

    /// The end of what the runtime wrote on standard error.
    pub fn stderr(&self) -> String {
        let text = std::fs::read(self.stderr_file()).unwrap_or_default();
        let text = String::from_utf8_lossy(&text);
        let start = text.len().saturating_sub(2000);
        let start = (start..text.len())
            .find(|index| text.is_char_boundary(*index))
            .unwrap_or(0);
        text[start..].trim().to_owned()
    }

    fn launch(&self, listen: &str) -> Result<(), String> {
        let _ = std::fs::remove_file(self.address_file());
        let stderr = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.stderr_file())
            .map_err(|error| format!("the runtime's standard error: {error}"))?;
        let mut command = Command::new(&self.runtime);
        // Windows has no SIGTERM: there the runtime also serves its standard input, on which
        // nobody says hello, and closing it is how `stop` asks it to end.
        if cfg!(windows) {
            command.arg("--stdio").stdin(Stdio::piped());
        } else {
            command.stdin(Stdio::null());
        }
        let mut child = command
            .arg("--settings")
            .arg(self.dir.join("settings.json"))
            .args(["--http", listen, "--http-address-file"])
            .arg(self.address_file())
            .args(&self.args)
            .current_dir(&self.cwd)
            .stdout(Stdio::null())
            .stderr(stderr)
            .spawn()
            .map_err(|error| format!("starting {}: {error}", self.runtime.display()))?;
        let deadline = Instant::now() + Duration::from_secs(30);
        while Instant::now() < deadline {
            let text = std::fs::read_to_string(self.address_file()).unwrap_or_default();
            if text.ends_with('\n') {
                *lock(&self.address) = text.trim().to_owned();
                *lock(&self.child) = Some(child);
                return Ok(());
            }
            if let Ok(Some(status)) = child.try_wait() {
                return Err(format!(
                    "the runtime exited with {status} before it listened: {}",
                    self.stderr()
                ));
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = child.kill();
        let _ = child.wait();
        Err(format!(
            "the runtime did not write its address within 30 s: {}",
            self.stderr()
        ))
    }

    /// Kill the runtime (SIGKILL), as a crash would.
    pub fn kill(&self) {
        if let Some(mut child) = lock(&self.child).take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    /// SIGTERM (on Windows the end of the input), then wait for the runtime to exit (it must,
    /// with status 0); the exit code.
    pub fn stop(&self) -> Result<Option<i32>, String> {
        let Some(mut child) = lock(&self.child).take() else {
            return Ok(Some(0));
        };
        if child.stdin.take().is_none() {
            let _ = Command::new("kill")
                .args(["-TERM", &child.id().to_string()])
                .status();
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            match child.try_wait() {
                Ok(Some(status)) => return Ok(status.code()),
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err("the runtime did not exit within 10 s of being asked to".into());
                }
            }
        }
    }

    /// Start the runtime again on the same address, store and arguments.
    pub fn restart(&self) -> Result<(), String> {
        self.kill();
        let address = self.address();
        let mut problem = String::new();
        for _ in 0..50 {
            match self.launch(&address) {
                Ok(()) => return Ok(()),
                Err(error) => {
                    problem = error;
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        }
        Err(format!("the runtime did not start again: {problem}"))
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.kill();
    }
}

fn write_private(path: &Path, text: &str) -> Result<(), String> {
    let mut options = std::fs::OpenOptions::new();
    options.create(true).truncate(true).write(true);
    // Readable by its owner only where modes exist; elsewhere the scratch directory of the test
    // is the only protection, as for every other file of the scenario.
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options
        .open(path)
        .and_then(|mut file| file.write_all(text.as_bytes()))
        .map_err(|error| format!("{}: {error}", path.display()))
}

/// A remote worker process of a scenario (`remote_workers`): it gets the endpoint in
/// `REINS_URL`, a file with the token of the principal `conformance-workers` in
/// `REINS_TOKEN_FILE` and its name in `REINS_WORKER`, and prints `ready` once announced.
pub struct RemoteWorker {
    child: Child,
}

impl RemoteWorker {
    pub fn start(name: &str, spec: &Value, server: &Server) -> Result<RemoteWorker, String> {
        let token_file = server.dir().join(format!("worker-{name}.token"));
        write_private(
            &token_file,
            &format!("{}\n", server.token("conformance-workers")),
        )?;
        let command: Vec<String> = spec["command"]
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .map(|item| {
                        item.as_str()
                            .map_or_else(|| item.to_string(), str::to_owned)
                    })
                    .collect()
            })
            .unwrap_or_default();
        let (program, arguments) = command
            .split_first()
            .ok_or_else(|| format!("the remote worker {name} has no command"))?;
        let mut process = Command::new(program);
        process
            .args(arguments)
            .env("REINS_URL", format!("http://{}", server.address()))
            .env("REINS_TOKEN_FILE", &token_file)
            .env("REINS_WORKER", name)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (key, value) in spec["env"].as_object().cloned().unwrap_or_default() {
            process.env(
                key,
                value
                    .as_str()
                    .map_or_else(|| value.to_string(), str::to_owned),
            );
        }
        let mut child = process
            .spawn()
            .map_err(|error| format!("starting the remote worker {name}: {error}"))?;
        let stderr: Arc<Mutex<Vec<u8>>> = Arc::default();
        std::thread::spawn({
            let stderr = stderr.clone();
            let mut stream = child.stderr.take().expect("a piped stderr");
            move || {
                let mut chunk = [0u8; 4096];
                while let Ok(count) = stream.read(&mut chunk) {
                    if count == 0 {
                        break;
                    }
                    let mut buffer = lock(&stderr);
                    buffer.extend_from_slice(&chunk[..count]);
                    let excess = buffer.len().saturating_sub(8192);
                    buffer.drain(..excess);
                }
            }
        });
        let (ready, readiness) = std::sync::mpsc::channel();
        std::thread::spawn({
            let stdout = child.stdout.take().expect("a piped stdout");
            move || {
                let mut reader = BufReader::new(stdout);
                let mut line = String::new();
                let mut announced = false;
                loop {
                    line.clear();
                    match reader.read_line(&mut line) {
                        Ok(0) | Err(_) => break,
                        Ok(_) if !announced && line.trim() == "ready" => {
                            announced = true;
                            let _ = ready.send(true);
                        }
                        // What it writes after ready is read and dropped, so that it never
                        // blocks on a full pipe.
                        Ok(_) => {}
                    }
                }
                let _ = ready.send(false);
            }
        });
        let mut worker = RemoteWorker { child };
        match readiness.recv_timeout(Duration::from_secs(30)) {
            Ok(true) => Ok(worker),
            outcome => {
                std::thread::sleep(Duration::from_millis(100));
                worker.stop();
                let stderr = String::from_utf8_lossy(&lock(&stderr)).into_owned();
                Err(match outcome {
                    Ok(_) => format!(
                        "the remote worker {name} ended its output without printing ready: {stderr}"
                    ),
                    Err(_) => {
                        format!(
                            "the remote worker {name} did not print ready within 30 s: {stderr}"
                        )
                    }
                })
            }
        }
    }

    /// Kill the worker by its process ID. One that has already exited, whatever its status (the
    /// Python worker of `workers-remote-tools` exits during its last call), is only reaped.
    pub fn stop(&mut self) {
        if matches!(self.child.try_wait(), Ok(Some(_))) {
            return;
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

// ---------------------------------------------------------------------------------------------
// The client

/// The headers of an answer, in order: names as sent, values trimmed.
type Headers = Vec<(String, String)>;

/// One answer: its status, headers and whole body.
struct Answer {
    status: u16,
    headers: Headers,
    body: Vec<u8>,
}

fn header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
}

fn media_type(headers: &[(String, String)]) -> String {
    header(headers, "content-type")
        .unwrap_or_default()
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
}

/// `Retry-After` in seconds, as a duration of at least one second.
fn retry_after(headers: &[(String, String)]) -> Option<Duration> {
    header(headers, "retry-after")
        .and_then(|value| value.trim().parse::<u64>().ok())
        .map(|seconds| Duration::from_secs(seconds.max(1)))
}

/// Sockets in flight, shut down when the bridge stops.
#[derive(Default)]
struct Sockets {
    next: AtomicU64,
    open: Mutex<HashMap<u64, TcpStream>>,
    closed: AtomicBool,
}

struct SocketGuard<'a> {
    sockets: &'a Sockets,
    id: u64,
}

impl Drop for SocketGuard<'_> {
    fn drop(&mut self) {
        lock(&self.sockets.open).remove(&self.id);
    }
}

impl Sockets {
    fn track(&self, stream: &TcpStream) -> Result<SocketGuard<'_>, String> {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let clone = stream
            .try_clone()
            .map_err(|error| format!("a socket: {error}"))?;
        let mut open = lock(&self.open);
        if self.closed.load(Ordering::SeqCst) {
            return Err("the connection is closed".into());
        }
        open.insert(id, clone);
        Ok(SocketGuard { sockets: self, id })
    }

    fn close(&self) {
        let open = {
            let mut open = lock(&self.open);
            self.closed.store(true, Ordering::SeqCst);
            std::mem::take(&mut *open)
        };
        for stream in open.values() {
            let _ = stream.shutdown(Shutdown::Both);
        }
    }
}

/// A request to send.
struct Request<'a> {
    method: &'a str,
    target: String,
    body: Option<Vec<u8>>,
    accept: &'a str,
    last_event_id: Option<u64>,
}

/// An open connection, positioned at the body of the answer.
struct Opened<'a> {
    /// Removes the connection from the sockets that a stop shuts down.
    _guard: SocketGuard<'a>,
    reader: BufReader<TcpStream>,
    status: u16,
    headers: Vec<(String, String)>,
}

/// Open a connection (which a close of `sockets` shuts down), send the request and read the
/// status line and headers.
fn open<'a>(
    sockets: &'a Sockets,
    address: &str,
    token: &str,
    request: &Request<'_>,
    timeout: Duration,
) -> Result<Opened<'a>, String> {
    let socket: SocketAddr = address
        .parse()
        .map_err(|error| format!("the address {address}: {error}"))?;
    let mut stream = TcpStream::connect_timeout(&socket, Duration::from_secs(5))
        .map_err(|error| format!("connecting to {address}: {error}"))?;
    let guard = sockets.track(&stream)?;
    stream
        .set_read_timeout(Some(timeout))
        .map_err(|error| format!("a socket: {error}"))?;
    let mut head = format!(
        "{} {} HTTP/1.1\r\nHost: {address}\r\nAuthorization: Bearer {token}\r\nAccept: {}\r\nConnection: close\r\n",
        request.method, request.target, request.accept
    );
    if let Some(id) = request.last_event_id {
        head.push_str(&format!("Last-Event-ID: {id}\r\n"));
    }
    if let Some(body) = &request.body {
        head.push_str(&format!(
            "Content-Type: application/json\r\nContent-Length: {}\r\n",
            body.len()
        ));
    }
    head.push_str("\r\n");
    let mut bytes = head.into_bytes();
    if let Some(body) = &request.body {
        bytes.extend_from_slice(body);
    }
    stream
        .write_all(&bytes)
        .and_then(|()| stream.flush())
        .map_err(|error| format!("sending {} {}: {error}", request.method, request.target))?;
    let mut reader = BufReader::new(
        stream
            .try_clone()
            .map_err(|error| format!("a socket: {error}"))?,
    );
    let mut line = String::new();
    reader
        .read_line(&mut line)
        .map_err(|error| format!("reading the answer: {error}"))?;
    let mut parts = line.split_whitespace();
    let status = match (parts.next(), parts.next()) {
        (Some(version), Some(status)) if version.starts_with("HTTP/1.") => status
            .parse::<u16>()
            .map_err(|_| format!("a malformed status line {line:?}"))?,
        _ => return Err(format!("a malformed status line {line:?}")),
    };
    let mut headers = Vec::new();
    loop {
        line.clear();
        reader
            .read_line(&mut line)
            .map_err(|error| format!("reading the answer's headers: {error}"))?;
        let text = line.trim_end_matches(['\r', '\n']);
        if text.is_empty() {
            break;
        }
        let (name, value) = text
            .split_once(':')
            .ok_or_else(|| format!("a malformed header line {text:?}"))?;
        headers.push((name.trim().to_owned(), value.trim().to_owned()));
    }
    Ok(Opened {
        _guard: guard,
        reader,
        status,
        headers,
    })
}

/// Read a whole body: chunked, by `Content-Length`, or to the end of the connection.
fn read_body(
    reader: &mut BufReader<TcpStream>,
    headers: &[(String, String)],
) -> Result<Vec<u8>, String> {
    let limit = reins_protocol::http::MAX_BODY_BYTES + 1024;
    let mut body = Vec::new();
    if header(headers, "transfer-encoding")
        .is_some_and(|value| value.eq_ignore_ascii_case("chunked"))
    {
        loop {
            let mut line = String::new();
            reader
                .read_line(&mut line)
                .map_err(|error| format!("reading a chunk: {error}"))?;
            let size = usize::from_str_radix(line.trim().split(';').next().unwrap_or("x"), 16)
                .map_err(|_| format!("a malformed chunk size {line:?}"))?;
            if size == 0 {
                // The trailer section, then the end.
                loop {
                    line.clear();
                    match reader.read_line(&mut line) {
                        Ok(0) => break,
                        Ok(_) if line.trim().is_empty() => break,
                        Ok(_) => {}
                        Err(error) => return Err(format!("reading the trailer: {error}")),
                    }
                }
                return Ok(body);
            }
            if body.len() + size > limit {
                return Err("the answer is too long".into());
            }
            let start = body.len();
            body.resize(start + size, 0);
            reader
                .read_exact(&mut body[start..])
                .map_err(|error| format!("reading a chunk: {error}"))?;
            line.clear();
            reader
                .read_line(&mut line)
                .map_err(|error| format!("reading a chunk: {error}"))?;
        }
    }
    if let Some(length) = header(headers, "content-length") {
        let length: usize = length
            .trim()
            .parse()
            .map_err(|_| format!("a malformed Content-Length {length:?}"))?;
        if length > limit {
            return Err("the answer is too long".into());
        }
        body.resize(length, 0);
        reader.read_exact(&mut body).map_err(|error| {
            format!("the connection closed before the end of the body: {error}")
        })?;
        return Ok(body);
    }
    reader
        .take(limit as u64)
        .read_to_end(&mut body)
        .map_err(|error| format!("reading the body: {error}"))?;
    Ok(body)
}

/// One whole exchange.
fn exchange(
    sockets: &Sockets,
    address: &str,
    token: &str,
    request: &Request<'_>,
    timeout: Duration,
) -> Result<Answer, String> {
    let mut opened = open(sockets, address, token, request, timeout)?;
    let body = read_body(&mut opened.reader, &opened.headers)?;
    Ok(Answer {
        status: opened.status,
        headers: opened.headers,
        body,
    })
}

/// The HTTP status of an error code (section 11.3).
fn status_of(code: &str) -> u16 {
    serde_json::from_value::<reins_protocol::ErrorCode>(json!(code))
        .map(|code| code.http_status())
        .unwrap_or(500)
}

/// Classify an answer (section 11.3): the body of a 200 (`None` for a 204), the protocol error
/// of an error status, or a transport failure for anything else.
fn classify(what: &str, answer: &Answer) -> Result<Option<Value>, CallError> {
    let broken = |reason: String| CallError::Broken(format!("{what}: {reason}"));
    match answer.status {
        204 if answer.body.is_empty() => Ok(None),
        200 => {
            if media_type(&answer.headers) != "application/json" {
                return Err(broken(format!(
                    "a 200 answer of type {:?}",
                    header(&answer.headers, "content-type")
                )));
            }
            serde_json::from_slice(&answer.body)
                .map(Some)
                .map_err(|error| broken(format!("the body of a 200 answer is not JSON: {error}")))
        }
        status if reins_protocol::http::STATUSES.contains(&status) && status >= 400 => {
            if media_type(&answer.headers) != "application/json" {
                return Err(broken(format!("HTTP {status} without a protocol body")));
            }
            let body: Value = serde_json::from_slice(&answer.body)
                .map_err(|error| broken(format!("the error body is not JSON: {error}")))?;
            let error = body
                .get("error")
                .filter(|error| error["code"].is_string() && error["message"].is_string())
                .ok_or_else(|| {
                    broken(format!(
                        "HTTP {status} with a body that is not an ErrorBody: {body}"
                    ))
                })?;
            let code = error["code"].as_str().unwrap_or_default();
            if status_of(code) != status {
                return Err(broken(format!(
                    "HTTP {status} carries the code {code}, whose status is {}",
                    status_of(code)
                )));
            }
            Err(CallError::Protocol(error.clone()))
        }
        status => Err(broken(format!(
            "HTTP {status} is not an answer of the protocol"
        ))),
    }
}

/// Percent-encode a path parameter (section 11.3); a segment made only of dots is encoded
/// completely, so that nothing on the way takes it for `.` or `..`.
fn segment(value: &str) -> String {
    reins_protocol::http::encode_path_segment(value)
}

fn text_of(value: &Value) -> String {
    value
        .as_str()
        .map_or_else(|| value.to_string(), str::to_owned)
}

/// The HTTP request of a host operation (section 11.4): method, target, body and the wait it
/// asks for.
fn host_request(
    op: &str,
    params: &Value,
) -> Result<(&'static str, String, Option<Value>, u64), String> {
    let mut rest = params.as_object().cloned().unwrap_or_default();
    let run = rest
        .remove("run")
        .map(|run| text_of(&run))
        .unwrap_or_default();
    let run_path = format!("/v1/runs/{}", segment(&run));
    match op {
        "start" => Ok(("POST", "/v1/runs".into(), Some(params.clone()), 0)),
        "events" | "result" | "artifact" => {
            let mut path = format!("{run_path}/{op}");
            if op == "artifact" {
                let reference = rest
                    .remove("ref")
                    .map(|value| text_of(&value))
                    .unwrap_or_default();
                path = format!("{run_path}/artifacts/{}", segment(&reference));
            }
            let mut query = Vec::new();
            let mut wait = 0;
            for name in ["after", "limit", "wait_ms", "offset"] {
                if let Some(value) = rest.remove(name) {
                    if name == "wait_ms" {
                        wait = value.as_u64().unwrap_or(0);
                    }
                    query.push(format!("{name}={}", segment(&text_of(&value))));
                }
            }
            if !rest.is_empty() {
                let names: Vec<&String> = rest.keys().collect();
                return Err(format!(
                    "the members {names:?} of {op} have no place in its HTTP request"
                ));
            }
            if !query.is_empty() {
                path = format!("{path}?{}", query.join("&"));
            }
            Ok(("GET", path, None, wait))
        }
        "resolve" => {
            let request = rest
                .remove("request")
                .map(|value| text_of(&value))
                .unwrap_or_default();
            Ok((
                "POST",
                format!("{run_path}/requests/{}/resolve", segment(&request)),
                Some(Value::Object(rest)),
                0,
            ))
        }
        "signal" | "cancel" | "resume" => Ok((
            "POST",
            format!("{run_path}/{op}"),
            Some(Value::Object(rest)),
            0,
        )),
        other => Err(format!("the operation {other} has no HTTP request")),
    }
}

// ---------------------------------------------------------------------------------------------
// The bridge

/// An event stream of a subscription.
struct Stream {
    stopped: AtomicBool,
    sockets: Sockets,
}

/// A leased request. The pipe host handles it under its lease ID, which is unique where request
/// IDs are not (call IDs are unique within a run only); what is posted to the lease carries the
/// request's own `id`.
struct Held {
    lease: String,
    /// The `id` of the leased request.
    request: String,
    /// Its run.
    run: String,
    replied: AtomicBool,
    ended: AtomicBool,
    /// When the lease would expire, as the last lease or renewal said: until then a step that
    /// fails with a transport failure is sent again (section 11.6, `durable_leases`).
    expires: Mutex<Instant>,
}

/// The shortest lease the suite works with (conformance/README.md, "Leases"): a runner that stands
/// still for longer than a lease is called a second time, which the counts of `calls` would take
/// for a fault.
const SHORTEST_LEASE: Duration = Duration::from_secs(10);

/// The first and the longest pause before a step of a lease is sent again after a transport
/// failure (the runtime is restarting, for instance).
const RESEND_FIRST: Duration = Duration::from_millis(50);
const RESEND_MOST: Duration = Duration::from_secs(1);

/// The pauses before a step of a lease is sent again: [`RESEND_FIRST`], doubled each time up to
/// [`RESEND_MOST`].
struct Backoff(Duration);

impl Backoff {
    fn new() -> Backoff {
        Backoff(RESEND_FIRST)
    }

    fn next(&mut self) -> Duration {
        let pause = self.0;
        self.0 = (pause * 2).min(RESEND_MOST);
        pause
    }
}

struct Shared {
    address: String,
    token: String,
    host: Arc<Host>,
    /// The remote worker the host serves as, when it serves anything.
    worker: Option<String>,
    to_peer: Mutex<Option<std::io::PipeWriter>>,
    sockets: Sockets,
    stopping: AtomicBool,
    /// The pipe host's `hello` params: its protocol range, name and capabilities, which every
    /// announcement repeats. What it provides is read from the host at each announcement
    /// ([`announce`]).
    hello: Mutex<Option<Value>>,
    leasing: AtomicBool,
    streams: Mutex<HashMap<String, Arc<Stream>>>,
    next_sub: AtomicU64,
    /// The held leases, by lease ID.
    held: Mutex<HashMap<String, Arc<Held>>>,
    /// The held leases, by run and request ID.
    requests: Mutex<HashMap<(String, String), Arc<Held>>>,
}

/// Speaks the pipe protocol to a [`crate::peer::Peer`] and HTTP to the endpoint.
pub struct Bridge {
    shared: Arc<Shared>,
}

impl Bridge {
    /// A bridge for the token, and the streams of the pipe host to connect to it: what the host
    /// reads and what it writes. With `worker`, `hello` announces what the host serves as that
    /// remote worker and its requests are leased.
    pub fn new(
        address: &str,
        token: &str,
        host: Arc<Host>,
        worker: Option<&str>,
    ) -> (Bridge, std::io::PipeReader, std::io::PipeWriter) {
        let (host_reader, bridge_writer) = std::io::pipe().expect("a pipe");
        let (bridge_reader, host_writer) = std::io::pipe().expect("a pipe");
        let shared = Arc::new(Shared {
            address: address.to_owned(),
            token: token.to_owned(),
            host,
            worker: worker.map(str::to_owned),
            to_peer: Mutex::new(Some(bridge_writer)),
            sockets: Sockets::default(),
            stopping: AtomicBool::new(false),
            hello: Mutex::new(None),
            leasing: AtomicBool::new(false),
            streams: Mutex::default(),
            next_sub: AtomicU64::new(0),
            held: Mutex::default(),
            requests: Mutex::default(),
        });
        std::thread::spawn({
            let shared = shared.clone();
            move || read_host(&shared, bridge_reader)
        });
        (Bridge { shared }, host_reader, host_writer)
    }

    /// Abort everything in flight and end the host's input.
    pub fn stop(&self) {
        stop(&self.shared);
    }
}

impl Drop for Bridge {
    fn drop(&mut self) {
        stop(&self.shared);
    }
}

fn stop(shared: &Shared) {
    shared.stopping.store(true, Ordering::SeqCst);
    shared.sockets.close();
    for stream in lock(&shared.streams).values() {
        stream.stopped.store(true, Ordering::SeqCst);
        stream.sockets.close();
    }
    for held in lock(&shared.held).values() {
        held.ended.store(true, Ordering::SeqCst);
    }
    lock(&shared.to_peer).take();
}

impl Shared {
    fn write(&self, message: &Value) {
        let mut line = message.to_string();
        line.push('\n');
        if let Some(writer) = lock(&self.to_peer).as_mut() {
            let _ = writer
                .write_all(line.as_bytes())
                .and_then(|()| writer.flush());
        }
    }

    fn reply(&self, id: &Value, outcome: Result<Value, CallError>, what: &str) {
        match outcome {
            Ok(result) => self.write(&json!({"v": 1, "id": id, "result": result})),
            Err(CallError::Protocol(error)) => {
                self.write(&json!({"v": 1, "id": id, "error": error}))
            }
            Err(CallError::Broken(reason)) => {
                if !self.stopping.load(Ordering::SeqCst) {
                    self.host
                        .problem(format!("{what}: a transport failure: {reason}"));
                }
                self.write(&json!({"v": 1, "id": id, "error": {"code": "internal",
                    "message": format!("a transport failure: {reason}")}}));
            }
        }
    }

    /// One request, classified; a request refused before it ran (`too_many_requests`) is sent
    /// again after its `Retry-After`, at most five times.
    fn call(
        &self,
        sockets: &Sockets,
        method: &str,
        target: String,
        body: Option<&Value>,
        wait_ms: u64,
    ) -> Result<(Option<Value>, Headers), CallError> {
        let what = format!("{method} {target}");
        let request = Request {
            method,
            target,
            body: body.map(|body| body.to_string().into_bytes()),
            accept: "application/json",
            last_event_id: None,
        };
        let timeout = Duration::from_millis(wait_ms) + REQUEST_TIMEOUT;
        let mut attempt = 0;
        loop {
            let answer = exchange(sockets, &self.address, &self.token, &request, timeout)
                .map_err(|reason| CallError::Broken(format!("{what}: {reason}")))?;
            match classify(&what, &answer) {
                Err(CallError::Protocol(error))
                    if attempt < 5
                        && error["code"] == "internal"
                        && error["retryable"] == true
                        && error["data"]["reason"] == "too_many_requests" =>
                {
                    attempt += 1;
                    std::thread::sleep(
                        retry_after(&answer.headers).unwrap_or(Duration::from_secs(1)),
                    );
                }
                outcome => return outcome.map(|value| (value, answer.headers)),
            }
        }
    }
}

/// Read what the pipe host writes: host operations, and the replies and deltas of leased
/// requests.
fn read_host(shared: &Arc<Shared>, reader: std::io::PipeReader) {
    let mut reader = BufReader::new(reader);
    let mut line = Vec::new();
    loop {
        line.clear();
        match reader.read_until(b'\n', &mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let Ok(message) = serde_json::from_slice::<Value>(&line) else {
            shared.host.problem(format!(
                "the host wrote a line that is not JSON: {}",
                String::from_utf8_lossy(&line)
            ));
            continue;
        };
        if let Some(op) = message.get("op").and_then(Value::as_str) {
            let op = op.to_owned();
            let shared = shared.clone();
            std::thread::spawn(move || host_operation(&shared, &op, &message));
        } else {
            served_output(shared, &message);
        }
    }
    stop(shared);
}

fn host_operation(shared: &Arc<Shared>, op: &str, message: &Value) {
    let id = &message["id"];
    let params = message.get("params").cloned().unwrap_or(json!({}));
    match op {
        "hello" => {
            let outcome = announce_from_hello(shared, &params);
            shared.reply(id, outcome, "hello");
        }
        "provide" => {
            // The binding's update of a remote worker (section 11.6, revision 1.4): announce
            // again with what the host serves now (the `provide` step changed it), and answer
            // with the `ProvideResult` of the announcement.
            let outcome = reannounce(shared);
            shared.reply(id, outcome, "provide");
        }
        "put_artifact" => {
            // A put of a leased invocation, named by its lease ID: the lease step
            // `artifact_put` (section 11.6, revision 1.4).
            let outcome = put_artifact(shared, &params);
            shared.reply(id, outcome, "put_artifact");
        }
        "subscribe" => subscribe(shared, id, &params),
        "unsubscribe" => {
            let sub = text_of(&params["sub"]);
            let stream = lock(&shared.streams).remove(&sub);
            // As on a pipe (protocol section 8.5), unsubscribing from a subscription that ended
            // already succeeds; one this bridge never issued is not_found.
            let issued = sub
                .strip_prefix("sse-")
                .and_then(|number| number.parse::<u64>().ok())
                .is_some_and(|number| {
                    number >= 1 && number <= shared.next_sub.load(Ordering::SeqCst)
                });
            let outcome = match stream {
                Some(stream) => {
                    stream.stopped.store(true, Ordering::SeqCst);
                    stream.sockets.close();
                    Ok(json!({}))
                }
                None if issued => Ok(json!({})),
                None => Err(CallError::Protocol(json!({"code": "not_found",
                    "message": format!("no subscription {sub:?} was issued"), "data": {"sub": sub}}))),
            };
            shared.reply(id, outcome, "unsubscribe");
        }
        _ => {
            let outcome = match host_request(op, &params) {
                Err(problem) => Err(CallError::Broken(problem)),
                Ok((method, target, body, wait)) => {
                    let body = match (op, body) {
                        ("start", Some(body)) => Some(rewrite_start(shared, body)),
                        (_, body) => body,
                    };
                    shared
                        .call(&shared.sockets, method, target, body.as_ref(), wait)
                        .and_then(|(value, _)| {
                            value.ok_or_else(|| {
                                CallError::Broken(format!(
                                    "{op}: HTTP 204 is not an answer of {op}"
                                ))
                            })
                        })
                }
            };
            shared.reply(id, outcome, op);
        }
    }
}

/// A controller of kind `host` that the host serves becomes the remote worker's, and `workers`
/// names the remote worker (section 11.6).
fn rewrite_start(shared: &Shared, mut body: Value) -> Value {
    let Some(worker) = &shared.worker else {
        return body;
    };
    if !shared.leasing.load(Ordering::SeqCst) {
        return body;
    }
    let Some(config) = body.get_mut("config").and_then(Value::as_object_mut) else {
        return body;
    };
    if let Some(controller) = config.get_mut("controller").and_then(Value::as_object_mut) {
        let served = controller.get("kind") == Some(&json!("host"))
            && controller
                .get("name")
                .and_then(Value::as_str)
                .is_some_and(|name| shared.host.serves("controllers", name));
        if served {
            controller.insert("kind".into(), json!("worker"));
            controller.insert("worker".into(), json!(worker));
        }
    }
    let workers = config.entry("workers").or_insert_with(|| json!({}));
    if let Some(workers) = workers.as_object_mut() {
        workers
            .entry(worker.clone())
            .or_insert_with(|| json!({"kind": "remote"}));
    }
    body
}

/// `hello` of the pipe host: the announcement of the remote worker; the answer is
/// `HostHelloResult`, as on a pipe. See [`announce`].
fn announce_from_hello(shared: &Arc<Shared>, params: &Value) -> Result<Value, CallError> {
    if shared.worker.is_none() {
        return Err(CallError::Protocol(json!({"code": "unsupported_op",
            "message": "there is no hello for hosts over HTTP (protocol section 11.1)", "data": {"op": "hello"}})));
    }
    *lock(&shared.hello) = Some(params.clone());
    let (answer, _) = announce(shared)?;
    start_leasing(shared);
    Ok(answer)
}

/// Once the remote worker serves something, lease its requests (eight long polls at a time).
fn start_leasing(shared: &Arc<Shared>) {
    let Some(worker) = shared.worker.clone() else {
        return;
    };
    if shared.host.announced_provides().is_empty() || shared.leasing.swap(true, Ordering::SeqCst) {
        return;
    }
    for _ in 0..8 {
        let shared = shared.clone();
        let worker = worker.clone();
        std::thread::spawn(move || lease_loop(&shared, &worker));
    }
}

/// A `provide` of the pipe host: announce again; the answer is the `ProvideResult` of what the
/// worker now announces (all six kinds, each sorted).
fn reannounce(shared: &Arc<Shared>) -> Result<Value, CallError> {
    if shared.worker.is_none() || lock(&shared.hello).is_none() {
        return Err(CallError::Broken(
            "provide before the host's remote worker announced itself".into(),
        ));
    }
    let (_, provides) = announce(shared)?;
    start_leasing(shared);
    let mut result = Map::new();
    for kind in KINDS {
        let mut names: Vec<String> = provides
            .get(kind)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|item| item["name"].as_str().map(str::to_owned))
            .collect();
        names.sort();
        result.insert(kind.into(), json!(names));
    }
    Ok(json!({"provides": result}))
}

/// Announce the remote worker with what the host serves now (section 11.6). It offers the
/// pipe host's capabilities and the worker capability `durable_leases` (revision 1.4: it keeps
/// a lease's work through a restart of the runtime), `artifacts` when a tool it serves has
/// `puts`, `policies` when it serves policies and `provide` when it serves what only `provide`
/// carries (controller `capabilities`, model `features`, context builders, observers). With
/// `policies` or `provide`, it announces twice: first without those members, and once the
/// response lists the worker capabilities, again with everything. The answer is the last
/// response, with the `provides` of the last announcement.
fn announce(shared: &Shared) -> Result<(Value, Map<String, Value>), CallError> {
    let worker = shared.worker.clone().unwrap_or_default();
    let hello = lock(&shared.hello).clone().unwrap_or(json!({}));
    let full = shared.host.announced_provides();
    let mut first = full.clone();
    let policies = first.remove("policies").is_some();
    let mut provide = first.remove("context_builders").is_some();
    provide |= first.remove("observers").is_some();
    for (kind, member) in [("controllers", "capabilities"), ("models", "features")] {
        for item in first
            .get_mut(kind)
            .and_then(Value::as_array_mut)
            .into_iter()
            .flatten()
        {
            if let Some(item) = item.as_object_mut() {
                provide |= item.remove(member).is_some();
            }
        }
    }
    let mut capabilities = hello["capabilities"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let mut offer = |name: &str| {
        if !capabilities.iter().any(|offered| offered == name) {
            capabilities.push(json!(name));
        }
    };
    offer("durable_leases");
    if policies {
        offer("policies");
    }
    if provide {
        offer("provide");
    }
    if shared.host.puts_artifacts() {
        offer("artifacts");
    }
    let announcement = |provides: &Map<String, Value>| {
        json!({
            "protocol": hello["protocol"],
            "worker": hello["host"],
            "capabilities": capabilities,
            "provides": provides,
        })
    };
    let target = format!("/v1/workers/{}/hello", segment(&worker));
    let post = |announcement: &Value| {
        shared
            .call(
                &shared.sockets,
                "POST",
                target.clone(),
                Some(announcement),
                0,
            )?
            .0
            .ok_or_else(|| CallError::Broken("announce: HTTP 204".into()))
    };
    let answer = post(&announcement(&first))?;
    if !policies && !provide {
        return Ok((answer, first));
    }
    for (needed, name) in [(policies, "policies"), (provide, "provide")] {
        let listed = answer["capabilities"]
            .as_array()
            .is_some_and(|names| names.iter().any(|listed| listed == name));
        if needed && !listed {
            return Err(CallError::Broken(format!(
                "the runtime did not list the worker capability {name}; what needs it cannot be served over HTTP"
            )));
        }
    }
    Ok((post(&announcement(&full))?, full))
}

/// The lease step `artifact_put` for the leased invocation that the pipe host's `put_artifact`
/// names (its lease ID); the answer is the `ArtifactRef`.
fn put_artifact(shared: &Shared, params: &Value) -> Result<Value, CallError> {
    let worker = shared.worker.clone().unwrap_or_default();
    let lease = text_of(&params["invoke"]);
    let mut body = params.clone();
    if let Some(body) = body.as_object_mut() {
        body.remove("invoke");
    }
    let target = format!(
        "/v1/workers/{}/leases/{}/artifacts",
        segment(&worker),
        segment(&lease)
    );
    shared
        .call(&shared.sockets, "POST", target, Some(&body), 0)?
        .0
        .ok_or_else(|| CallError::Broken("artifact_put: HTTP 204".into()))
}

/// Lease the requests addressed to the remote worker, one long poll at a time, until the bridge
/// stops; announce again when the runtime asks for it (after a restart).
fn lease_loop(shared: &Arc<Shared>, worker: &str) {
    let target = format!("/v1/workers/{}/lease", segment(worker));
    while !shared.stopping.load(Ordering::SeqCst) {
        match shared.call(
            &shared.sockets,
            "POST",
            target.clone(),
            Some(&json!({"wait_ms": 30_000})),
            30_000,
        ) {
            Ok((Some(lease), _)) => leased(shared, worker, &lease),
            Ok((None, headers)) => {
                if let Some(delay) = retry_after(&headers) {
                    std::thread::sleep(delay);
                }
            }
            Err(CallError::Protocol(error))
                if error["code"] == "conflict" && error["data"]["reason"] == "hello_required" =>
            {
                if announce(shared).is_err() {
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
            // The runtime is restarting, or the bridge stopped.
            Err(_) => std::thread::sleep(Duration::from_millis(100)),
        }
    }
}

fn leased(shared: &Arc<Shared>, worker: &str, lease: &Value) {
    let mut request = lease["request"].clone();
    let expires = Duration::from_millis(lease["expires_in_ms"].as_u64().unwrap_or_default());
    if expires < SHORTEST_LEASE {
        shared.host.problem(format!(
            "a lease of {expires:?}, shorter than {SHORTEST_LEASE:?}"
        ));
    }
    let held = Arc::new(Held {
        lease: text_of(&lease["lease"]),
        request: text_of(&request["id"]),
        run: text_of(&request["run"]),
        replied: AtomicBool::new(false),
        ended: AtomicBool::new(false),
        expires: Mutex::new(Instant::now() + expires),
    });
    let key = (held.run.clone(), held.request.clone());
    lock(&shared.held).insert(held.lease.clone(), held.clone());
    if let Some(previous) = lock(&shared.requests).insert(key, held.clone()) {
        // Leased again: the earlier lease expired unnoticed, and its reply would be late.
        previous.ended.store(true, Ordering::SeqCst);
        lock(&shared.held).remove(&previous.lease);
    }
    std::thread::spawn({
        let shared = shared.clone();
        let worker = worker.to_owned();
        let held = held.clone();
        move || renew(&shared, &worker, &held, expires)
    });
    request["id"] = json!(held.lease);
    shared.write(&request);
}

/// Renew a lease at half its time until it is answered; a renewal the runtime refuses (the run
/// was cancelled, the deadline passed) cancels the request as a `cancel` notification would. A
/// renewal that fails with a transport failure (the runtime is restarting) is sent again after a
/// growing pause until the lease would have expired: the restarted runtime has restored it
/// (`durable_leases`).
fn renew(shared: &Arc<Shared>, worker: &str, held: &Held, mut expires: Duration) {
    let target = format!(
        "/v1/workers/{}/leases/{}/renew",
        segment(worker),
        segment(&held.lease)
    );
    let mut next = Instant::now() + expires / 2;
    let mut backoff = Backoff::new();
    loop {
        while Instant::now() < next {
            if held.ended.load(Ordering::SeqCst) || shared.stopping.load(Ordering::SeqCst) {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        match shared.call(&shared.sockets, "POST", target.clone(), Some(&json!({})), 0) {
            Ok((renewal, _)) => {
                let renewed = renewal
                    .as_ref()
                    .and_then(|renewal| renewal["expires_in_ms"].as_u64())
                    .map(Duration::from_millis);
                expires = renewed.unwrap_or(expires);
                *lock(&held.expires) = Instant::now() + expires;
                next = Instant::now() + expires / 2;
                backoff = Backoff::new();
            }
            Err(CallError::Broken(_)) if Instant::now() < *lock(&held.expires) => {
                next = Instant::now() + backoff.next();
            }
            Err(_) => {
                if !held.replied.load(Ordering::SeqCst) && !held.ended.swap(true, Ordering::SeqCst)
                {
                    forget(shared, held);
                    shared.write(&json!({"v": 1, "op": "cancel", "id": held.lease}));
                }
                return;
            }
        }
    }
}

/// Forget a lease that ended or was answered.
fn forget(shared: &Shared, held: &Held) {
    lock(&shared.held).remove(&held.lease);
    let key = (held.run.clone(), held.request.clone());
    let mut requests = lock(&shared.requests);
    if requests
        .get(&key)
        .is_some_and(|current| std::ptr::eq(current.as_ref(), held))
    {
        requests.remove(&key);
    }
}

/// A delta or a reply the pipe host wrote for a leased request: posted to its lease.
fn served_output(shared: &Arc<Shared>, message: &Value) {
    // The pipe host answers under the lease ID.
    let id = text_of(&message["id"]);
    let Some(worker) = shared.worker.clone() else {
        return;
    };
    let delta = message.get("delta").is_some();
    let held = if delta {
        lock(&shared.held).get(&id).cloned()
    } else {
        lock(&shared.held).remove(&id)
    };
    let Some(held) = held else {
        return;
    };
    if !delta {
        forget(shared, &held);
    }
    if held.ended.load(Ordering::SeqCst) {
        return;
    }
    let step = if delta { "delta" } else { "reply" };
    let target = format!(
        "/v1/workers/{}/leases/{}/{step}",
        segment(&worker),
        segment(&held.lease)
    );
    // The runtime expects the leased request's own id.
    let mut message = message.clone();
    message["id"] = json!(held.request);
    if delta {
        // Deltas are posted in order, before the reply; a lost one is lost.
        let _ = shared.call(&shared.sockets, "POST", target, Some(&message), 0);
        return;
    }
    held.replied.store(true, Ordering::SeqCst);
    let shared = shared.clone();
    std::thread::spawn(move || {
        // A reply that fails with a transport failure is sent again, after a growing pause,
        // until the lease would have expired (section 11.6); a duplicate is answered `answered`.
        let mut backoff = Backoff::new();
        loop {
            match shared.call(&shared.sockets, "POST", target.clone(), Some(&message), 0) {
                Err(CallError::Broken(_))
                    if Instant::now() < *lock(&held.expires)
                        && !shared.stopping.load(Ordering::SeqCst) =>
                {
                    std::thread::sleep(backoff.next());
                }
                _ => break,
            }
        }
        held.ended.store(true, Ordering::SeqCst);
    });
}

// ---------------------------------------------------------------------------------------------
// Event streams

fn stream_request(
    run: &str,
    after: Option<&Value>,
    last_event_id: Option<u64>,
) -> Request<'static> {
    let mut target = format!("/v1/runs/{}/events", segment(run));
    if let Some(after) = after {
        target = format!("{target}?after={}", segment(&text_of(after)));
    }
    Request {
        method: "GET",
        target,
        body: None,
        accept: "text/event-stream",
        last_event_id,
    }
}

/// Open an event stream: a 200 `text/event-stream` answer, or why not.
fn open_stream<'a>(
    shared: &Shared,
    stream: &'a Stream,
    request: &Request<'_>,
) -> Result<Opened<'a>, CallError> {
    let what = format!("GET {} (event stream)", request.target);
    let mut opened = open(
        &stream.sockets,
        &shared.address,
        &shared.token,
        request,
        STREAM_SILENCE,
    )
    .map_err(|reason| CallError::Broken(format!("{what}: {reason}")))?;
    if opened.status == 200 && media_type(&opened.headers) == "text/event-stream" {
        return Ok(opened);
    }
    let status = opened.status;
    let body = read_body(&mut opened.reader, &opened.headers)
        .map_err(|reason| CallError::Broken(format!("{what}: {reason}")))?;
    classify(
        &what,
        &Answer {
            status,
            headers: opened.headers,
            body,
        },
    )?;
    Err(CallError::Broken(format!(
        "{what}: HTTP {status} is not an event stream"
    )))
}

fn subscribe(shared: &Arc<Shared>, id: &Value, params: &Value) {
    let run = text_of(&params["run"]);
    let after = params.get("after").cloned().unwrap_or(json!(0));
    let stream = Arc::new(Stream {
        stopped: AtomicBool::new(false),
        sockets: Sockets::default(),
    });
    let opened = match open_stream(shared, &stream, &stream_request(&run, Some(&after), None)) {
        Ok(opened) => opened,
        Err(error) => {
            shared.reply(id, Err(error), "subscribe");
            return;
        }
    };
    let sub = format!(
        "sse-{}",
        shared.next_sub.fetch_add(1, Ordering::Relaxed) + 1
    );
    lock(&shared.streams).insert(sub.clone(), stream.clone());
    shared.write(&json!({"v": 1, "id": id, "result": {"sub": sub}}));
    let last = after.as_u64().unwrap_or(0);
    follow(shared, &stream, &sub, &run, last, opened);
    let mut streams = lock(&shared.streams);
    if streams
        .get(&sub)
        .is_some_and(|current| Arc::ptr_eq(current, &stream))
    {
        streams.remove(&sub);
    }
}

/// What reading one connection of an event stream came to.
#[derive(Default)]
struct StreamRead {
    /// The stream delivered the run's final event: it has ended.
    done: bool,
    /// At least one message arrived on this connection.
    received: bool,
    /// The server closed the connection at the end of a message.
    clean: bool,
    retry: Option<Duration>,
}

fn follow(
    shared: &Arc<Shared>,
    stream: &Stream,
    sub: &str,
    run: &str,
    mut last: u64,
    first: Opened<'_>,
) {
    let mut delay = retry_after(&first.headers).unwrap_or(Duration::from_secs(1));
    let mut current = Some(first);
    while let Some(opened) = current.take() {
        let read = read_stream(shared, sub, run, opened.reader, &mut last);
        if let Some(retry) = read.retry {
            delay = retry;
        }
        if read.done
            || stream.stopped.load(Ordering::SeqCst)
            || shared.stopping.load(Ordering::SeqCst)
        {
            return;
        }
        if read.clean && !read.received && ended(shared, run, last) {
            shared.write(&json!({"v": 1, "op": "end", "sub": sub}));
            return;
        }
        let since = Instant::now();
        while current.is_none() {
            std::thread::sleep(delay);
            if stream.stopped.load(Ordering::SeqCst) || shared.stopping.load(Ordering::SeqCst) {
                return;
            }
            match open_stream(shared, stream, &stream_request(run, None, Some(last))) {
                Ok(opened) => {
                    if let Some(retry) = retry_after(&opened.headers) {
                        delay = retry;
                    }
                    current = Some(opened);
                }
                Err(CallError::Broken(_)) if since.elapsed() < RECONNECT_TIMEOUT => {}
                Err(error) => {
                    shared.host.problem(format!(
                        "the event stream of {run} could not be reconnected: {error}"
                    ));
                    return;
                }
            }
        }
    }
}

/// Whether the run ended with no durable event after `last`: the stream that closed at once
/// was its end.
fn ended(shared: &Shared, run: &str, last: u64) -> bool {
    let target = format!("/v1/runs/{}/events?after={last}&limit=1", segment(run));
    match shared.call(&shared.sockets, "GET", target, None, 0) {
        Ok((Some(page), _)) => {
            page["done"] == true && page["events"].as_array().is_some_and(Vec::is_empty)
        }
        _ => false,
    }
}

/// Read one connection of an event stream, writing its events to the pipe host.
fn read_stream(
    shared: &Shared,
    sub: &str,
    run: &str,
    mut reader: BufReader<TcpStream>,
    last: &mut u64,
) -> StreamRead {
    let mut read = StreamRead::default();
    let mut id: Option<String> = None;
    let mut event_type = String::new();
    let mut data: Vec<String> = Vec::new();
    let mut line = Vec::new();
    loop {
        line.clear();
        match reader.read_until(b'\n', &mut line) {
            Ok(0) => {
                read.clean = data.is_empty();
                return read;
            }
            // A silent stream (no keep-alive within the silence limit) or a broken connection.
            Err(_) => return read,
            Ok(_) => {}
        }
        if line.last() != Some(&b'\n') {
            return read;
        }
        let text = String::from_utf8_lossy(&line);
        let text = text.trim_end_matches('\n').trim_end_matches('\r');
        if text.is_empty() {
            if !data.is_empty() {
                read.received = true;
                if dispatch(
                    shared,
                    sub,
                    run,
                    id.take(),
                    &event_type,
                    &data.join("\n"),
                    last,
                ) {
                    read.done = true;
                    return read;
                }
            }
            id = None;
            event_type.clear();
            data.clear();
            continue;
        }
        if text.starts_with(':') {
            continue;
        }
        let (field, value) = text.split_once(':').unwrap_or((text, ""));
        let value = value.strip_prefix(' ').unwrap_or(value);
        match field {
            "id" => id = Some(value.to_owned()),
            "event" => event_type = value.to_owned(),
            "data" => data.push(value.to_owned()),
            "retry" => {
                if let Ok(ms) = value.parse::<u64>() {
                    read.retry = Some(Duration::from_millis(ms));
                }
            }
            _ => {}
        }
    }
}

/// One message of an event stream: an `event` notification for the pipe host (once per durable
/// event), then `end` after the final event. Whether the stream ended.
fn dispatch(
    shared: &Shared,
    sub: &str,
    run: &str,
    id: Option<String>,
    event_type: &str,
    data: &str,
    last: &mut u64,
) -> bool {
    let problem = |text: String| {
        shared
            .host
            .problem(format!("the event stream of {run}: {text}"))
    };
    let Ok(event) = serde_json::from_str::<Value>(data) else {
        problem(format!("a message whose data is not JSON: {data}"));
        return false;
    };
    let kind = event["type"].as_str().unwrap_or_default().to_owned();
    if kind != event_type {
        problem(format!(
            "an event of type {kind:?} in a message named {event_type:?}"
        ));
    }
    if event["ephemeral"] == true {
        if id.is_some() {
            problem(format!("an ephemeral event with an id: {data}"));
        }
        shared.write(&json!({"v": 1, "op": "event", "sub": sub, "event": event}));
        return false;
    }
    let seq = event["seq"].as_u64().unwrap_or(0);
    if id.as_deref() != Some(seq.to_string().as_str()) {
        problem(format!("an event with seq {seq} and the id {id:?}"));
    }
    if seq <= *last {
        // Delivered at least once across reconnections (section 11.5).
        return false;
    }
    *last = seq;
    shared.write(&json!({"v": 1, "op": "event", "sub": sub, "event": event}));
    if FINAL_EVENTS.contains(&kind.as_str()) {
        shared.write(&json!({"v": 1, "op": "end", "sub": sub}));
        return true;
    }
    false
}

#[cfg(test)]
mod tests {
    /// A step of a lease that failed with a transport failure is sent again after a growing
    /// pause (section 11.6, `durable_leases`).
    #[test]
    fn a_step_is_sent_again_after_a_growing_pause() {
        let mut backoff = super::Backoff::new();
        let pauses: Vec<u128> = (0..7).map(|_| backoff.next().as_millis()).collect();
        assert_eq!(pauses, [50, 100, 200, 400, 800, 1000, 1000]);
    }

    #[test]
    fn segments_and_requests() {
        assert_eq!(super::segment(".."), "%2E%2E");
        assert_eq!(super::segment("r/1 x"), "r%2F1%20x");
        assert_eq!(super::segment("a.b"), "a.b");
        let (method, target, body, wait) = super::host_request(
            "events",
            &serde_json::json!({"run": "..", "after": 3, "limit": 2, "wait_ms": 1500}),
        )
        .unwrap();
        assert_eq!(
            (method, target.as_str(), body, wait),
            (
                "GET",
                "/v1/runs/%2E%2E/events?after=3&limit=2&wait_ms=1500",
                None,
                1500
            )
        );
        let (_, target, body, _) = super::host_request(
            "resolve",
            &serde_json::json!({"run": "r", "request": "r/1", "response": {"decision": "allow"}}),
        )
        .unwrap();
        assert_eq!(target, "/v1/runs/r/requests/r%2F1/resolve");
        assert_eq!(
            body,
            Some(serde_json::json!({"response": {"decision": "allow"}}))
        );
        assert!(super::new_token().len() >= 32);
    }

    /// Only the answers of section 11.3 are answers: anything else is a transport failure, which
    /// fails the scenario.
    #[test]
    fn answers_are_classified() {
        use super::{classify, Answer, CallError};
        use serde_json::json;
        let answer = |status: u16, kind: &str, body: &str| Answer {
            status,
            headers: vec![("Content-Type".to_owned(), kind.to_owned())],
            body: body.as_bytes().to_vec(),
        };
        let json_type = "application/json; charset=utf-8";
        assert!(matches!(
            classify("x", &answer(200, json_type, r#"{"a":1}"#)),
            Ok(Some(value)) if value == json!({"a": 1})
        ));
        assert!(matches!(classify("x", &answer(204, "", "")), Ok(None)));
        let not_found = r#"{"error":{"code":"not_found","message":"no run"}}"#;
        assert!(matches!(
            classify("x", &answer(404, json_type, not_found)),
            Err(CallError::Protocol(error)) if error["code"] == "not_found"
        ));
        for (status, kind, body, why) in [
            (200, "text/plain", "{}", "a 200 answer of type"),
            (200, json_type, "{", "is not JSON"),
            (409, json_type, not_found, "whose status is 404"),
            (
                404,
                json_type,
                r#"{"code":"not_found"}"#,
                "not an ErrorBody",
            ),
            (502, json_type, not_found, "not an answer of the protocol"),
            (404, "text/html", "<p>no</p>", "without a protocol body"),
        ] {
            match classify("x", &answer(status, kind, body)) {
                Err(CallError::Broken(reason)) => assert!(reason.contains(why), "{reason}"),
                other => panic!("{status} {kind} {body}: {other:?}"),
            }
        }
    }
}
