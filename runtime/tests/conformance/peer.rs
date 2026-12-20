//! The host side of a connection (protocol section 8), written against `reins_protocol::codec`:
//! host operations, subscriptions, and the controllers, tools, models and policies a scenario's
//! `host` describes, served on the same connection (section 8.12).

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use reins_protocol::codec::{self, MessageClass, Receiver};
use reins_protocol::schema::Definition;
use serde_json::{json, Map, Value};

use crate::pattern::{self, Vars};

/// How long a host operation may take before the runner gives up on its reply.
pub const CALL_TIMEOUT: Duration = Duration::from_secs(30);

/// The thirteen protocol capabilities of version 1 (`deadline` since revision 1.4).
pub const ALL_CAPABILITIES: [&str; 13] = [
    "model",
    "tool",
    "finish",
    "fail",
    "input",
    "checkpoint",
    "signal",
    "emit",
    "children",
    "verify",
    "workspaces",
    "budget",
    "deadline",
];

const BASE_CAPABILITIES: [&str; 4] = ["model", "tool", "finish", "fail"];

pub fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Why a host operation did not succeed.
#[derive(Debug)]
pub enum CallError {
    /// The runtime answered with this error object.
    Protocol(Value),
    /// The connection ended, or the reply did not come in time.
    Broken(String),
}

impl std::fmt::Display for CallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CallError::Protocol(error) => write!(f, "error reply {error}"),
            CallError::Broken(reason) => f.write_str(reason),
        }
    }
}

/// What the host's handlers saw, kept for the whole scenario (across restarts).
#[derive(Default)]
pub struct Records {
    calls: Mutex<HashMap<(String, String), Record>>,
    changed: Condvar,
}

#[derive(Default, Clone)]
struct Record {
    invoked: u64,
    cancelled: u64,
    requests: Vec<Value>,
}

impl Records {
    /// Count an invocation; returns its index (0 for the first).
    fn invoked(&self, kind: &str, name: &str, request: Value) -> u64 {
        let mut calls = lock(&self.calls);
        let record = calls.entry((kind.into(), name.into())).or_default();
        record.invoked += 1;
        record.requests.push(request);
        self.changed.notify_all();
        record.invoked - 1
    }

    fn cancelled(&self, kind: &str, name: &str) {
        let mut calls = lock(&self.calls);
        calls
            .entry((kind.into(), name.into()))
            .or_default()
            .cancelled += 1;
        self.changed.notify_all();
    }

    fn view(record: Option<&Record>) -> Value {
        let record = record.cloned().unwrap_or_default();
        json!({"invoked": record.invoked, "cancelled": record.cancelled, "requests": record.requests})
    }

    /// Wait until the record of the handler matches `expect`; return the record.
    pub fn wait(
        &self,
        kind: &str,
        name: &str,
        expect: &Value,
        timeout: Duration,
    ) -> Result<Value, String> {
        let deadline = Instant::now() + timeout;
        let mut calls = lock(&self.calls);
        loop {
            let view = Self::view(calls.get(&(kind.to_owned(), name.to_owned())));
            let checked = pattern::check(expect, Some(&view), "");
            if checked.is_ok() {
                return Ok(view);
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(format!(
                    "the {kind} {name} did not reach the expected calls within {} ms: {}",
                    timeout.as_millis(),
                    checked.unwrap_err()
                ));
            }
            calls = self
                .changed
                .wait_timeout(calls, deadline - now)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }
}

/// The longest a `hold` reply waits for its `release` (or a cancellation) before it gives up
/// with `deadline_exceeded`: a bound, so that a scenario that never releases it leaves no thread
/// behind for long.
const HOLD_LIMIT: Duration = Duration::from_secs(120);

/// The scenario's host: what it serves, what its handlers saw, and the problems found.
pub struct Host {
    spec: Value,
    pub records: Records,
    problems: Mutex<Vec<String>>,
    /// The holds a `release` step named, kept across restarts.
    released: Mutex<HashSet<String>>,
    release_changed: Condvar,
}

impl Host {
    pub fn new(spec: Value) -> Host {
        Host {
            spec,
            records: Records::default(),
            problems: Mutex::default(),
            released: Mutex::default(),
            release_changed: Condvar::new(),
        }
    }

    /// The step `release`: every reply waiting on `hold` goes, and every later one at once.
    pub fn release(&self, hold: &str) {
        lock(&self.released).insert(hold.to_owned());
        self.release_changed.notify_all();
    }

