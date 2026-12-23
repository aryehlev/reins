//! What a server says by itself: its state, the work it reports, its log, the diagnostics it
//! pushes, and the requests it makes of its client.
//!
//! All of it is one value ([`Signals`]) that can be waited on. Whether the server is ready is
//! computed from it and the time, so that the rules can be tested without a server.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::sync::watch;
use tokio::time::Instant;

use crate::config::{merge, section};
use crate::connection::End;
use crate::preset::Ready;
use crate::text::one_line;
use crate::uri;

/// How long a server without a preset must be silent before it is taken to be ready.
const QUIET: Duration = Duration::from_millis(500);
/// How long a server may take to say that a change makes it load again. Observed: up to 55 ms.
const SETTLE: Duration = Duration::from_millis(300);
/// How many settings a server may ask for at once: each may be all there are.
const MAX_ITEMS: usize = 1000;
/// How much of what a server reports is kept: files with diagnostics, work and registrations.
const MAX_KEPT: usize = 50_000;
/// How rust-analyzer says that `cargo check` could not run.
const CHECK_FAILED: &str = "cargo check failed to start:";
/// How the lines begin that say what else is wrong. They may come after that.
const OTHERS: [&str; 2] = ["\nFailed to ", "\nWorkspace `"];

/// Where a session is.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) enum Stage {
    /// It has not answered `initialize` yet.
    #[default]
    Starting,
    Up,
    Over(End),
}

/// What a server last said about itself (`experimental/serverStatus`).
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Status {
    pub quiescent: bool,
    /// Its message when it is not well.
    pub trouble: Option<String>,
    /// Why `cargo check` could not run. It takes nothing from what the server knows by itself.
    pub check: Option<String>,
}

/// The diagnostics a server last pushed for one file.
#[derive(Clone, Debug)]
pub(crate) struct Pushed {
    pub at: Instant,
    pub items: Vec<Value>,
}

#[derive(Debug)]
pub(crate) struct Signals {
    pub stage: Stage,
    /// The process is gone and its directory removed.
    pub gone: bool,
    pub status: Option<Status>,
    /// Whether it has logged that it found its source files.
    pub found: bool,
    /// The tokens of the work that goes on.
    pub work: BTreeSet<String>,
    /// How many runs of `cargo check` have begun, and when the last one did.
    pub checks: u64,
    pub began: Instant,
    /// Why the last one that could not run could not. The status forgets it when the one of
    /// another project ends well.
    pub unchecked: Option<String>,
    /// When the last work began, went on or ended, or could begin because of a first file.
    pub heard: Instant,
    /// Not ready before this, whatever it says.
    pub settles: Option<Instant>,
    /// How many questions of [`Session::hear`](crate::session::Session::hear) have no answer.
    pub unheard: usize,
    /// The requests it registered to answer after its start, by the ID of the registration.
    pub registered: BTreeMap<String, String>,
    /// By absolute path.
    pub pushed: BTreeMap<String, Pushed>,
}

/// When something is the case, as far as is known now.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum When {
    Now,
    /// Then, if nothing happens until then.
    At(Instant),
    /// Only something the server says can make it so.
    Event,
}

impl When {
    /// At `at`, which may be over.
    pub fn from(at: Instant, now: Instant) -> Self {
        if at <= now {
            When::Now
        } else {
            When::At(at)
        }
    }
}

impl Signals {
    /// When the server can be asked.
    pub fn ready(&self, ready: Ready, now: Instant) -> When {
        let quiet = match (ready, &self.status) {
            _ if self.stage != Stage::Up || self.unheard > 0 => return When::Event,
            (Ready::Status, None) => return When::Event,
            (Ready::Status | Ready::Quiet, Some(status)) if !status.quiescent => {
                return When::Event
            }
            (Ready::Log, _) if !self.found => return When::Event,
            (Ready::Quiet, None) if !self.work.is_empty() => return When::Event,
            (Ready::Quiet, None) => Some(self.heard + QUIET),
            _ => None,
        };
        let at = quiet.into_iter().chain(self.settles).max();
        at.map_or(When::Now, |at| When::from(at, now))
    }

    /// The server was told of a change that can make it load again: what it said before does not
    /// count until it had time to say so.
    pub fn settle(&mut self) {
        self.settles = Some(Instant::now() + SETTLE);
    }

    /// Whether the server registered to answer `method`.
    pub fn answers(&self, method: &str) -> bool {
        self.registered.values().any(|answered| answered == method)
    }

    /// Whether a run of `cargo check` goes on.
    pub fn checking(&self) -> bool {
        self.work.iter().any(|token| is_check(token))
    }
}

