//! One MCP server: its process or endpoint, its session and its tools.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use reins_core::call::{CancelToken, DeltaSink};
use reins_core::error::errors;
use reins_core::tool::ToolCall;
use reins_protocol::common::{JsonSchema, ToolSpec};
use reins_protocol::schema::CompiledSchema;
use reins_protocol::{ErrorCode, ErrorObject};
use serde_json::{Map, Value};
use tokio::time::Instant;

use crate::companion::McpCompanion;
use crate::config::{ConfigError, McpOptions, ServerConfig};
use crate::connection::{Connection, Ended, Reply};
use crate::content::{self, cut, Context};
use crate::continuation::{self, Continuation, Continuations, Refusal};
use crate::headers::{self, HeaderParam};
#[cfg(feature = "http")]
use crate::http::{HttpLink, HttpTarget};
use crate::input;
use crate::jsonrpc::RpcError;
use crate::link::{Extras, Link};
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

/// How a server is reached.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Transport {
    /// A child process over its standard input and output.
    Stdio,
    /// An endpoint over Streamable HTTP.
    StreamableHttp,
}

/// One tool of the server, as offered.
pub(crate) struct ToolDef {
    pub mcp_name: String,
    pub spec: ToolSpec,
    pub output_schema: Option<CompiledSchema>,
    pub annotations: Option<Value>,
    pub definition: Value,
    /// The parameters mirrored into `Mcp-Param-*` headers (Streamable HTTP only).
    pub headers: Vec<HeaderParam>,
}

/// How the server is reached, prepared.
enum Prepared {
    Stdio(Launch),
    #[cfg(feature = "http")]
    Http(HttpTarget),
}

/// What a call sends again after a round of input: `inputResponses` and the exact
/// `requestState`.
pub(crate) struct Retry {
    pub responses: Map<String, Value>,
    pub state: Option<String>,
}

/// How long a failed start waits to learn how a server exited whose streams have ended.
const EXIT_WAIT: Duration = Duration::from_secs(1);