    /// Wait until `hold` is released (`true`) or `flag` is raised by a cancellation (`false`);
    /// after [`HOLD_LIMIT`], `None`.
    fn hold(&self, hold: &str, flag: &Flag) -> Option<bool> {
        let deadline = Instant::now() + HOLD_LIMIT;
        let mut released = lock(&self.released);
        loop {
            if released.contains(hold) {
                return Some(true);
            }
            if flag.raised() {
                return Some(false);
            }
            let now = Instant::now();
            if now >= deadline {
                return None;
            }
            // A cancellation raises the flag without this condition: look again soon.
            let wait = (deadline - now).min(Duration::from_millis(20));
            released = self
                .release_changed
                .wait_timeout(released, wait)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }

    pub fn problem(&self, text: String) {
        lock(&self.problems).push(text);
    }

    pub fn problems(&self) -> Vec<String> {
        lock(&self.problems).clone()
    }

    fn section(&self, name: &str) -> Map<String, Value> {
        self.spec
            .get(name)
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default()
    }

    /// The capabilities the host offers.
    pub fn capabilities(&self) -> Vec<String> {
        match self.spec.get("capabilities").and_then(Value::as_array) {
            Some(list) => list
                .iter()
                .filter_map(|item| item.as_str().map(str::to_owned))
                .collect(),
            None => ALL_CAPABILITIES
                .iter()
                .map(|name| (*name).to_owned())
                .collect(),
        }
    }

    /// The `params` of the host's hello.
    pub fn hello_params(&self) -> Value {
        let mut provides = Map::new();
        let named = |section: Map<String, Value>| -> Vec<Value> {
            section.keys().map(|name| json!({"name": name})).collect()
        };
        let controllers = named(self.section("controllers"));
        if !controllers.is_empty() {
            provides.insert("controllers".into(), Value::Array(controllers));
        }
        let tools: Vec<Value> = self
            .section("tools")
            .into_iter()
            .map(|(name, tool)| {
                let mut spec = Map::new();
                spec.insert("name".into(), Value::String(name));
                for member in [
                    "description",
                    "input_schema",
                    "output_schema",
                    "effects",
                    "idempotent",
                    "isolation",
                ] {
                    if let Some(value) = tool.get(member) {
                        spec.insert(member.into(), value.clone());
                    }
                }
                Value::Object(spec)
            })
            .collect();
        if !tools.is_empty() {
            provides.insert("tools".into(), Value::Array(tools));
        }
        let models = named(self.section("models"));
        if !models.is_empty() {
            provides.insert("models".into(), Value::Array(models));
        }
        let policies = named(self.section("policies"));
        if !policies.is_empty() {
            provides.insert("policies".into(), Value::Array(policies));
        }
        let mut params = json!({
            "protocol": {"min": 1, "max": 1},
            "host": {"name": "reins-conformance-rust", "version": env!("CARGO_PKG_VERSION")},
            "capabilities": self.capabilities(),
        });
        if !provides.is_empty() {
            params["provides"] = Value::Object(provides);
        }
        params
    }
}

/// A cancellation flag of one inbound request.
#[derive(Default)]
struct Flag {
    set: Mutex<bool>,
    changed: Condvar,
}

impl Flag {
    fn raise(&self) {
        *lock(&self.set) = true;
        self.changed.notify_all();
    }

    fn raised(&self) -> bool {
        *lock(&self.set)
    }

    /// Wait until raised or the timeout passes; whether it was raised.
    fn wait(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut set = lock(&self.set);
        while !*set {
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            set = self
                .changed
                .wait_timeout(set, deadline - now)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        true
    }
}

type Waiter = std::sync::mpsc::Sender<Result<Value, CallError>>;

#[derive(Default)]
struct Subscriptions {
    queues: HashMap<String, VecDeque<Value>>,
    ended: HashSet<String>,
    /// Subscriptions ended by a notification that failed validation, with the error.
    failed: HashMap<String, Value>,
}

/// Why the connection is closed: the error of a connection fault (protocol section 2.7), which
/// every call in flight and every later call fails with, or the reason it simply ended.
#[derive(Clone)]
enum Closed {
    Fault(Value),
    Ended(String),
}

impl Closed {
    fn error(&self) -> CallError {
        match self {
            Closed::Fault(error) => CallError::Protocol(error.clone()),
            Closed::Ended(reason) => CallError::Broken(reason.clone()),
        }
    }
}

struct Shared {
    host: Arc<Host>,
    /// Whether anything the peer rejects is a problem (a real runtime never sends it).
    strict: bool,
    writer: Mutex<Option<Box<dyn Write + Send>>>,
    pending: Mutex<HashMap<String, (String, Waiter)>>,
    subs: Mutex<Subscriptions>,
    subs_changed: Condvar,
    inbound: Mutex<HashMap<String, Arc<Flag>>>,
    closed: Mutex<Option<Closed>>,
}

impl Shared {
    fn write(&self, message: &Value) {
        let mut line = message.to_string();
        line.push('\n');
        let mut writer = lock(&self.writer);
        if let Some(writer) = writer.as_mut() {
            if writer
                .write_all(line.as_bytes())
                .and_then(|()| writer.flush())
                .is_err()
            {
                // The peer went away; the reader notices and fails what is pending.
            }
        }
    }

