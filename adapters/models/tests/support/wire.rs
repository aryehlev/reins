//! Wire recordings: what an adapter sent and what the provider streamed back, kept under
//! `tests/wire/<provider>/<case>/` so that the replay tests check the adapters against them.
//!
//! A case directory holds:
//!
//! * `request.json`: the body the adapter sent, as canonical JSON (members sorted, indented);
//! * `response.sse` or `response.json`: the body that came back;
//! * `meta.json`: `{"source": "synthetic" | "live", "recorded": "<date>", "chat_request",
//!   "options"?, "expected": {"text", "tool_calls", "stop", "usage", "structured"?, "deltas"}}`.
//!
//! The [`WireRecorder`] sits between an adapter and a server (the real API in the opt-in live
//! tests, the local mock server for the synthetic cases) and keeps the bodies, never the
//! headers. [`write_case`] scrubs them ([`Scrubber`]) and refuses to write anything that still
//! holds a secret ([`refuse_secrets`]) or a model identifier ([`refuse_model_names`]): the model
//! the call was made with, wherever it appears, or a word shaped like a provider's model
//! identifier. [`load_case`] refuses a case that is not scrubbed or holds either, so a
//! hand-edited recording cannot bring one back.

#![allow(dead_code)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, TcpStream};

use super::MockResponse;

/// The model name every recording uses, in place of the provider's model identifier.
pub const RECORDED_MODEL: &str = "recorded-model";

/// The most bytes one recorded body may have (8 MiB); a larger one is not written.
pub const MAX_RECORDED_BYTES: usize = 8 << 20;

/// Members removed from recorded bodies: timestamps and organisation or project fields.
const REMOVED: &[&str] = &[
    "created",
    "created_at",
    "system_fingerprint",
    "organization",
    "organization_id",
    "project",
    "project_id",
];

/// Prefixes of response and message identifiers, which become `rec_<n>`.
const ID_PREFIXES: &[&str] = &["msg_", "chatcmpl-", "resp_", "req_", "gen-"];

/// Rewrites recorded bodies: every string `model` member becomes [`RECORDED_MODEL`], response
/// and message identifiers become `rec_<n>` (the same identifier always the same `rec_<n>`), and
/// the members of [`REMOVED`] are dropped. Scrubbing a scrubbed body changes nothing.
#[derive(Default)]
pub struct Scrubber {
    ids: BTreeMap<String, String>,
}

impl Scrubber {
    pub fn new() -> Self {
        Self::default()
    }

    /// Scrub a JSON value in place.
    pub fn json(&mut self, value: &mut Value) {
        match value {
            Value::Object(members) => {
                for removed in REMOVED {
                    members.remove(*removed);
                }
                for (name, member) in members.iter_mut() {
                    match member {
                        Value::String(text) if name == "model" => {
                            *text = RECORDED_MODEL.to_owned();
                        }
                        Value::String(text)
                            if name == "id"
                                && ID_PREFIXES.iter().any(|prefix| text.starts_with(prefix)) =>
                        {
                            let next = format!("rec_{}", self.ids.len() + 1);
                            *text = self.ids.entry(text.clone()).or_insert(next).clone();
                        }
                        _ => self.json(member),
                    }
                }
            }
            Value::Array(items) => items.iter_mut().for_each(|item| self.json(item)),
            _ => {}
        }
    }

    /// Scrub a `text/event-stream` body: the JSON of each `data:` line (written back compactly);
    /// every other line as it is.
    pub fn sse(&mut self, text: &str) -> String {
        let mut out = String::with_capacity(text.len());
        for line in text.split_inclusive('\n') {
            let (content, end) = match line.strip_suffix('\n') {
                Some(content) => (content, "\n"),
                None => (line, ""),
            };
            let (content, end) = match content.strip_suffix('\r') {
                Some(content) => (content, if end.is_empty() { "\r" } else { "\r\n" }),
                None => (content, end),
            };
            match content
                .strip_prefix("data:")
                .map(|data| data.strip_prefix(' ').unwrap_or(data))
                .and_then(|data| serde_json::from_str::<Value>(data).ok())
            {
                Some(mut data) => {
                    self.json(&mut data);
                    out.push_str("data: ");
                    out.push_str(&data.to_string());
                }
                None => out.push_str(content),
            }
            out.push_str(end);
        }
        out
    }
}