fn is_check(token: &str) -> bool {
    token.contains("flycheck")
}

/// The part of a client that listens to its server.
#[derive(Debug)]
pub(crate) struct Events {
    pub signals: watch::Sender<Signals>,
    settings: Value,
    /// `workspaceFolders`, once they are known.
    pub folders: OnceLock<Value>,
    /// Settings of single folders, by path: they count more than the others.
    pub scoped: OnceLock<BTreeMap<String, Value>>,
}

impl Events {
    pub fn new(settings: Value) -> Self {
        let signals = Signals {
            stage: Stage::Starting,
            gone: false,
            status: None,
            found: false,
            work: BTreeSet::new(),
            checks: 0,
            began: Instant::now(),
            unchecked: None,
            heard: Instant::now(),
            settles: None,
            unheard: 0,
            registered: BTreeMap::new(),
            pushed: BTreeMap::new(),
        };
        Self {
            signals: watch::channel(signals).0,
            settings,
            folders: OnceLock::new(),
            scoped: OnceLock::new(),
        }
    }

    /// Wait until `when` says now, but not beyond `until`: false when that comes first. Fails when
    /// the session is over.
    pub async fn wait(
        &self,
        until: Instant,
        when: impl Fn(&Signals, Instant) -> When,
    ) -> Result<bool, End> {
        let mut signals = self.signals.subscribe();
        loop {
            let now = Instant::now();
            let next = {
                let signals = signals.borrow_and_update();
                if let Stage::Over(end) = &signals.stage {
                    return Err(end.clone());
                }
                when(&signals, now)
            };
            let wake = match next {
                When::Now => return Ok(true),
                _ if now >= until => return Ok(false),
                When::At(at) => at.min(until),
                When::Event => until,
            };
            // The sender lives in `self`.
            let _ = tokio::time::timeout_at(wake, signals.changed()).await;
        }
    }

    /// A notification.
    pub fn told(&self, method: &str, params: &Value) {
        match method {
            "$/progress" => self.progress(params),
            "experimental/serverStatus" => {
                let well = params["health"]
                    .as_str()
                    .is_none_or(|health| health == "ok");
                let message = params["message"].as_str().unwrap_or("no reason given");
                let (message, check) = match message.split_once(CHECK_FAILED) {
                    Some((before, said)) => {
                        let others = OTHERS.iter().filter_map(|start| said.find(start));
                        let (said, after) = said.split_at(others.min().unwrap_or(said.len()));
                        // What cargo itself said comes last.
                        let said = said.rsplit("error: ").next().unwrap_or(said);
                        (format!("{before}{after}"), said.split("help: ").next())
                    }
                    None => (message.to_owned(), None),
                };
                let message = one_line(&message);
                let status = Status {
                    quiescent: params["quiescent"].as_bool().unwrap_or(true),
                    trouble: (!well && !(message.is_empty() && check.is_some())).then_some(message),
                    check: check.map(one_line),
                };
                self.signals.send_modify(|signals| {
                    if !status.quiescent {
                        // It has said what the wait was for.
                        signals.settles = None;
                    }
                    let before = signals.status.replace(status.clone());
                    if before.and_then(|before| before.check) != status.check {
                        signals.unchecked = status.check.or(signals.unchecked.take());
                    }
                });
            }
            "window/logMessage" => {
                if params["message"].as_str().is_some_and(is_found) {
                    self.signals.send_modify(|signals| signals.found = true);
                }
            }
            "textDocument/publishDiagnostics" => {
                let path = params["uri"].as_str();
                let path = path.and_then(|uri| uri::to_path(uri, cfg!(windows)));
                if let (Some(path), Value::Array(items)) = (path, &params["diagnostics"]) {
                    let items = items.iter().filter(|item| is_problem(item)).cloned();
                    let pushed = Pushed {
                        at: Instant::now(),
                        items: items.collect(),
                    };
                    self.signals.send_modify(|signals| {
                        signals.pushed.insert(path, pushed);
                    });
                }
            }
            _ => {}
        }
    }

    fn progress(&self, params: &Value) {
        let token = params["token"].to_string();
        let kind = params["value"]["kind"].as_str().unwrap_or_default();
        self.signals.send_modify(|signals| {
            signals.heard = Instant::now();
            match kind {
                "begin" => {
                    if is_check(&token) {
                        signals.checks += 1;
                        signals.began = signals.heard;
                    }
                    signals.work.insert(token);
                }
                "end" => {
                    signals.work.remove(&token);
                }
                _ => {}
            }
        });
    }

    /// Whether the server has reported more than is kept.
    pub fn overflows(&self) -> bool {
        let signals = self.signals.borrow();
        signals.pushed.len() + signals.work.len() + signals.registered.len() > MAX_KEPT
    }