    fn close(&self, reason: Closed) {
        let reason = {
            let mut closed = lock(&self.closed);
            closed.get_or_insert(reason).clone()
        };
        for (_, (_, waiter)) in lock(&self.pending).drain() {
            let _ = waiter.send(Err(reason.error()));
        }
        self.subs_changed.notify_all();
    }
}

/// A host connection.
pub struct Peer {
    shared: Arc<Shared>,
    counter: AtomicU64,
    reader: Mutex<Option<JoinHandle<()>>>,
}

impl Peer {
    /// A peer over these streams. `strict`: anything the peer must reject is also a problem.
    pub fn new(
        reader: Box<dyn Read + Send>,
        writer: Box<dyn Write + Send>,
        host: Arc<Host>,
        strict: bool,
    ) -> Arc<Peer> {
        let shared = Arc::new(Shared {
            host,
            strict,
            writer: Mutex::new(Some(writer)),
            pending: Mutex::default(),
            subs: Mutex::default(),
            subs_changed: Condvar::new(),
            inbound: Mutex::default(),
            closed: Mutex::default(),
        });
        let reading = std::thread::spawn({
            let shared = shared.clone();
            move || read_loop(&shared, reader)
        });
        Arc::new(Peer {
            shared,
            counter: AtomicU64::new(0),
            reader: Mutex::new(Some(reading)),
        })
    }

    /// Send a host operation and wait for its reply.
    pub fn call(&self, op: &str, params: Value) -> Result<Value, CallError> {
        let id = format!("h{}", self.counter.fetch_add(1, Ordering::Relaxed) + 1);
        let (sender, receiver) = std::sync::mpsc::channel();
        {
            if let Some(reason) = lock(&self.shared.closed).clone() {
                return Err(reason.error());
            }
            lock(&self.shared.pending).insert(id.clone(), (op.to_owned(), sender));
        }
        self.shared
            .write(&json!({"v": 1, "id": id, "op": op, "params": params}));
        match receiver.recv_timeout(CALL_TIMEOUT) {
            Ok(outcome) => outcome,
            Err(_) => {
                lock(&self.shared.pending).remove(&id);
                Err(CallError::Broken(format!(
                    "no reply to {op} within {} s",
                    CALL_TIMEOUT.as_secs()
                )))
            }
        }
    }

    /// Subscribe, then collect events until the subscription ends or `count` durable events
    /// arrived (then unsubscribe). The outcome is `{events, ephemeral, ended}`.
    pub fn subscribe(
        &self,
        run: &Value,
        after: &Value,
        count: Option<usize>,
        timeout: Duration,
    ) -> Result<Value, CallError> {
        let sub = self.open_subscription(run, after)?;
        self.collect(&sub, count, timeout)
    }

    /// Subscribe: the subscription's ID. Its events are kept until [`Peer::collect`] reads them.
    pub fn open_subscription(&self, run: &Value, after: &Value) -> Result<String, CallError> {
        let reply = self.call("subscribe", json!({"run": run, "after": after}))?;
        reply["sub"]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| CallError::Broken(format!("subscribe answered {reply}")))
    }