/// Fail when `text` holds one of `secrets` (non-empty values only), `Bearer `, an `sk-` key
/// prefix at the start of a word, or something shaped like an e-mail address.
pub fn refuse_secrets(text: &str, secrets: &[&str]) -> Result<(), String> {
    if secrets
        .iter()
        .any(|secret| !secret.is_empty() && text.contains(secret))
    {
        return Err("it holds the API key".to_owned());
    }
    if text.contains("Bearer ") {
        return Err("it holds a bearer token".to_owned());
    }
    let bytes = text.as_bytes();
    for (at, _) in text.match_indices("sk-") {
        let starts_word = at == 0 || !bytes[at - 1].is_ascii_alphanumeric();
        let goes_on = bytes.get(at + 3).is_some_and(u8::is_ascii_alphanumeric);
        if starts_word && goes_on {
            return Err(format!("it holds a key-shaped string at byte {at}"));
        }
    }
    if let Some(at) = email_at(text) {
        return Err(format!("it holds an e-mail address at byte {at}"));
    }
    Ok(())
}

/// The byte offset of the first `@` that has a local part before it and a domain with a dot
/// and a top-level label of two or more letters after it.
fn email_at(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let local = |byte: u8| byte.is_ascii_alphanumeric() || b"._%+-".contains(&byte);
    let domain = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'.' || byte == b'-';
    for (at, _) in text.match_indices('@') {
        if at == 0 || !local(bytes[at - 1]) {
            continue;
        }
        let end = bytes[at + 1..]
            .iter()
            .position(|byte| !domain(*byte))
            .map_or(bytes.len(), |length| at + 1 + length);
        let host = text[at + 1..end].trim_end_matches(['.', '-']);
        if let Some((name, top)) = host.rsplit_once('.') {
            if !name.is_empty() && top.len() >= 2 && top.bytes().all(|b| b.is_ascii_alphabetic()) {
                return Some(at);
            }
        }
    }
    None
}

/// Prefixes of the model identifiers of the providers the adapters speak to (lower case). A word
/// that starts with one of them, in any letter case, is taken for a model identifier.
const MODEL_PREFIXES: &[&str] = &["claude-", "gpt-", "chatgpt-", "gemini-"];

/// Fail when `text` holds one of `models` (non-empty values other than [`RECORDED_MODEL`]) as a
/// substring anywhere, in a `model` member or not, or a word that starts with a provider's model
/// prefix ([`MODEL_PREFIXES`]) followed by a letter or a digit. [`Scrubber`] rewrites only the
/// `model` members: a model identifier in a text, in another member or in a `data:` line that
/// is not JSON is refused here.
pub fn refuse_model_names(text: &str, models: &[&str]) -> Result<(), String> {
    for model in models {
        if model.is_empty() || *model == RECORDED_MODEL {
            continue;
        }
        if let Some(at) = text.find(model) {
            return Err(format!(
                "it holds the model identifier of the call at byte {at}"
            ));
        }
    }
    let lower = text.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    for prefix in MODEL_PREFIXES {
        for (at, _) in lower.match_indices(prefix) {
            let starts_word = at == 0 || !bytes[at - 1].is_ascii_alphanumeric();
            let goes_on = bytes
                .get(at + prefix.len())
                .is_some_and(u8::is_ascii_alphanumeric);
            if starts_word && goes_on {
                return Err(format!("it holds a model identifier at byte {at}"));
            }
        }
    }
    Ok(())
}

/// A JSON value as canonical text: members sorted at every level, indented, a final line feed.
pub fn canonical(value: &Value) -> String {
    fn sorted(value: &Value) -> Value {
        match value {
            Value::Object(members) => {
                let ordered: BTreeMap<&String, Value> = members
                    .iter()
                    .map(|(name, member)| (name, sorted(member)))
                    .collect();
                let mut map = Map::new();
                for (name, member) in ordered {
                    map.insert(name.clone(), member);
                }
                Value::Object(map)
            }
            Value::Array(items) => Value::Array(items.iter().map(sorted).collect()),
            other => other.clone(),
        }
    }
    serde_json::to_string_pretty(&sorted(value)).expect("JSON serializes") + "\n"
}