    /// The answer to a request of the server, or a code and a message. The server only ever
    /// changes what it holds in memory: edits are refused.
    pub fn asked(&self, method: &str, params: &Value) -> Result<Value, (i64, &'static str)> {
        let registrations = |member: &str| -> Vec<(String, String)> {
            let items = params[member].as_array().into_iter().flatten();
            let method = |item: &Value| item["method"].as_str().map(str::to_owned);
            items
                .filter_map(|item| Some((item["id"].to_string(), method(item)?)))
                .collect()
        };
        match method {
            "workspace/configuration" => {
                let items = params["items"].as_array();
                if items.is_some_and(|items| items.len() > MAX_ITEMS) {
                    return Err((-32602, "it asks for too many settings at once"));
                }
                let items = items.into_iter().flatten();
                let setting = |item: &Value| {
                    let mut value = section(&self.settings, item["section"].as_str());
                    let folder = item["scopeUri"].as_str();
                    let folder = folder.and_then(|uri| uri::to_path(uri, cfg!(windows)));
                    let scoped = folder.and_then(|path| self.scoped.get()?.get(&path));
                    if let Some(scoped) = scoped {
                        merge(&mut value, scoped);
                    }
                    value
                };
                Ok(items.map(setting).collect())
            }
            "client/registerCapability" => {
                let added = registrations("registrations");
                self.signals
                    .send_modify(|signals| signals.registered.extend(added));
                Ok(Value::Null)
            }
            "client/unregisterCapability" => {
                // The protocol has the member's name misspelt.
                let mut removed = registrations("unregisterations");
                removed.extend(registrations("unregistrations"));
                self.signals.send_modify(|signals| {
                    for (id, _) in &removed {
                        signals.registered.remove(id);
                    }
                });
                Ok(Value::Null)
            }
            "window/workDoneProgress/create" | "window/showMessageRequest" => Ok(Value::Null),
            "workspace/workspaceFolders" => Ok(self.folders.get().cloned().unwrap_or_default()),
            "workspace/applyEdit" => Ok(json!({
                "applied": false,
                "failureReason": "this client does not change files",
            })),
            "window/showDocument" => Ok(json!({"success": false})),
            _ if method.starts_with("workspace/") && method.ends_with("/refresh") => {
                Ok(Value::Null)
            }
            _ => Err((-32601, "this client does not have that method")),
        }
    }
}

/// Whether a diagnostic is an error or a warning. One without a severity is taken for an error.
pub(crate) fn is_problem(item: &Value) -> bool {
    item["severity"].as_u64().is_none_or(|level| level <= 2)
}