    /// Collect the events of an open subscription until it ends or holds `count` durable events
    /// (then unsubscribe). The outcome is `{events, ephemeral, ended}` of everything it
    /// delivered since it was opened.
    pub fn collect(
        &self,
        sub: &str,
        count: Option<usize>,
        timeout: Duration,
    ) -> Result<Value, CallError> {
        let sub = sub.to_owned();
        let deadline = Instant::now() + timeout;
        let mut durable = Vec::new();
        let mut ephemeral = Vec::new();
        let mut ended = false;
        let mut subs = lock(&self.shared.subs);
        loop {
            while let Some(event) = subs.queues.get_mut(&sub).and_then(VecDeque::pop_front) {
                if event.get("ephemeral") == Some(&Value::Bool(true)) {
                    ephemeral.push(event);
                } else {
                    durable.push(event);
                }
                if count.is_some_and(|count| durable.len() >= count) {
                    break;
                }
            }
            if count.is_some_and(|count| durable.len() >= count) {
                break;
            }
            if subs.ended.contains(&sub) {
                ended = true;
                break;
            }
            if let Some(error) = subs.failed.remove(&sub) {
                // The subscription ended with an invalid notification: tell the runtime.
                subs.queues.remove(&sub);
                drop(subs);
                self.call("unsubscribe", json!({"sub": sub}))?;
                return Err(CallError::Protocol(error));
            }
            if let Some(reason) = lock(&self.shared.closed).clone() {
                return Err(reason.error());
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(CallError::Broken(format!(
                    "the subscription delivered {} durable events and no end within {} ms",
                    durable.len(),
                    timeout.as_millis()
                )));
            }
            subs = self
                .shared
                .subs_changed
                .wait_timeout(subs, deadline - now)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        drop(subs);
        if !ended {
            self.call("unsubscribe", json!({"sub": sub}))?;
        }
        let mut subs = lock(&self.shared.subs);
        subs.queues.remove(&sub);
        subs.ended.remove(&sub);
        Ok(json!({"events": durable, "ephemeral": ephemeral, "ended": ended}))
    }

    /// Close the writing side (the end of the runtime's input).
    pub fn close_writer(&self) {
        lock(&self.shared.writer).take();
    }

    /// Wait for the reader to see the end of the peer's output.
    pub fn join(&self) {
        if let Some(reading) = lock(&self.reader).take() {
            let _ = reading.join();
        }
    }
}

/// The negotiated capability set: base ∪ (offered ∩ answered).
pub fn negotiate(offered: &[String], answered: &Value) -> Vec<String> {
    let answered: Vec<&str> = answered
        .as_array()
        .map(|list| list.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    ALL_CAPABILITIES
        .iter()
        .filter(|name| {
            BASE_CAPABILITIES.contains(name)
                || (offered.iter().any(|offered| offered == *name) && answered.contains(name))
        })
        .map(|name| (*name).to_owned())
        .collect()
}

fn read_loop(shared: &Arc<Shared>, reader: Box<dyn Read + Send>) {
    let mut reader = BufReader::new(reader);
    let mut line = Vec::new();
    loop {
        line.clear();
        match reader.read_until(b'\n', &mut line) {
            Ok(0) => {
                shared.close(Closed::Ended("the runtime ended its output".into()));
                return;
            }
            Ok(_) => {}
            Err(error) => {
                shared.close(Closed::Ended(format!(
                    "reading from the runtime failed: {error}"
                )));
                return;
            }
        }
        if line.last() == Some(&b'\n') {
            line.pop();
        }
        if line.last() == Some(&b'\r') {
            line.pop();
        }
        if let Err(error) = handle_line(shared, &line) {
            // A connection fault: the host closes the connection (section 2.7 allows it), and
            // what is in flight, or asked later, fails with the fault's error. The rest of the
            // peer's output is read and discarded, so that it is never blocked on its output.
            shared.close(Closed::Fault(error));
            lock(&shared.writer).take();
            let mut rest = Vec::new();
            while matches!(reader.read_until(b'\n', &mut rest), Ok(count) if count > 0) {
                rest.clear();
            }
            shared.close(Closed::Ended("the runtime ended its output".into()));
            return;
        }
    }
}

/// Handle one line; an error is a fault of the connection, as an error object.
fn handle_line(shared: &Arc<Shared>, line: &[u8]) -> Result<(), Value> {
    let frame = match codec::decode(line, Receiver::Host) {
        Ok(Some(frame)) => frame,
        Ok(None) => return Ok(()),
        Err(rejection) => {
            if shared.strict {
                shared.host.problem(format!(
                    "the runtime wrote a line a host must reject ({}): {}",
                    rejection.error.message,
                    String::from_utf8_lossy(line)
                ));
            }
            if rejection.is_connection_fault() {
                return Err(serde_json::to_value(&rejection.error).expect("an error serializes"));
            }
            if let Some(reply) = rejection.reply() {
                shared.write(&serde_json::to_value(&reply).expect("an error reply serializes"));
            } else if let codec::Disposition::FailRequest(id) = &rejection.disposition {
                if let Some((_, waiter)) = lock(&shared.pending).remove(id.as_str()) {
                    let error =
                        serde_json::to_value(&rejection.error).expect("an error serializes");
                    let _ = waiter.send(Err(CallError::Protocol(error)));
                }
            }
            return Ok(());
        }
    };
    let message = frame.message().clone();
    match frame.class() {
        MessageClass::Request => {
            let id = message["id"].as_str().unwrap_or_default().to_owned();
            if let Some(definition) = frame.definition() {
                if let Err(rejection) = frame.validate(definition) {
                    if shared.strict {
                        shared.host.problem(format!(
                            "an invalid request from the runtime: {message}: {}",
                            rejection.error
                        ));
                    }
                    if let Some(reply) = rejection.reply() {
                        shared.write(
                            &serde_json::to_value(&reply).expect("an error reply serializes"),
                        );
                    }
                    return Ok(());
                }
            }
            let flag = Arc::new(Flag::default());
            lock(&shared.inbound).insert(id.clone(), flag.clone());
            let shared = shared.clone();
            let op = frame.op().unwrap_or_default().to_owned();
            std::thread::spawn(move || {
                let reply = match op.as_str() {
                    "decide" => decide(&shared, &message),
                    _ => invoke(&shared, &message, &flag),
                };
                lock(&shared.inbound).remove(&id);
                if let Some(mut reply) = reply {
                    reply["v"] = json!(1);
                    reply["id"] = json!(id);
                    shared.write(&reply);
                }
            });
        }
        MessageClass::Notification => {
            if let Some(definition) = frame.definition() {
                if let Err(rejection) = frame.validate(definition) {
                    if shared.strict {
                        shared.host.problem(format!(
                            "an invalid notification: {message}: {}",
                            rejection.error
                        ));
                    }
                    // An invalid event or end ends its subscription with the error.
                    if let Some(sub) = message.get("sub").and_then(Value::as_str) {
                        if matches!(frame.op(), Some("event" | "end")) {
                            let error = serde_json::to_value(&rejection.error)
                                .expect("an error serializes");
                            lock(&shared.subs).failed.insert(sub.to_owned(), error);
                            shared.subs_changed.notify_all();
                        }
                    }
                    return Ok(());
                }
            }
            match frame.op() {
                Some("cancel") => {
                    let id = message["id"].as_str().unwrap_or_default();
                    if let Some(flag) = lock(&shared.inbound).get(id) {
                        flag.raise();
                    }
                }
                Some(op @ ("event" | "end")) => {
                    let sub = message["sub"].as_str().unwrap_or_default().to_owned();
                    let mut subs = lock(&shared.subs);
                    if op == "event" {
                        subs.queues
                            .entry(sub)
                            .or_default()
                            .push_back(message["event"].clone());
                    } else {
                        subs.ended.insert(sub);
                    }
                    shared.subs_changed.notify_all();
                }
                _ => {}
            }
        }
        MessageClass::Reply => {
            let id = message["id"].as_str().unwrap_or_default().to_owned();
            let Some((op, waiter)) = lock(&shared.pending).remove(&id) else {
                // Discarded: a real runtime never sends it, a fake one may.
                if shared.strict {
                    shared
                        .host
                        .problem(format!("a reply to no request in flight: {message}"));
                }
                return Ok(());
            };
            let definition = if frame.is_error_reply() {
                Some(Definition::ERROR_REPLY)
            } else {
                Definition::host_reply(&op)
            };
            if let Some(definition) = definition {
                if let Err(rejection) = frame.validate(definition) {
                    let error =
                        serde_json::to_value(&rejection.error).expect("an error serializes");
                    if shared.strict {
                        shared.host.problem(format!(
                            "the reply to {op} does not validate: {message}: {error}"
                        ));
                    }
                    let _ = waiter.send(Err(CallError::Protocol(error)));
                    return Ok(());
                }
            }
            let outcome = match message.get("error") {
                Some(error) => Err(CallError::Protocol(error.clone())),
                None => Ok(message["result"].clone()),
            };
            let _ = waiter.send(outcome);
        }
        MessageClass::StreamItem => {
            shared
                .host
                .problem(format!("a stream item sent to a host: {message}"));
        }
    }
    Ok(())
}

fn error_reply(code: &str, message: String) -> Option<Value> {
    Some(json!({"error": {"code": code, "message": message}}))
}

/// Answer a decide request from the scenario's controller.
fn decide(shared: &Shared, request: &Value) -> Option<Value> {
    let host = &shared.host;
    let controllers = host.section("controllers");
    let name = match request.get("controller").and_then(Value::as_str) {
        Some(name) => name.to_owned(),
        None if controllers.len() == 1 => controllers.keys().next().cloned().unwrap_or_default(),
        None => String::new(),
    };
    let mut context = request.clone();
    if let Some(map) = context.as_object_mut() {
        map.remove("v");
        map.remove("op");
    }
    host.records.invoked("controller", &name, context.clone());
    let Some(controller) = controllers.get(&name) else {
        host.problem(format!(
            "a decide request for an unknown controller {name:?}"
        ));
        return error_reply("internal", format!("no controller {name:?}"));
    };
    let step = context["state"]["step"].as_u64().unwrap_or(0);
    let decisions = controller["decisions"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let Some(decision) = usize::try_from(step)
        .ok()
        .and_then(|step| decisions.get(step))
    else {
        host.problem(format!(
            "the controller {name} has no decision {step}; the request was {context}"
        ));
        return error_reply("internal", format!("the scenario has no decision {step}"));
    };
    if let Some(expect) = decision.get("expect") {
        if let Err(mismatch) = pattern::check(expect, Some(&context), "") {
            host.problem(format!(
                "decide request {step} of {name} does not match: {mismatch}"
            ));
            return error_reply("internal", format!("unexpected decide request: {mismatch}"));
        }
    }
    if let Some(error) = decision.get("error") {
        return Some(json!({"error": error}));
    }
    let vars = Vars::new();
    let mut state = json!({"step": step + 1});
    if let Some(Value::Object(extra)) = decision.get("state") {
        for (key, value) in extra {
            state[key] = value.clone();
        }
    }
    let rendered = decision
        .get("action")
        .map(|action| pattern::expand(action, &vars, Some(&context)))
        .transpose()
        .and_then(|action| {
            decision
                .get("emit")
                .map(|emit| pattern::expand(emit, &vars, Some(&context)))
                .transpose()
                .map(|emit| (action, emit))
        });
    match rendered {
        Ok((Some(action), emit)) => {
            let mut reply = json!({"state": state, "action": action});
            if let Some(emit) = emit {
                reply["emit"] = emit;
            }
            Some(reply)
        }
        Ok((None, _)) => error_reply("internal", "a decision without an action".into()),
        Err(problem) => {
            host.problem(format!("decision {step} of {name}: {problem}"));
            error_reply("internal", problem)
        }
    }
}

/// Answer an invoke request for a tool, model or policy of the scenario.
fn invoke(shared: &Shared, request: &Value, flag: &Flag) -> Option<Value> {
    let host = &shared.host;
    let capability = request["capability"].as_str().unwrap_or_default();
    let (kind, name) = capability.split_once(':').unwrap_or(("", capability));
    let section = match kind {
        "tool" => "tools",
        "model" => "models",
        "policy" => "policies",
        _ => "",
    };
    let Some(spec) = host.section(section).get(name).cloned() else {
        if shared.strict {
            host.problem(format!(
                "an invoke of {capability}, which the host does not serve"
            ));
        }
        return Some(json!({"error": {"code": "unsupported_capability",
            "message": format!("this host does not serve {capability}"),
            "data": {"capability": capability}}}));
    };
    let context = match kind {
        "tool" => {
            let mut context = json!({"args": request["args"]});
            if let Some(workspace) = request.pointer("/handles/workspace") {
                context["workspace"] = workspace.clone();
            }
            context
        }
        "model" => json!({"args": request["args"]}),
        _ => request["args"].clone(),
    };
    let index = host.records.invoked(kind, name, context.clone());
    if kind == "policy" {
        let rules = spec["rules"].as_array().cloned().unwrap_or_default();
        let rule = rules.iter().find(|rule| match rule.get("when") {
            Some(when) => pattern::check(when, Some(&context), "").is_ok(),
            None => true,
        });
        let Some(rule) = rule else {
            return Some(
                json!({"value": {"decision": "deny", "reason": "no rule of the scenario's policy matches"}}),
            );
        };
        // A rule with `block` never answers on its own: like a `block` reply of a tool.
        if rule.get("block").is_some() {
            return blocked(shared, request, flag, kind, name, capability);
        }
        let mut decision = json!({"decision": rule["decision"]});
        for member in ["reason", "deadline_ms"] {
            if let Some(value) = rule.get(member) {
                decision[member] = value.clone();
            }
        }
        return Some(json!({"value": decision}));
    }
    let replies = spec["replies"].as_array().cloned().unwrap_or_default();
    let position = usize::try_from(index)
        .unwrap_or(usize::MAX)
        .min(replies.len().saturating_sub(1));
    let Some(reply) = replies.get(position) else {
        return error_reply("internal", "the scenario gives no reply".into());
    };
    let vars = Vars::new();
    let id = request["id"].clone();
    for delta in reply["progress"].as_array().cloned().unwrap_or_default() {
        match pattern::expand(&delta, &vars, Some(&context)) {
            Ok(delta) => shared.write(&json!({"v": 1, "id": id, "delta": delta})),
            Err(problem) => host.problem(format!("{capability}: {problem}")),
        }
    }
    if reply.get("block").is_some() {
        return blocked(shared, request, flag, kind, name, capability);
    }
    if let Some(hold) = reply.get("hold").and_then(Value::as_str) {
        match host.hold(hold, flag) {
            Some(true) => {}
            Some(false) => {
                host.records.cancelled(kind, name);
                return error_reply("cancelled", format!("{capability} was cancelled"));
            }
            None => {
                return error_reply(
                    "deadline_exceeded",
                    format!("{capability} was not released"),
                )
            }
        }
    }
    if let Some(error) = reply.get("error") {
        return Some(json!({"error": error}));
    }
    match pattern::expand(&reply["value"], &vars, Some(&context)) {
        Ok(value) => {
            let mut answer = json!({"value": value});
            if let Some(evidence) = reply.get("evidence") {
                answer["evidence"] = evidence.clone();
            }
            Some(answer)
        }
        Err(problem) => {
            host.problem(format!("{capability}: {problem}"));
            error_reply("internal", problem)
        }
    }
}

/// The answer of a `block` reply or policy rule: wait until the runtime cancels the invocation
/// (a `cancel` notification, or over HTTP a refused renewal of its lease), count a cancellation
/// and reply with error `cancelled`; at the invocation's `deadline_ms` (at most 60 s), reply
/// with `deadline_exceeded` instead.
fn blocked(
    shared: &Shared,
    request: &Value,
    flag: &Flag,
    kind: &str,
    name: &str,
    capability: &str,
) -> Option<Value> {
    let deadline = request["deadline_ms"]
        .as_u64()
        .unwrap_or(60_000)
        .min(60_000);
    if flag.wait(Duration::from_millis(deadline)) {
        shared.host.records.cancelled(kind, name);
        return error_reply("cancelled", format!("{capability} was cancelled"));
    }
    error_reply(
        "deadline_exceeded",
        format!("{capability} was not cancelled"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    /// A reply with `hold` waits for the step `release` of its name (and only that name), or for
    /// a cancellation of its request; once released, a later reply with that `hold` goes at once.
    #[test]
    fn a_held_reply_waits_for_its_release_or_a_cancellation() {
        let host = Arc::new(Host::new(json!({})));
        let held = |hold: &'static str, flag: &Arc<Flag>| {
            let (host, flag) = (host.clone(), flag.clone());
            std::thread::spawn(move || host.hold(hold, &flag))
        };
        let charge = held("charge", &Arc::new(Flag::default()));
        std::thread::sleep(Duration::from_millis(200));
        assert!(!charge.is_finished(), "a held reply waits for its release");
        host.release("other");
        std::thread::sleep(Duration::from_millis(100));
        assert!(
            !charge.is_finished(),
            "the release of another hold does not let it go"
        );
        host.release("charge");
        assert_eq!(charge.join().unwrap(), Some(true));
        assert_eq!(host.hold("charge", &Flag::default()), Some(true));

        let flag = Arc::new(Flag::default());
        let cancelled = held("later", &flag);
        std::thread::sleep(Duration::from_millis(100));
        assert!(!cancelled.is_finished());
        flag.raise();
        assert_eq!(cancelled.join().unwrap(), Some(false));
    }
}
