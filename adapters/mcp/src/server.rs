//! One MCP server: its process, its session and its tools.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use reins_core::call::{CancelToken, DeltaSink};
use reins_core::error::errors;
use reins_protocol::common::{JsonSchema, ToolSpec};
use reins_protocol::schema::CompiledSchema;
use reins_protocol::{ErrorCode, ErrorObject};
use serde_json::{Map, Value};
use tokio::time::Instant;

use crate::config::{ConfigError, McpOptions, ServerConfig};
use crate::connection::{Connection, Ended, Reply};
use crate::content::cut;
use crate::jsonrpc::RpcError;
use crate::process::Launch;
pub use crate::session::Era;
use crate::session::{self, Session};
use crate::tool::McpTool;

/// The largest input or output schema of a tool that is accepted, serialized.
const MAX_SCHEMA_BYTES: usize = 256 * 1024;
/// The deepest nesting of a schema that is accepted.
const MAX_SCHEMA_DEPTH: usize = 64;
/// The longest description of a tool that is offered whole; a longer one is cut here.
pub(crate) const MAX_DESCRIPTION_BYTES: usize = 8 * 1024;

/// Why a call failed.
pub(crate) enum CallError {
    /// A Reins error.
    Error(ErrorObject),
    /// The server answered with a JSON-RPC error, converted with the call's context
    /// ([`crate::content::refused`]).
    Rpc(RpcError),
}

impl From<ErrorObject> for CallError {
    fn from(error: ErrorObject) -> Self {
        CallError::Error(error)
    }
}

/// What the handshake established about a server.
#[derive(Clone, Debug, PartialEq)]
pub struct ServerInfo {
    /// Its era.
    pub era: Era,
    /// The MCP version spoken with it.
    pub protocol_version: String,
    /// Its `Implementation` (name, version, ...), as it described itself.
    pub server: Option<Value>,
    /// Its instructions for models, when it gave any.
    pub instructions: Option<String>,
}

/// A tool the server lists that is not offered, and why.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SkippedTool {
    /// Its MCP name, or `#<index>` when it has none.
    pub name: String,
    /// Why it is not offered.
    pub reason: String,
}

/// A server that could not be started.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StartError {
    /// What went wrong.
    pub message: String,
}

impl std::fmt::Display for StartError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for StartError {}

/// One tool of the server, as offered.
pub(crate) struct ToolDef {
    pub mcp_name: String,
    pub spec: ToolSpec,
    pub output_schema: Option<CompiledSchema>,
    pub annotations: Option<Value>,
    pub definition: Value,
}

struct Live {
    connection: Arc<Connection>,
    session: Session,
}

#[derive(Default)]
struct Listing {
    tools: Vec<Arc<ToolDef>>,
    skipped: Vec<SkippedTool>,
    info: Option<ServerInfo>,
}

struct State {
    live: Option<Arc<Live>>,
    stopped: bool,
}

/// Why no connection is available for a call.
enum Unavailable {
    Stopped,
    Start(String),
    Deadline,
    Cancelled,
}

enum Bounded<T> {
    Done(T),
    Deadline,
    Cancelled,
}

/// Run `future` until it finishes, `until` passes or `cancel` is cancelled.
async fn bounded<F: Future>(
    future: F,
    until: Option<Instant>,
    cancel: Option<&CancelToken>,
) -> Bounded<F::Output> {
    let cancelled = async {
        match cancel {
            Some(cancel) => cancel.cancelled().await,
            None => std::future::pending().await,
        }
    };
    let deadline = async {
        match until {
            Some(until) => tokio::time::sleep_until(until).await,
            None => std::future::pending().await,
        }
    };
    tokio::select! {
        biased;
        () = cancelled => Bounded::Cancelled,
        () = deadline => Bounded::Deadline,
        output = future => Bounded::Done(output),
    }
}