/// The recorded response body.
#[derive(Clone, Debug)]
pub enum Body {
    Sse(String),
    Json(Value),
}

/// A case read from its directory.
#[derive(Clone, Debug)]
pub struct WireCase {
    pub name: String,
    pub request: Value,
    pub response: Body,
    pub meta: Value,
}

impl WireCase {
    /// The scripted response of the mock server that replays this case.
    pub fn mock_response(&self) -> MockResponse {
        match &self.response {
            Body::Sse(text) => MockResponse::sse(text.clone()),
            Body::Json(value) => MockResponse::json(200, value.clone()),
        }
    }

    /// The canonical chat request the adapter was called with.
    pub fn chat_request(&self) -> Value {
        self.meta["chat_request"].clone()
    }

    /// The options of the call, if any.
    pub fn options(&self) -> Option<Value> {
        self.meta
            .get("options")
            .filter(|value| !value.is_null())
            .cloned()
    }

    pub fn source(&self) -> &str {
        self.meta["source"].as_str().unwrap_or_default()
    }

    /// Check the adapter's output (a canonical `ChatOutput`) and the number of deltas it streamed
    /// against `meta.expected`. An unstructured output with text or tool calls must have been
    /// streamed.
    pub fn check_output(&self, output: &Value, deltas: usize) {
        let expected = &self.meta["expected"];
        let actual = expected_of(output, deltas);
        assert_eq!(
            &actual, expected,
            "case {}: the adapter's output differs from the recording",
            self.name
        );
        let streamed = |member: &str| match &output[member] {
            Value::String(text) => !text.is_empty(),
            Value::Array(items) => !items.is_empty(),
            _ => false,
        };
        if self.chat_request().get("structured").is_none()
            && (streamed("text") || streamed("tool_calls"))
        {
            assert!(
                deltas > 0,
                "case {}: the stream produced no delta",
                self.name
            );
        }
    }
}

/// `meta.expected` of an output: the members of the `ChatOutput` that a replay must reproduce,
/// and the number of deltas.
pub fn expected_of(output: &Value, deltas: usize) -> Value {
    let mut expected = json!({
        "text": output["text"],
        "tool_calls": output["tool_calls"],
        "stop": output["stop"],
        "usage": output["usage"],
        "deltas": deltas,
    });
    if let Some(structured) = output.get("structured").filter(|value| !value.is_null()) {
        expected["structured"] = structured.clone();
    }
    expected
}

/// The directory of the committed cases of `provider`.
pub fn provider_dir(provider: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/wire")
        .join(provider)
}

/// Every committed case of `provider`, in name order. A case that cannot be loaded fails the
/// test.
pub fn cases(provider: &str) -> Vec<WireCase> {
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(provider_dir(provider))
        .expect("the wire recordings directory")
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.is_dir())
        .collect();
    dirs.sort();
    dirs.iter()
        .map(|dir| load_case(dir).unwrap_or_else(|reason| panic!("{}: {reason}", dir.display())))
        .collect()
}

fn read_bounded(path: &Path) -> Result<String, String> {
    let bytes = std::fs::read(path).map_err(|error| format!("{}: {error}", path.display()))?;
    if bytes.len() > MAX_RECORDED_BYTES {
        return Err(format!(
            "{} is {} bytes long; at most {MAX_RECORDED_BYTES}",
            path.display(),
            bytes.len()
        ));
    }
    String::from_utf8(bytes).map_err(|_| format!("{} is not UTF-8", path.display()))
}