/// Whether it is pyright's `Found 12 source files` or `No source files found`.
fn is_found(message: &str) -> bool {
    let number = message.strip_prefix("Found ").unwrap_or_default();
    let number = number.trim_start_matches(|c: char| c.is_ascii_digit());
    message.starts_with("No source files found") || number.starts_with(" source file")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn events() -> Events {
        let events = Events::new(json!({"python": {"analysis": {"level": 1}}}));
        events
            .signals
            .send_modify(|signals| signals.stage = Stage::Up);
        events
    }

    fn ready(events: &Events, ready: Ready, after: u64) -> bool {
        let signals = events.signals.borrow();
        let now = Instant::now() + Duration::from_millis(after);
        signals.ready(ready, now) == When::Now
    }

    fn progress(events: &Events, token: &str, kind: &str) {
        let value = json!({"token": token, "value": {"kind": kind}});
        events.told("$/progress", &value);
    }

    fn status(events: &Events, health: &str, quiescent: bool) {
        let value = json!({"health": health, "quiescent": quiescent, "message": "a\nb"});
        events.told("experimental/serverStatus", &value);
    }

    #[test]
    fn a_server_with_a_status_is_ready_when_it_says_so() {
        let events = events();
        assert!(
            !ready(&events, Ready::Status, 10_000),
            "it has said nothing"
        );
        status(&events, "warning", false);
        assert!(!ready(&events, Ready::Status, 10_000));
        assert!(!ready(&events, Ready::Quiet, 10_000));
        status(&events, "ok", true);
        assert!(ready(&events, Ready::Status, 0) && ready(&events, Ready::Quiet, 0));
        // Told of a new file: it may load again, and gets a moment to say so.
        events.signals.send_modify(Signals::settle);
        assert!(!ready(&events, Ready::Status, 250));
        assert!(ready(&events, Ready::Status, 350));
        status(&events, "ok", false);
        assert!(!ready(&events, Ready::Status, 350));
        status(&events, "error", true);
        assert!(ready(&events, Ready::Status, 0), "nothing more to wait for");
        let trouble = events.signals.borrow().status.clone().unwrap().trouble;
        assert_eq!(trouble.as_deref(), Some("a b"));

        // That cargo could not check the code says nothing about what the server knows.
        let failed =
            "cargo check failed to start: Cargo watcher failed: (exit 101): error: no lock\n\n";
        let said = |message: String| {
            let status = json!({"health": "warning", "quiescent": true, "message": message});
            events.told("experimental/serverStatus", &status);
            let status = events.signals.borrow().status.clone().unwrap();
            (status.trouble, status.check)
        };
        let no_lock = Some("no lock".to_owned());
        assert_eq!(said(failed.to_owned()), (None, no_lock.clone()));
        assert_eq!(
            said(format!("a\n{failed}")),
            (Some("a".to_owned()), no_lock.clone())
        );
        // What it knows is not all when it could not load the project either.
        let metadata = "Failed to read Cargo metadata with dependencies for `/w/Cargo.toml`: x";
        let (trouble, check) = said(format!("{failed}{metadata}\n\nWorkspace `w` is old\n\n"));
        assert_eq!(trouble.unwrap(), format!("{metadata} Workspace `w` is old"));
        assert_eq!(check, no_lock);
    }

    #[test]
    fn a_server_without_a_sign_is_ready_when_it_has_been_silent() {
        let events = events();
        assert!(!ready(&events, Ready::Quiet, 400) && ready(&events, Ready::Quiet, 600));
        progress(&events, "a", "begin");
        progress(&events, "b", "begin");
        progress(&events, "a", "end");
        assert!(!ready(&events, Ready::Quiet, 10_000), "b goes on");
        progress(&events, "b", "end");
        assert!(!ready(&events, Ready::Quiet, 400) && ready(&events, Ready::Quiet, 600));
        assert_eq!(events.signals.borrow().checks, 0);
        progress(&events, "x/flycheck/0", "begin");
        assert!(events.signals.borrow().checking());
    }

    #[test]
    fn nothing_is_ready_before_initialize_was_answered() {
        let events = Events::new(Value::Null);
        status(&events, "ok", true);
        for way in [Ready::Waits, Ready::Status, Ready::Log, Ready::Quiet] {
            assert!(!ready(&events, way, 10_000), "{way:?}");
        }
    }

    #[test]
    fn the_log_line_of_pyright_makes_it_ready() {
        for (message, found) in [
            ("Found 12 source files", true),
            ("Found 1 source file", true),
            ("No source files found.", true),
            ("Found no configuration", false),
            ("Loading", false),
        ] {
            let events = events();
            events.told("window/logMessage", &json!({ "message": message }));
            assert_eq!(ready(&events, Ready::Log, 0), found, "{message}");
        }
    }

    #[test]
    fn requests_of_a_server_get_an_answer_that_changes_nothing() {
        let events = events();
        let ask = |method: &str, params: Value| events.asked(method, &params);
        let items = json!({"items": [{"section": "python.analysis"}, {"section": "x"}, {}]});
        assert_eq!(
            ask("workspace/configuration", items).unwrap(),
            json!([{"level": 1}, null, {"python": {"analysis": {"level": 1}}}])
        );
        let many = |count: usize| {
            let items = json!({"items": vec![json!({}); count]});
            ask("workspace/configuration", items).map(|answer| answer.as_array().unwrap().len())
        };
        assert_eq!(many(1000), Ok(1000));
        assert_eq!(many(1001).unwrap_err().0, -32602);
        let edit = ask("workspace/applyEdit", json!({})).unwrap();
        assert_eq!(edit["applied"], false);
        assert_eq!(
            ask("window/showDocument", json!({})).unwrap()["success"],
            false
        );
        assert_eq!(
            ask("workspace/diagnostic/refresh", Value::Null),
            Ok(Value::Null)
        );
        assert_eq!(ask("x/y", Value::Null).unwrap_err().0, -32601);
        let pull = |id: &str| json!({"id": id, "method": "textDocument/diagnostic"});
        // The new registration comes before the old one is removed.
        ask(
            "client/registerCapability",
            json!({"registrations": [pull("1")]}),
        )
        .unwrap();
        ask(
            "client/registerCapability",
            json!({"registrations": [pull("2")]}),
        )
        .unwrap();
        let old = json!({"unregisterations": [pull("1")]});
        ask("client/unregisterCapability", old).unwrap();
        assert!(events.signals.borrow().answers("textDocument/diagnostic"));
        assert_eq!(events.signals.borrow().registered.len(), 1);
    }
}