/// An MCP server, started on demand.
///
/// [`start`](McpServer::start) starts the process, detects the server's era, opens the session
/// and lists its tools; [`tools`](McpServer::tools) then offers them. A call through one of the
/// tools starts the server when it is not running (again, after it exited).
/// [`stop`](McpServer::stop) ends it for good.
pub struct McpServer {
    name: String,
    label: String,
    config: ServerConfig,
    options: McpOptions,
    launch: Launch,
    /// The running server and whether the server was stopped. Never held across an await, so
    /// that [`McpServer::stop`] never waits for a start in progress.
    state: Mutex<State>,
    /// Held by the one start in progress (for up to [`McpOptions::init_ms`]): concurrent calls
    /// wait for it instead of starting processes of their own.
    starting: tokio::sync::Mutex<()>,
    listing: Mutex<Listing>,
    starts: AtomicU64,
    /// Cancelled by [`McpServer::stop`], so that a start in progress gives up at its next step.
    halted: CancelToken,
}

impl std::fmt::Debug for McpServer {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("McpServer")
            .field("name", &self.name)
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl McpServer {
    /// A server named `name` (`[A-Za-z0-9_-]`, at most 64 characters, not starting with `-`)
    /// configured by `config`. Nothing starts yet; the configuration is checked, the program
    /// looked up and the environment resolved now.
    pub fn new(
        name: impl Into<String>,
        config: ServerConfig,
        options: McpOptions,
    ) -> Result<Arc<Self>, ConfigError> {
        let name = name.into();
        let launch = Launch::prepare(
            &name,
            &config,
            &options.environment,
            options.launcher.clone(),
        )?;
        Ok(Arc::new(Self {
            label: format!("the MCP server {name}"),
            name,
            config,
            options,
            launch,
            state: Mutex::new(State {
                live: None,
                stopped: false,
            }),
            starting: tokio::sync::Mutex::new(()),
            listing: Mutex::new(Listing::default()),
            starts: AtomicU64::new(0),
            halted: CancelToken::new(),
        }))
    }

    /// The server's name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The server's configuration.
    pub fn config(&self) -> &ServerConfig {
        &self.config
    }

    /// Start the server unless it is running: the process, the version probe, the handshake and
    /// the tool listing, within [`McpOptions::init_ms`].
    pub async fn start(&self) -> Result<(), StartError> {
        match self.live(None, None).await {
            Ok(_) => Ok(()),
            Err(Unavailable::Start(message)) => Err(StartError { message }),
            Err(Unavailable::Stopped) => Err(StartError {
                message: format!("{} was stopped", self.label),
            }),
            Err(Unavailable::Deadline | Unavailable::Cancelled) => Err(StartError {
                message: format!("{} did not start", self.label),
            }),
        }
    }

    /// The tools of the latest listing. Empty before the first [`start`](McpServer::start).
    pub fn tools(self: &Arc<Self>) -> Vec<Arc<McpTool>> {
        self.lock_listing()
            .tools
            .iter()
            .map(|definition| Arc::new(McpTool::new(self.clone(), definition.clone())))
            .collect()
    }

    /// The tool with the MCP name `name` (not `mcp.<server>.<name>`), from the latest listing.
    pub fn tool(self: &Arc<Self>, name: &str) -> Option<Arc<McpTool>> {
        self.lock_listing()
            .tools
            .iter()
            .find(|definition| definition.mcp_name == name)
            .map(|definition| Arc::new(McpTool::new(self.clone(), definition.clone())))
    }

    /// The tools of the latest listing that are not offered, and why.
    pub fn skipped(&self) -> Vec<SkippedTool> {
        self.lock_listing().skipped.clone()
    }

    /// What the latest handshake established. `None` before the first start.
    pub fn info(&self) -> Option<ServerInfo> {
        self.lock_listing().info.clone()
    }

    /// How many processes of the server were started so far.
    pub fn starts(&self) -> u64 {
        self.starts.load(Ordering::SeqCst)
    }

    /// The process ID of the running server (or of its launcher, which executes it in its
    /// place), when one is running.
    pub async fn pid(&self) -> Option<u32> {
        self.lock_state()
            .live
            .as_ref()
            .filter(|live| live.connection.ended().is_none())
            .and_then(|live| live.connection.pid())
    }

    /// Stop the server for good: close its input, then SIGTERM and SIGKILL its process group
    /// when it does not exit within [`McpOptions::stop_ms`] each. A start in progress is given
    /// up at once and its process killed. Calls in flight fail with `internal`; later calls too.
    ///
    /// It does not wait for a start in progress: the start sees that the server was stopped at
    /// its next step (between two tools of the listing at the latest) and kills its process.
    pub async fn stop(&self) {
        self.halted.cancel();
        let live = {
            let mut state = self.lock_state();
            state.stopped = true;
            state.live.take()
        };
        if let Some(live) = live {
            live.connection
                .stop(Duration::from_millis(self.options.stop_ms))
                .await;
        }
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// The running server, if one is; `Err` once the server was stopped.
    fn running(&self) -> Result<Option<Arc<Live>>, Unavailable> {
        let mut state = self.lock_state();
        if state.stopped {
            return Err(Unavailable::Stopped);
        }
        match &state.live {
            Some(live) if live.connection.ended().is_none() => Ok(Some(live.clone())),
            _ => {
                state.live = None;
                Ok(None)
            }
        }
    }

    fn lock_listing(&self) -> std::sync::MutexGuard<'_, Listing> {
        self.listing
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn say(&self, line: &str) {
        self.options.say(&format!("[{}] {line}", self.label));
    }

    /// The running server, started when it is not running.
    async fn live(
        &self,
        until: Option<Instant>,
        cancel: Option<&CancelToken>,
    ) -> Result<Arc<Live>, Unavailable> {
        // A start that `stop` interrupts is dropped: its connection, if any, kills the process.
        tokio::select! {
            biased;
            () = self.halted.cancelled() => Err(Unavailable::Stopped),
            live = self.live_until_stopped(until, cancel) => live,
        }
    }

    async fn live_until_stopped(
        &self,
        until: Option<Instant>,
        cancel: Option<&CancelToken>,
    ) -> Result<Arc<Live>, Unavailable> {
        if let Some(live) = self.running()? {
            return Ok(live);
        }
        let _starting = match bounded(self.starting.lock(), until, cancel).await {
            Bounded::Done(starting) => starting,
            Bounded::Deadline => return Err(Unavailable::Deadline),
            Bounded::Cancelled => return Err(Unavailable::Cancelled),
        };
        // Another call may have started it while this one waited.
        if let Some(live) = self.running()? {
            return Ok(live);
        }
        let init = Duration::from_millis(self.options.init_ms);
        match bounded(tokio::time::timeout(init, self.open()), until, cancel).await {
            Bounded::Done(Ok(Ok(live))) => {
                let live = Arc::new(live);
                let mut state = self.lock_state();
                if state.stopped {
                    // Stopped while it started: dropping the connection kills the process.
                    return Err(Unavailable::Stopped);
                }
                state.live = Some(live.clone());
                Ok(live)
            }
            Bounded::Done(Ok(Err(message))) => Err(Unavailable::Start(message)),
            Bounded::Done(Err(_)) => Err(Unavailable::Start(format!(
                "{} did not start within {} ms",
                self.label, self.options.init_ms
            ))),
            Bounded::Deadline => Err(Unavailable::Deadline),
            Bounded::Cancelled => Err(Unavailable::Cancelled),
        }
    }

    fn connect(&self) -> Result<Arc<Connection>, String> {
        let connection = Connection::start(
            &self.launch,
            self.label.clone(),
            self.options.diagnostics.clone(),
            Duration::from_millis(self.options.stop_ms),
        )
        .map_err(|error| format!("{}: {error}", self.label))?;
        self.starts.fetch_add(1, Ordering::SeqCst);
        Ok(connection)
    }

    /// Start a process and open a session with it.
    async fn open(&self) -> Result<Live, String> {
        let probe = Duration::from_millis(self.options.probe_ms);
        let say = |line: &str| self.say(line);
        let mut connection = self.connect()?;
        let opened = match session::open(&connection, &self.label, probe, false, &say).await {
            Err(session::Failure::EndedDuringProbe(how)) => {
                // Some legacy servers exit on any request before `initialize`.
                self.say(&format!(
                    "{} during the version probe: a legacy server; starting it again for initialize",
                    how.describe("it")
                ));
                connection = self.connect()?;
                session::open(&connection, &self.label, probe, true, &say).await
            }
            other => other,
        };
        let session = match opened {
            Ok(session) => session,
            Err(failure) => {
                connection.kill().await;
                return Err(match failure {
                    session::Failure::Failed(message) => message,
                    session::Failure::EndedDuringProbe(how) => how.describe(&self.label),
                });
            }
        };
        let listed = match session::list_tools(&connection, &session, &self.label).await {
            Ok(listed) => listed,
            Err(message) => {
                connection.kill().await;
                return Err(message);
            }
        };
        let (tools, skipped) = self.define(listed).await;
        for skip in &skipped {
            self.say(&format!(
                "does not offer the tool {}: {}",
                skip.name, skip.reason
            ));
        }
        for configured in self.config.tools.keys() {
            if !tools.iter().any(|tool| &tool.mcp_name == configured) {
                self.say(&format!(
                    "the configuration names the tool {configured}, which the server does not offer"
                ));
            }
        }
        *self.lock_listing() = Listing {
            tools,
            skipped,
            info: Some(ServerInfo {
                era: session.era,
                protocol_version: session.version.clone(),
                server: session.server.clone(),
                instructions: session.instructions.clone(),
            }),
        };
        Ok(Live {
            connection,
            session,
        })
    }

    /// The tools of a listing that can be offered, and the others with the reason. It yields
    /// after every tool, so that [`McpOptions::init_ms`] and [`McpServer::stop`] bound it: a
    /// listing of [`session::MAX_TOOLS`] tools with schemas at the limits takes a while to
    /// compile.
    async fn define(&self, listed: Vec<Value>) -> (Vec<Arc<ToolDef>>, Vec<SkippedTool>) {
        let mut counts: BTreeMap<String, usize> = BTreeMap::new();
        for tool in &listed {
            if let Some(name) = tool.get("name").and_then(Value::as_str) {
                *counts.entry(name.to_owned()).or_default() += 1;
            }
        }
        let mut reported: BTreeSet<String> = BTreeSet::new();
        let mut tools = Vec::new();
        let mut skipped = Vec::new();
        for (index, tool) in listed.into_iter().enumerate() {
            let name = tool.get("name").and_then(Value::as_str).map(str::to_owned);
            let Some(name) = name else {
                skipped.push(SkippedTool {
                    name: format!("#{index}"),
                    reason: "it has no name".to_owned(),
                });
                continue;
            };
            if counts.get(&name).copied().unwrap_or(0) > 1 {
                if reported.insert(name.clone()) {
                    skipped.push(SkippedTool {
                        name,
                        reason: "the server lists more than one tool of this name".to_owned(),
                    });
                }
                continue;
            }
            match self.define_one(&name, tool) {
                Ok(definition) => tools.push(Arc::new(definition)),
                Err(reason) => skipped.push(SkippedTool { name, reason }),
            }
            tokio::task::yield_now().await;
        }
        (tools, skipped)
    }

    fn define_one(&self, name: &str, tool: Value) -> Result<ToolDef, String> {
        let Some(reins_name) = crate::tool_name(&self.name, name) else {
            return Err(format!(
                "{name:?} cannot be offered as mcp.{}.<tool>: a tool name is 1 to 128 characters from A-Z a-z 0-9 _ - . and the whole name at most 128",
                self.name
            ));
        };
        let input = match tool.get("inputSchema") {
            Some(schema @ Value::Object(object))
                if object.get("type") == Some(&Value::String("object".to_owned())) =>
            {
                schema.clone()
            }
            Some(_) => {
                return Err(
                    "its inputSchema is not an object schema with \"type\": \"object\"".to_owned(),
                )
            }
            None => return Err("it has no inputSchema".to_owned()),
        };
        compile(&input).map_err(|reason| format!("its inputSchema cannot be used: {reason}"))?;
        let output_schema = match tool.get("outputSchema") {
            None | Some(Value::Null) => None,
            Some(schema @ Value::Object(_)) => Some(
                compile(schema)
                    .map_err(|reason| format!("its outputSchema cannot be used: {reason}"))?,
            ),
            Some(_) => return Err("its outputSchema is not an object".to_owned()),
        };
        let annotations = tool
            .get("annotations")
            .filter(|value| value.is_object())
            .cloned();
        let text = |value: Option<&Value>| {
            value
                .and_then(Value::as_str)
                .filter(|text| !text.trim().is_empty())
                .map(str::to_owned)
        };
        let mut description = text(tool.get("description"))
            .or_else(|| text(tool.get("title")))
            .or_else(|| text(annotations.as_ref().and_then(|value| value.get("title"))))
            .unwrap_or_else(|| format!("The tool {name} of the MCP server {}.", self.name));
        if description.len() > MAX_DESCRIPTION_BYTES {
            self.say(&format!(
                "the description of the tool {name} is {} bytes long; it is cut at {MAX_DESCRIPTION_BYTES}",
                description.len()
            ));
            description = format!("{} ...", cut(&description, MAX_DESCRIPTION_BYTES));
        }
        let input_schema = JsonSchema::new(input).map_err(|error| error.to_string())?;
        Ok(ToolDef {
            mcp_name: name.to_owned(),
            spec: ToolSpec {
                name: reins_name,
                description,
                input_schema,
                output_schema: None,
                effects: self.config.effects_of(name),
                idempotent: self.config.idempotent_of(name),
                isolation: None,
                path_args: None,
            },
            output_schema,
            annotations,
            definition: tool,
        })
    }

    /// Call the MCP tool `tool`. A server that is not running is started first; an idempotent
    /// call in flight when the server exits is sent once more to a new process.
    pub(crate) async fn call_tool(
        &self,
        tool: &str,
        arguments: Map<String, Value>,
        deadline_ms: u64,
        idempotent: bool,
        progress: &DeltaSink,
        cancel: &CancelToken,
    ) -> Result<Value, CallError> {
        let what = format!("the MCP tool {tool} of the server {}", self.name);
        let until = (deadline_ms > 0).then(|| Instant::now() + Duration::from_millis(deadline_ms));
        let mut resent = false;
        let mut unsent = 0u32;
        loop {
            let live = match self.live(until, Some(cancel)).await {
                Ok(live) => live,
                Err(Unavailable::Cancelled) => return Err(errors::cancelled(&what).into()),
                Err(Unavailable::Deadline) => {
                    return Err(errors::deadline_exceeded(&what, deadline_ms).into())
                }
                Err(Unavailable::Stopped) => {
                    return Err(errors::internal(format!("{} was stopped", self.label)).into())
                }
                Err(Unavailable::Start(message)) => {
                    return Err(self.unavailable(tool, message).into())
                }
            };
            let mut params = Map::new();
            params.insert("name".to_owned(), Value::String(tool.to_owned()));
            params.insert("arguments".to_owned(), Value::Object(arguments.clone()));
            let call = match live.connection.call(
                "tools/call",
                live.session.params(params),
                Some(progress.clone()),
            ) {
                Ok(call) => call,
                // It ended a moment ago and the call was not sent: start it again.
                Err(_) if unsent < 2 => {
                    unsent += 1;
                    continue;
                }
                Err(how) => return Err(self.unavailable(tool, how.describe(&self.label)).into()),
            };
            let id = call.id;
            let reply = match bounded(call.reply, until, Some(cancel)).await {
                Bounded::Done(Ok(reply)) => reply,
                Bounded::Done(Err(_)) => Reply::Gone(Ended::Exited),
                Bounded::Cancelled => {
                    live.connection.cancel(id, "the call was cancelled");
                    return Err(errors::cancelled(&what).into());
                }
                Bounded::Deadline => {
                    live.connection
                        .cancel(id, "the deadline of the call passed");
                    return Err(errors::deadline_exceeded(&what, deadline_ms).into());
                }
            };
            match reply {
                Reply::Result(result) => return Ok(result),
                Reply::Error(error) => return Err(CallError::Rpc(error)),
                Reply::Malformed(reason) => {
                    return Err(ErrorObject::new(
                        ErrorCode::ToolFailed,
                        format!(
                            "{} answered a call of {tool} with a malformed response: {reason}",
                            self.label
                        ),
                    )
                    .with_data("server", self.name.as_str())
                    .with_data("tool", tool)
                    .with_cause(&ErrorObject::invalid_message(reason, None))
                    .into())
                }
                Reply::Gone(Ended::Stopped) => {
                    return Err(errors::internal(format!(
                        "{} was stopped while a call of {tool} was in flight",
                        self.label
                    ))
                    .into())
                }
                Reply::Gone(how) => {
                    let message = how.describe(&self.label);
                    if idempotent && !resent {
                        resent = true;
                        self.say(&format!(
                            "{message} while a call of {tool} was in flight; the call is sent again to a new process"
                        ));
                        continue;
                    }
                    if idempotent {
                        return Err(ErrorObject::new(
                            ErrorCode::ToolFailed,
                            format!("{message} while a call of {tool} was in flight, twice"),
                        )
                        .with_data("server", self.name.as_str())
                        .with_data("tool", tool)
                        .with_data("reason", "server_exited")
                        .with_retryable(true)
                        .into());
                    }
                    return Err(ErrorObject::new(
                        ErrorCode::UnknownOutcome,
                        format!(
                            "{message} while a call of {tool}, which is not idempotent, was in flight; whether it took effect is unknown"
                        ),
                    )
                    .with_data("server", self.name.as_str())
                    .with_data("tool", tool)
                    .into());
                }
            }
        }
    }

    fn unavailable(&self, tool: &str, message: String) -> ErrorObject {
        ErrorObject::new(
            ErrorCode::ToolFailed,
            format!("{tool} cannot be called: {message}"),
        )
        .with_data("server", self.name.as_str())
        .with_data("tool", tool)
        .with_data("reason", "server_unavailable")
        .with_retryable(true)
    }

    pub(crate) fn options(&self) -> &McpOptions {
        &self.options
    }
}

/// Compile a schema of a tool, within the size and depth bounds.
fn compile(schema: &Value) -> Result<CompiledSchema, String> {
    let bytes = schema.to_string().len();
    if bytes > MAX_SCHEMA_BYTES {
        return Err(format!(
            "it is {bytes} bytes long; at most {MAX_SCHEMA_BYTES} are accepted"
        ));
    }
    if depth(schema) > MAX_SCHEMA_DEPTH {
        return Err(format!(
            "it is nested more than {MAX_SCHEMA_DEPTH} levels deep"
        ));
    }
    let compiled = CompiledSchema::compile(schema)?;
    reins_protocol::schema::check_cost(schema)?;
    Ok(compiled)
}

fn depth(value: &Value) -> usize {
    match value {
        Value::Array(items) => 1 + items.iter().map(depth).max().unwrap_or(0),
        Value::Object(members) => 1 + members.values().map(depth).max().unwrap_or(0),
        _ => 0,
    }
}