/// Read the case in `dir`. It is refused when a file holds a secret ([`refuse_secrets`]) or a
/// word shaped like a model identifier ([`refuse_model_names`]), or is not scrubbed (scrubbing it
/// again would change it: a model name other than [`RECORDED_MODEL`], a provider identifier, a
/// timestamp).
pub fn load_case(dir: &Path) -> Result<WireCase, String> {
    let name = dir
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or("the case directory has no name")?
        .to_owned();
    let mut scrubber = Scrubber::new();
    let mut json_file = |file: &str| -> Result<Value, String> {
        let text = read_bounded(&dir.join(file))?;
        refuse_secrets(&text, &[]).map_err(|reason| format!("{file}: {reason}"))?;
        refuse_model_names(&text, &[]).map_err(|reason| format!("{file}: {reason}"))?;
        let value: Value =
            serde_json::from_str(&text).map_err(|error| format!("{file}: {error}"))?;
        let mut scrubbed = value.clone();
        scrubber.json(&mut scrubbed);
        if scrubbed != value {
            return Err(format!("{file} is not scrubbed"));
        }
        Ok(value)
    };
    let request = json_file("request.json")?;
    let meta = json_file("meta.json")?;
    let response = if dir.join("response.sse").exists() {
        let text = read_bounded(&dir.join("response.sse"))?;
        refuse_secrets(&text, &[]).map_err(|reason| format!("response.sse: {reason}"))?;
        refuse_model_names(&text, &[]).map_err(|reason| format!("response.sse: {reason}"))?;
        if Scrubber::new().sse(&text) != text {
            return Err("response.sse is not scrubbed".to_owned());
        }
        Body::Sse(text)
    } else {
        Body::Json(json_file("response.json")?)
    };
    match meta["source"].as_str() {
        Some("synthetic" | "live") => {}
        _ => return Err("meta.json has no source synthetic or live".to_owned()),
    }
    if !meta["chat_request"].is_object() || !meta["expected"].is_object() {
        return Err("meta.json lacks chat_request or expected".to_owned());
    }
    Ok(WireCase {
        name,
        request,
        response,
        meta,
    })
}