struct Live {
    link: Link,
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
    prepared: Prepared,
    /// The continuations of calls that need input.
    continuations: Continuations,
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
    /// configured by `config`. Nothing starts yet; the configuration is checked now, and the
    /// program looked up and the environment resolved (stdio), or the token read (HTTP).
    pub fn new(
        name: impl Into<String>,
        config: ServerConfig,
        options: McpOptions,
    ) -> Result<Arc<Self>, ConfigError> {
        let name = name.into();
        let prepared = if config.url.is_some() {
            #[cfg(feature = "http")]
            {
                Prepared::Http(HttpTarget::prepare(&name, &config, &options.environment)?)
            }
            #[cfg(not(feature = "http"))]
            {
                config.check(&name)?;
                return Err(ConfigError::new(
                    "/url",
                    format!(
                        "the MCP server {name} is reached at a url, and this build of reins-mcp has no Streamable HTTP transport (feature http)"
                    ),
                ));
            }
        } else {
            Prepared::Stdio(Launch::prepare(
                &name,
                &config,
                &options.environment,
                options.launcher.clone(),
            )?)
        };
        Ok(Arc::new(Self {
            label: format!("the MCP server {name}"),
            name,
            config,
            options,
            prepared,
            continuations: Continuations::default(),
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

    /// How the server is reached.
    pub fn transport(&self) -> Transport {
        match self.prepared {
            Prepared::Stdio(_) => Transport::Stdio,
            #[cfg(feature = "http")]
            Prepared::Http(_) => Transport::StreamableHttp,
        }
    }

    /// The companion tool `mcp.<server>`, which continues a call that needed input, when the
    /// configuration enables elicitation or sampling ([`ServerConfig::has_companion`]).
    pub fn companion(self: &Arc<Self>) -> Option<Arc<McpCompanion>> {
        self.config
            .has_companion()
            .then(|| McpCompanion::new(self.clone()))
            .flatten()
            .map(Arc::new)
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

    /// The process ID of the running server (or of its launcher, which runs it), when one is
    /// running; `None` over HTTP.
    pub async fn pid(&self) -> Option<u32> {
        self.lock_state()
            .live
            .as_ref()
            .filter(|live| live.link.ended().is_none())
            .and_then(|live| live.link.pid())
    }

    /// Stop the server for good: close its input, then SIGTERM and SIGKILL its process group
    /// when it does not exit within [`McpOptions::stop_ms`] each (stdio), or end the requests in
    /// flight and a legacy session with `DELETE` (HTTP). A start in progress is given up at once
    /// and its process killed. Calls in flight fail with `internal`; later calls too.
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
            live.link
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
            Some(live) if live.link.ended().is_none() => Ok(Some(live.clone())),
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

    fn connect(&self) -> Result<Link, String> {
        let link = match &self.prepared {
            Prepared::Stdio(launch) => Link::Stdio(
                Connection::start(
                    launch,
                    self.label.clone(),
                    self.options.diagnostics.clone(),
                    Duration::from_millis(self.options.stop_ms),
                )
                .map_err(|error| format!("{}: {error}", self.label))?,
            ),
            #[cfg(feature = "http")]
            Prepared::Http(target) => Link::Http(HttpLink::new(
                target,
                self.label.clone(),
                self.options.diagnostics.clone(),
                self.options.http,
            )?),
        };
        self.starts.fetch_add(1, Ordering::SeqCst);
        Ok(link)
    }

    /// Start a process (or make a link to the endpoint) and open a session with it.
    async fn open(&self) -> Result<Live, String> {
        let probe = Duration::from_millis(self.options.probe_ms);
        let say = |line: &str| self.say(line);
        let mut link = self.connect()?;
        let opened = match session::open(&link, &self.label, probe, false, &self.config, &say).await
        {
            Err(session::Failure::Ended(how, session::PROBE)) => {
                // Some legacy servers exit on any request before `initialize`.
                self.say(&format!(
                    "{} during {}: a legacy server; starting it again for initialize",
                    how.describe("it"),
                    session::PROBE
                ));
                link = self.connect()?;
                session::open(&link, &self.label, probe, true, &self.config, &say).await
            }
            other => other,
        };
        let session = match opened {
            Ok(session) => session,
            Err(failure) => return Err(self.failed(&link, failure).await),
        };
        let listed = match session::list_tools(&link, &session, &self.label).await {
            Ok(listed) => listed,
            Err(failure) => return Err(self.failed(&link, failure).await),
        };
        let (tools, skipped) = self.define(listed, link.is_http()).await;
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
        Ok(Live { link, session })
    }

    /// End the link of a start that failed, and say why it failed. What the server wrote to its
    /// standard error may hold secrets, and a run and a model see the message: it says only where
    /// that text went.
    async fn failed(&self, link: &Link, failure: session::Failure) -> String {
        let (how, during) = match failure {
            session::Failure::Ended(how, during) => (how, during),
            session::Failure::Failed(message) => {
                link.kill().await;
                return message;
            }
        };
        let status = link.exit_status(EXIT_WAIT).await;
        link.kill().await;
        let Some(status) = status else {
            return format!("{} during {during}", how.describe(&self.label));
        };
        let output = match self.options.diagnostics {
            Some(_) => "went to the diagnostics",
            None => "was discarded, because diagnostics are off",
        };
        format!(
            "{} exited during {during} ({status}); its standard error {output}",
            self.label
        )
    }

    /// The tools of a listing that can be offered, and the others with the reason. It yields
    /// after every tool, so that [`McpOptions::init_ms`] and [`McpServer::stop`] bound it: a
    /// listing of [`session::MAX_TOOLS`] tools with schemas at the limits takes a while to
    /// compile.
    async fn define(
        &self,
        listed: Vec<Value>,
        http: bool,
    ) -> (Vec<Arc<ToolDef>>, Vec<SkippedTool>) {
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
            match self.define_one(&name, tool, http) {
                Ok(definition) => tools.push(Arc::new(definition)),
                Err(reason) => skipped.push(SkippedTool { name, reason }),
            }
            tokio::task::yield_now().await;
        }
        (tools, skipped)
    }

    fn define_one(&self, name: &str, tool: Value, http: bool) -> Result<ToolDef, String> {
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
        // Over Streamable HTTP a tool whose x-mcp-header annotations break the rules is not
        // offered (MCP 2026-07-28); stdio ignores the annotations.
        let headers = if http {
            headers::header_params(&input)?
        } else {
            Vec::new()
        };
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
        // The spec declares the whole value; the adapter checks the structured content itself
        // either way.
        let declared = match tool.get("outputSchema") {
            Some(schema) if output_schema.is_some() => {
                let declared = output_spec(schema);
                if declared.is_none() {
                    self.say(&format!(
                        "the outputSchema of the tool {name} cannot be declared in its specification; the adapter still checks its structured content"
                    ));
                }
                declared
            }
            _ => None,
        };
        Ok(ToolDef {
            mcp_name: name.to_owned(),
            spec: ToolSpec {
                name: reins_name,
                description,
                input_schema,
                output_schema: declared,
                effects: self.config.effects_of(name),
                idempotent: self.config.idempotent_of(name),
                isolation: None,
                path_args: None,
            },
            output_schema,
            annotations,
            definition: tool,
            headers,
        })
    }

    /// Call the tool `tool` with `arguments` for `call` (its run, deadline and workspace), after
    /// a round of input when `retry` holds the answers. An `InputRequiredResult` whose requests
    /// the adapter answers itself (roots, automatic declines) is answered and the call made
    /// again, at most [`ServerConfig::input_rounds`] times; one that needs the controller is kept
    /// as a continuation and fails with `input_required`. Any other result becomes the tool's
    /// value or error.
    pub(crate) async fn run_tool(
        &self,
        tool: &Arc<ToolDef>,
        call: &ToolCall,
        arguments: Map<String, Value>,
        mut retry: Option<Retry>,
        progress: &DeltaSink,
        cancel: &CancelToken,
    ) -> Result<Value, ErrorObject> {
        let deadline_ms = call.deadline_ms;
        let until = (deadline_ms > 0).then(|| Instant::now() + Duration::from_millis(deadline_ms));
        let roots = if self.config.roots {
            input::roots_of(
                call.handle
                    .as_ref()
                    .and_then(|handle| handle.root.as_deref()),
            )
        } else {
            Vec::new()
        };
        let say = |line: &str| self.say(line);
        let context = Context {
            server: &self.name,
            tool: &tool.mcp_name,
            run: &call.run,
            artifacts: call.artifacts.as_ref(),
            #[allow(deprecated)]
            store: self.options.artifacts.as_ref(),
            inline_bytes: self.options.max_inline_bytes,
            output_schema: tool.output_schema.as_ref(),
            say: &say,
        };
        let limit = self.config.input_rounds_or_default();
        let mut rounds = 0u32;
        loop {
            let result = self
                .call_tool(
                    tool,
                    &arguments,
                    retry.take(),
                    until,
                    deadline_ms,
                    &roots,
                    progress,
                    cancel,
                )
                .await;
            let result = match result {
                Ok(result) => result,
                Err(CallError::Error(error)) => return Err(error),
                Err(CallError::Rpc(error)) => return Err(content::refused(&error, &context).await),
            };
            let result = match result {
                Value::Object(result)
                    if result.get("resultType").and_then(Value::as_str)
                        == Some("input_required") =>
                {
                    result
                }
                other => return content::convert(other, &context).await,
            };
            let round = input::round(result, &self.name, &self.config, &roots, &say)
                .map_err(|failure| failure.into_error(&self.name, &tool.mcp_name))?;
            if round.asked.is_empty() {
                rounds += 1;
                if rounds > limit {
                    return Err(ErrorObject::new(
                        ErrorCode::ToolFailed,
                        format!(
                            "the MCP tool {} of the server {} kept asking for input the adapter answers after {limit} rounds",
                            tool.mcp_name, self.name
                        ),
                    )
                    .with_data("server", self.name.as_str())
                    .with_data("tool", tool.mcp_name.as_str())
                    .with_data("reason", "input_rounds_exceeded")
                    .with_data("limit", limit)
                    .with_data("bound", format!("mcp.servers.{}.input_rounds", self.name)));
                }
                retry = Some(Retry {
                    responses: round.answered,
                    state: round.state,
                });
                continue;
            }
            return Err(self.keep(tool, call, arguments, round));
        }
    }

    /// Keep a continuation for a round that needs the controller; the `input_required` error.
    fn keep(
        &self,
        tool: &Arc<ToolDef>,
        call: &ToolCall,
        arguments: Map<String, Value>,
        round: input::Round,
    ) -> ErrorObject {
        let handle = match continuation::new_handle() {
            Ok(handle) => handle,
            Err(reason) => return errors::internal(reason),
        };
        let lifetime = self.options.continuation_ms_clamped();
        let requests: Map<String, Value> = round
            .asked
            .iter()
            .map(|(key, asked)| (key.clone(), asked.data.clone()))
            .collect();
        self.continuations.insert(
            handle.clone(),
            Continuation {
                run: call.run.clone(),
                tool: tool.clone(),
                arguments,
                state: round.state,
                answered: round.answered,
                asked: round.asked,
            },
            Instant::now(),
            self.options.continuations_clamped(),
            Duration::from_millis(lifetime),
        );
        ErrorObject::new(
            ErrorCode::ToolFailed,
            format!(
                "the MCP tool {} of the server {} needs input before it can complete",
                tool.mcp_name, self.name
            ),
        )
        .with_data("server", self.name.as_str())
        .with_data("tool", tool.mcp_name.as_str())
        .with_data("reason", "input_required")
        .with_data("continuation", handle)
        .with_data("expires_in_ms", lifetime)
        .with_data("input_requests", Value::Object(requests))
    }

    /// Continue the call kept under `handle` with the controller's `responses`, for `call` (the
    /// companion tool's call). The responses are checked first: an invalid one fails with
    /// `validation_failed` and leaves the continuation usable.
    pub(crate) async fn resume(
        &self,
        handle: &str,
        responses: &Map<String, Value>,
        call: &ToolCall,
        progress: &DeltaSink,
        cancel: &CancelToken,
    ) -> Result<Value, ErrorObject> {
        let lifetime = Duration::from_millis(self.options.continuation_ms_clamped());
        let unknown = |why: &str| {
            ErrorObject::new(
                ErrorCode::ToolFailed,
                format!(
                    "the continuation of the MCP server {} cannot be used: {why}",
                    self.name
                ),
            )
            .with_data("server", self.name.as_str())
            .with_data("reason", "continuation_unknown")
            .with_retryable(false)
        };
        if !continuation::is_handle(handle) {
            return Err(unknown("it is not a continuation handle"));
        }
        let kept = match self.continuations.peek(handle, &call.run, Instant::now(), lifetime) {
            Ok(kept) => kept,
            Err(Refusal::Unknown) => {
                return Err(unknown(
                    "it is unknown: it was never issued, was evicted, was used already, or the runtime restarted",
                ))
            }
            Err(Refusal::Expired) => return Err(unknown("it expired")),
            Err(Refusal::OtherRun) => return Err(unknown("it was issued to another run")),
        };
        let mut answers = kept.answered.clone();
        for (key, value) in responses {
            let path = format!("/responses/{}", crate::config::pointer_escape(key));
            let Some(asked) = kept.asked.get(key) else {
                return Err(errors::validation_failed_at(
                    "input",
                    &path,
                    format!(
                        "the call of {} did not ask for {:?}",
                        kept.tool.mcp_name,
                        cut(key, input::MAX_INPUT_KEY_BYTES)
                    ),
                ));
            };
            let answer = input::response(&asked.pending, value).map_err(|(inner, why)| {
                errors::validation_failed_at("input", &format!("{path}{inner}"), why)
            })?;
            answers.insert(key.clone(), answer);
        }
        // Keys without a response are left out: the server asks again for what it still needs.
        if !self.continuations.take(handle) {
            return Err(unknown("it was used by another call"));
        }
        self.run_tool(
            &kept.tool,
            call,
            kept.arguments.clone(),
            Some(Retry {
                responses: answers,
                state: kept.state.clone(),
            }),
            progress,
            cancel,
        )
        .await
    }

    /// Call the MCP tool `tool` once (once more after the server exited, when the tool is
    /// idempotent). A server that is not running is started first.
    #[allow(clippy::too_many_arguments)]
    async fn call_tool(
        &self,
        tool: &ToolDef,
        arguments: &Map<String, Value>,
        retry: Option<Retry>,
        until: Option<Instant>,
        deadline_ms: u64,
        roots: &[Value],
        progress: &DeltaSink,
        cancel: &CancelToken,
    ) -> Result<Value, CallError> {
        let name = tool.mcp_name.as_str();
        let idempotent = tool.spec.idempotent;
        let what = format!("the MCP tool {name} of the server {}", self.name);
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
                    return Err(self.unavailable(name, message).into())
                }
            };
            let mut params = Map::new();
            params.insert("name".to_owned(), Value::String(name.to_owned()));
            params.insert("arguments".to_owned(), Value::Object(arguments.clone()));
            if let Some(retry) = &retry {
                if !retry.responses.is_empty() {
                    params.insert(
                        "inputResponses".to_owned(),
                        Value::Object(retry.responses.clone()),
                    );
                }
                if let Some(state) = &retry.state {
                    params.insert("requestState".to_owned(), Value::String(state.clone()));
                }
            }
            let mut extras = Extras {
                roots: self.config.roots.then(|| roots.to_vec()),
                ..Extras::default()
            };
            if live.link.is_http() && live.session.era == Era::Modern {
                extras.headers = headers::param_headers(&tool.headers, arguments).map_err(
                    |(pointer, reason)| {
                        CallError::Error(
                            errors::validation_failed_at("input", &pointer, reason)
                                .with_data("server", self.name.as_str())
                                .with_data("tool", name),
                        )
                    },
                )?;
            }
            let call = match live.link.call(
                "tools/call",
                live.session.params(params),
                Some(progress.clone()),
                extras,
            ) {
                Ok(call) => call,
                // It ended a moment ago and the call was not sent: start it again.
                Err(_) if unsent < 2 => {
                    unsent += 1;
                    continue;
                }
                Err(how) => return Err(self.unavailable(name, how.describe(&self.label)).into()),
            };
            let id = call.id;
            let reply = match bounded(call.reply, until, Some(cancel)).await {
                Bounded::Done(Ok(reply)) => reply,
                Bounded::Done(Err(_)) => Reply::Gone(Ended::Exited),
                Bounded::Cancelled => {
                    live.link.cancel(id, "the call was cancelled");
                    return Err(errors::cancelled(&what).into());
                }
                Bounded::Deadline => {
                    live.link.cancel(id, "the deadline of the call passed");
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
                            "{} answered a call of {name} with a malformed response: {reason}",
                            self.label
                        ),
                    )
                    .with_data("server", self.name.as_str())
                    .with_data("tool", name)
                    .with_cause(&ErrorObject::invalid_message(reason, None))
                    .into())
                }
                Reply::Http(failure) => {
                    let message =
                        format!("{} {} during a call of {name}", self.label, failure.message);
                    let mut error = ErrorObject::new(ErrorCode::ToolFailed, message.clone())
                        .with_data("server", self.name.as_str())
                        .with_data("tool", name);
                    if failure.reason == "invalid_message" {
                        error = error.with_cause(&ErrorObject::invalid_message(message, None));
                    } else {
                        error = error.with_data("reason", failure.reason);
                    }
                    if let Some(status) = failure.status {
                        error = error.with_data("status", status);
                    }
                    if let Some(limit) = failure.limit {
                        error = error
                            .with_data("limit", limit)
                            .with_data("bound", "mcp.http.max_response_bytes");
                    }
                    // A request that never reached the server can be made again; a 5xx only
                    // when the tool is idempotent.
                    let retryable =
                        failure.reason == "server_unavailable" || (failure.retryable && idempotent);
                    return Err(error.with_retryable(retryable).into());
                }
                Reply::Gone(Ended::Stopped) => {
                    return Err(errors::internal(format!(
                        "{} was stopped while a call of {name} was in flight",
                        self.label
                    ))
                    .into())
                }
                // The legacy session ended and the request was not processed: a new session
                // takes it.
                Reply::Gone(Ended::SessionExpired) if unsent < 2 => {
                    unsent += 1;
                    self.say(&format!(
                        "the session ended while a call of {name} was in flight; the call is sent again in a new session"
                    ));
                    continue;
                }
                Reply::Gone(how) => {
                    let message = how.describe(&self.label);
                    if idempotent && !resent {
                        resent = true;
                        self.say(&format!(
                            "{message} while a call of {name} was in flight; the call is sent again"
                        ));
                        continue;
                    }
                    if idempotent {
                        return Err(ErrorObject::new(
                            ErrorCode::ToolFailed,
                            format!("{message} while a call of {name} was in flight, twice"),
                        )
                        .with_data("server", self.name.as_str())
                        .with_data("tool", name)
                        .with_data("reason", "server_exited")
                        .with_retryable(true)
                        .into());
                    }
                    return Err(ErrorObject::new(
                        ErrorCode::UnknownOutcome,
                        format!(
                            "{message} while a call of {name}, which is not idempotent, was in flight; whether it took effect is unknown"
                        ),
                    )
                    .with_data("server", self.name.as_str())
                    .with_data("tool", name)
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
}

/// Where the wrapper of [`output_spec`] keeps the server's output schema.
const SERVER_OUTPUT: &str = "#/$defs/mcp_output";

/// The `output_schema` of the [`ToolSpec`] of a tool whose server declares `schema` (which
/// [`compile`] accepted) as its `outputSchema`: a schema of the whole value the adapter returns
/// (`content`, `more_content`, and `structured` or `structured_artifact`), whose `structured`
/// must satisfy the server's schema.
///
/// The server's schema is kept under `$defs/mcp_output` as part of the wrapper's own resource:
/// its root `$id` is dropped and its `$schema` moves to the wrapper's root, and every `$ref`
/// and `$dynamicRef` that points into it by JSON Pointer (`#` or `#/...`) is made to point to
/// the same place under `#/$defs/mcp_output`. (An embedded resource with an `$id` of its own
/// would keep the references as they are, but [`check_cost`](reins_protocol::schema::check_cost)
/// cannot follow one.) The references [`compile`] accepted are all of that form or an anchor
/// (`#name`), which needs no change. `None` when the schema uses `$recursiveRef` (which always
/// means the root), or when the wrapper does not compile offline or does not pass the cost
/// check.
fn output_spec(schema: &Value) -> Option<JsonSchema> {
    let Value::Object(server) = schema else {
        return None;
    };
    let mut server = server.clone();
    server.remove("$id");
    let dialect = server.remove("$schema");
    let mut server = Value::Object(server);
    if !retarget(&mut server) {
        return None;
    }
    let mut wrapper = serde_json::json!({
        "type": "object",
        "properties": {
            "content": {"type": "array"},
            "more_content": {"type": "object"},
            "structured": {"$ref": SERVER_OUTPUT},
            "structured_artifact": {"type": "object"},
        },
        "required": ["content"],
        "additionalProperties": false,
        "$defs": {"mcp_output": server},
    });
    if let Some(dialect) = dialect {
        wrapper["$schema"] = dialect;
    }
    CompiledSchema::compile(&wrapper).ok()?;
    reins_protocol::schema::check_cost(&wrapper).ok()?;
    JsonSchema::new(wrapper).ok()
}

/// Make the references of the subschema `schema` of a server's output schema that point into
/// it by JSON Pointer point under [`SERVER_OUTPUT`], in it and in every subschema under it (the
/// keywords the cost check follows; values such as `const` or `default` are left alone). False
/// when it uses `$recursiveRef`.
fn retarget(schema: &mut Value) -> bool {
    let Value::Object(object) = schema else {
        return true;
    };
    if object.contains_key("$recursiveRef") {
        return false;
    }
    for keyword in ["$ref", "$dynamicRef"] {
        if let Some(Value::String(reference)) = object.get_mut(keyword) {
            if reference == "#" {
                *reference = SERVER_OUTPUT.to_owned();
            } else if let Some(pointer) = reference.strip_prefix("#/") {
                *reference = format!("{SERVER_OUTPUT}/{pointer}");
            }
        }
    }
    let mut every = true;
    for (keyword, value) in object.iter_mut() {
        match keyword.as_str() {
            "not"
            | "if"
            | "then"
            | "else"
            | "contentSchema"
            | "additionalProperties"
            | "unevaluatedProperties"
            | "propertyNames"
            | "additionalItems"
            | "contains"
            | "unevaluatedItems" => every &= retarget(value),
            "items" => match value {
                Value::Array(items) => every &= items.iter_mut().all(retarget),
                item => every &= retarget(item),
            },
            "allOf" | "anyOf" | "oneOf" | "prefixItems" => {
                if let Value::Array(items) = value {
                    every &= items.iter_mut().all(retarget);
                }
            }
            "properties" | "patternProperties" | "$defs" | "definitions" | "dependentSchemas"
            | "dependencies" => {
                if let Value::Object(members) = value {
                    every &= members.values_mut().all(retarget);
                }
            }
            _ => {}
        }
    }
    every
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

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// A schema whose error reports double at every level (the cost check refuses it).
    fn doubling(levels: usize) -> Value {
        let mut defs = Map::new();
        for level in 0..levels {
            let next = format!("#/$defs/a{}", level + 1);
            defs.insert(
                format!("a{level}"),
                json!({"anyOf": [{"$ref": next}, {"$ref": next}]}),
            );
        }
        defs.insert(format!("a{levels}"), json!({"type": "string"}));
        json!({"type": "object", "$defs": defs, "properties": {"x": {"$ref": "#/$defs/a0"}}})
    }

    #[test]
    fn uncompilable_output_schema_leaves_it_empty() {
        // A reference outside the document is never fetched: the wrapper does not compile.
        // (The adapter does not offer such a tool at all: its own check needs the schema.)
        let remote =
            json!({"type": "object", "properties": {"x": {"$ref": "https://example.com/x.json"}}});
        assert!(compile(&remote).is_err());
        assert!(output_spec(&remote).is_none());
        // $recursiveRef always means the root of its resource, which the wrapper moves.
        let recursive = json!({"type": "object", "properties": {"next": {"$recursiveRef": "#"}}});
        assert!(compile(&recursive).is_ok());
        assert!(output_spec(&recursive).is_none());
        // A plain schema is declared.
        assert!(output_spec(&json!({"type": "object"})).is_some());
    }

    #[test]
    fn costly_output_schema_is_not_declared() {
        let costly = doubling(40);
        assert!(CompiledSchema::compile(&costly).is_ok());
        assert!(reins_protocol::schema::check_cost(&costly).is_err());
        assert!(output_spec(&costly).is_none());
        // Few enough levels pass, and the wrapper is declared.
        assert!(output_spec(&doubling(4)).is_some());
    }

    #[test]
    fn references_are_retargeted_but_values_are_not() {
        let schema = json!({
            "$id": "https://example.com/out.json",
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "object",
            "$defs": {"item": {"$anchor": "item", "type": "integer"}},
            "properties": {
                "a": {"$ref": "#/$defs/item"},
                "b": {"items": {"$ref": "#item"}},
                "self": {"$ref": "#"},
                "const": {"const": {"$ref": "#/$defs/item"}},
                "default": {"type": "object", "default": {"$ref": "#"}},
            },
        });
        let declared = output_spec(&schema).unwrap().into_value();
        assert_eq!(
            declared["$schema"],
            "https://json-schema.org/draft/2020-12/schema"
        );
        let inner = &declared["$defs"]["mcp_output"];
        assert!(inner.get("$id").is_none() && inner.get("$schema").is_none());
        let properties = &inner["properties"];
        assert_eq!(properties["a"]["$ref"], "#/$defs/mcp_output/$defs/item");
        assert_eq!(properties["b"]["items"]["$ref"], "#item");
        assert_eq!(properties["self"]["$ref"], "#/$defs/mcp_output");
        assert_eq!(
            properties["const"]["const"],
            json!({"$ref": "#/$defs/item"})
        );
        assert_eq!(properties["default"]["default"], json!({"$ref": "#"}));
        let compiled = CompiledSchema::compile(&declared).unwrap();
        assert!(compiled.reports_details());
        let value = |structured: Value| json!({"content": [], "structured": structured});
        assert!(compiled.is_valid(&value(json!({"a": 1, "b": [2], "self": {"a": 3}}))));
        assert!(compiled.is_valid(&value(json!({"const": {"$ref": "#/$defs/item"}}))));
        assert!(!compiled.is_valid(&value(json!({"self": {"a": "x"}}))));
        assert!(!compiled.is_valid(&value(json!({"b": ["x"]}))));
        assert!(!compiled.is_valid(&value(json!({"const": 1}))));
    }
}