/// Copies of the case `text` of `provider`, each with one thing a recording must not hold put
/// in (a key-shaped string, an e-mail address, a bearer token, a model identifier in a `model`
/// member or in a text, a provider identifier): [`load_case`] must refuse every copy.
pub fn assert_tampered_copies_are_refused(provider: &str) {
    let source = provider_dir(provider).join("text");
    for (file, from, to, refused) in [
        (
            "response.sse",
            "Par",
            "sk-ant-api03-fake-NOT-A-REAL-key",
            "key-shaped",
        ),
        (
            "request.json",
            "Answer",
            "write to someone@example.com",
            "e-mail",
        ),
        (
            "meta.json",
            "Answer with one word.",
            "Bearer fake-token",
            "bearer",
        ),
        (
            "response.sse",
            RECORDED_MODEL,
            "a-provider-model",
            "not scrubbed",
        ),
        (
            "request.json",
            RECORDED_MODEL,
            "a-provider-model",
            "not scrubbed",
        ),
        ("response.sse", "rec_1", "msg_01ABC", "not scrubbed"),
        // A model identifier outside a `model` member: in the text of the response and of the
        // request, which the scrubber leaves as they are (S8P4-ROBUST-03).
        (
            "response.sse",
            "Par",
            "claude-fake-model says Par",
            "model identifier",
        ),
        (
            "request.json",
            "Answer",
            "As GPT-fake-model, answer",
            "model identifier",
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let case = dir.path().join("text");
        std::fs::create_dir(&case).unwrap();
        for name in ["request.json", "response.sse", "meta.json"] {
            let mut text = std::fs::read_to_string(source.join(name)).unwrap();
            if name == file {
                assert!(text.contains(from), "{provider}: {file} holds {from}");
                text = text.replacen(from, to, 1);
            }
            std::fs::write(case.join(name), text).unwrap();
        }
        let reason = load_case(&case).unwrap_err();
        assert!(reason.contains(refused), "{provider}, {to}: {reason}");
    }
}

/// What one recorded call leaves behind, before it is scrubbed and written.
pub struct CaseRecord {
    pub name: String,
    /// `synthetic` or `live`.
    pub source: &'static str,
    /// The model the adapter was called with. No file of the case may hold it (unless it is
    /// [`RECORDED_MODEL`]): [`write_case`] refuses the case.
    pub model: String,
    pub chat_request: Value,
    pub options: Option<Value>,
    pub exchange: Exchange,
    /// The adapter's output (a canonical `ChatOutput`) and how many deltas it streamed.
    pub output: Value,
    pub deltas: usize,
}

/// Scrub `record` and write it as the case directory `root/<name>`. Nothing is written when a
/// file would hold one of `secrets` or another secret ([`refuse_secrets`]), the model of the call
/// or another model identifier ([`refuse_model_names`]), or a body is larger than
/// [`MAX_RECORDED_BYTES`]. Each file is written to a temporary name and renamed.
pub fn write_case(root: &Path, record: CaseRecord, secrets: &[&str]) -> Result<PathBuf, String> {
    if !record.exchange.complete {
        return Err("the response was larger than the recorder keeps".to_owned());
    }
    let model = record.model.clone();
    let mut scrubber = Scrubber::new();
    let mut request: Value = serde_json::from_slice(&record.exchange.request)
        .map_err(|error| format!("the request body is not JSON: {error}"))?;
    scrubber.json(&mut request);
    let response_text = String::from_utf8(record.exchange.response.clone())
        .map_err(|_| "the response body is not UTF-8".to_owned())?;
    let (response_file, response) = if record.exchange.sse {
        ("response.sse", scrubber.sse(&response_text))
    } else {
        let mut value: Value = serde_json::from_str(&response_text)
            .map_err(|error| format!("the response body is not JSON: {error}"))?;
        scrubber.json(&mut value);
        ("response.json", canonical(&value))
    };
    let mut chat_request = record.chat_request;
    scrubber.json(&mut chat_request);
    let mut output = record.output;
    scrubber.json(&mut output);
    let mut meta = json!({
        "source": record.source,
        "recorded": today(),
        "chat_request": chat_request,
        "expected": expected_of(&output, record.deltas),
    });
    if let Some(mut options) = record.options {
        scrubber.json(&mut options);
        meta["options"] = options;
    }
    let files = [
        ("request.json", canonical(&request)),
        (response_file, response),
        ("meta.json", canonical(&meta)),
    ];
    for (file, text) in &files {
        if text.len() > MAX_RECORDED_BYTES {
            return Err(format!("{file} would be {} bytes long", text.len()));
        }
        refuse_secrets(text, secrets)
            .map_err(|reason| format!("{file} is not written: {reason}"))?;
        refuse_model_names(text, &[&model])
            .map_err(|reason| format!("{file} is not written: {reason}"))?;
    }
    let dir = root.join(&record.name);
    std::fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
    for stale in ["response.sse", "response.json"] {
        let _ = std::fs::remove_file(dir.join(stale));
    }
    for (file, text) in &files {
        let temporary = dir.join(format!(".{file}.tmp"));
        std::fs::write(&temporary, text).map_err(|error| error.to_string())?;
        std::fs::rename(&temporary, dir.join(file)).map_err(|error| error.to_string())?;
    }
    Ok(dir)
}

/// Today's date (UTC) as `YYYY-MM-DD`.
pub fn today() -> String {
    let days = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs() / 86_400) as i64;
    // Days since 1970-01-01 to a civil date (H. Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}")
}

/// One request through the recorder and the response to it. Headers are never kept.
#[derive(Clone, Debug)]
pub struct Exchange {
    pub path: String,
    pub request: Vec<u8>,
    pub status: u16,
    pub sse: bool,
    pub response: Vec<u8>,
    /// False when the response was cut at [`MAX_RECORDED_BYTES`] (the client still got all of
    /// it).
    pub complete: bool,
}

/// A local HTTP/1.1 proxy on 127.0.0.1 that forwards every request to `upstream` (the base URL
/// the adapter would otherwise use; the request path is appended) and streams the response
/// back, keeping both bodies. Point the adapter's base URL at [`url`](Self::url). It stops
/// when dropped.
pub struct WireRecorder {
    url: String,
    exchanges: Arc<Mutex<Vec<Exchange>>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for WireRecorder {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl WireRecorder {
    pub async fn start(upstream: &str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let upstream = upstream.trim_end_matches('/').to_owned();
        let local =
            upstream.starts_with("http://127.0.0.1") || upstream.starts_with("http://localhost");
        let mut builder = reins_models::client_builder();
        if local {
            builder = builder.no_proxy();
        }
        let client = builder.build().unwrap();
        let exchanges = Arc::new(Mutex::new(Vec::new()));
        let task = tokio::spawn({
            let exchanges = exchanges.clone();
            async move {
                loop {
                    let Ok((stream, _)) = listener.accept().await else {
                        return;
                    };
                    tokio::spawn(forward(
                        stream,
                        client.clone(),
                        upstream.clone(),
                        exchanges.clone(),
                    ));
                }
            }
        });
        Self {
            url,
            exchanges,
            task,
        }
    }

    /// The base URL to give the adapter, `http://127.0.0.1:<port>`.
    pub fn url(&self) -> &str {
        &self.url
    }

    /// Every exchange so far.
    pub fn exchanges(&self) -> Vec<Exchange> {
        self.exchanges.lock().unwrap().clone()
    }

    /// The last exchange with status 200 after the first `seen` exchanges (a retried call
    /// leaves the failed attempts before it), waiting up to 10 s for the recorder to finish with
    /// it: the adapter may return before the recorder has seen the end of the stream.
    pub async fn success_since(&self, seen: usize) -> Option<Exchange> {
        for _ in 0..1000 {
            let found = self
                .exchanges()
                .into_iter()
                .skip(seen)
                .rev()
                .find(|exchange| exchange.status == 200);
            if found.is_some() {
                return found;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        None
    }
}

/// Headers that are not forwarded: those of this connection and the body's framing.
const HOP_HEADERS: &[&str] = &[
    "host",
    "content-length",
    "connection",
    "transfer-encoding",
    "accept-encoding",
];

async fn forward(
    mut stream: TcpStream,
    client: reqwest::Client,
    upstream: String,
    exchanges: Arc<Mutex<Vec<Exchange>>>,
) {
    let Some(request) = super::read_request(&mut stream).await else {
        return;
    };
    let method =
        reqwest::Method::from_bytes(request.method.as_bytes()).unwrap_or(reqwest::Method::POST);
    let mut outbound = client
        .request(method, format!("{upstream}{}", request.path))
        .body(request.body.clone());
    for (name, value) in &request.headers {
        if !HOP_HEADERS.contains(&name.as_str()) {
            outbound = outbound.header(name.as_str(), value.as_str());
        }
    }
    let mut response = match outbound.send().await {
        Ok(response) => response,
        Err(_) => {
            let _ = stream
                .write_all(b"HTTP/1.1 502 Upstream Unreachable\r\nconnection: close\r\ncontent-length: 0\r\n\r\n")
                .await;
            return;
        }
    };
    let status = response.status().as_u16();
    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("application/octet-stream")
        .to_owned();
    let mut head = format!(
        "HTTP/1.1 {status} Recorded\r\nconnection: close\r\ncontent-type: {content_type}\r\n"
    );
    if let Some(retry) = response
        .headers()
        .get("retry-after")
        .and_then(|value| value.to_str().ok())
    {
        head.push_str(&format!("retry-after: {retry}\r\n"));
    }
    head.push_str("\r\n");
    let mut exchange = Exchange {
        path: request.path.clone(),
        request: request.body,
        status,
        sse: content_type.starts_with("text/event-stream"),
        response: Vec::new(),
        complete: true,
    };
    if stream.write_all(head.as_bytes()).await.is_ok() {
        while let Ok(Some(chunk)) = response.chunk().await {
            if exchange.response.len() + chunk.len() > MAX_RECORDED_BYTES {
                exchange.complete = false;
            } else {
                exchange.response.extend_from_slice(&chunk);
            }
            if stream.write_all(&chunk).await.is_err() || stream.flush().await.is_err() {
                break;
            }
        }
    }
    exchanges.lock().unwrap().push(exchange);
    let _ = stream.shutdown().await;
}
