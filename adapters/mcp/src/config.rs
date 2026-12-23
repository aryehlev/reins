//! What a server is (its configuration) and how this adapter treats it (its options).

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fmt;
use std::ops::RangeInclusive;
use std::path::PathBuf;
use std::sync::Arc;

use reins_core::store::Store;
use reins_protocol::common::EffectClass;
use reins_protocol::config::{EnvName, EnvValue};
use reins_protocol::ident::Name;
use serde::{Deserialize, Serialize};

use crate::{
    CONTINUATIONS, CONTINUATION_MS, DEFAULT_CONTINUATIONS, DEFAULT_CONTINUATION_MS,
    DEFAULT_HTTP_CONNECT_MS, DEFAULT_HTTP_MAX_CONCURRENT, DEFAULT_HTTP_MAX_NOTIFICATIONS,
    DEFAULT_HTTP_MAX_RESPONSE_BYTES, DEFAULT_INIT_MS, DEFAULT_INPUT_ROUNDS,
    DEFAULT_MAX_INLINE_BYTES, DEFAULT_PROBE_MS, DEFAULT_SAMPLING_MAX_TOKENS, DEFAULT_STOP_MS,
    HTTP_CONNECT_MS, HTTP_MAX_CONCURRENT, HTTP_MAX_NOTIFICATIONS, HTTP_MAX_RESPONSE_BYTES,
    INPUT_ROUNDS, MAX_TOKEN_BYTES, MAX_URL_BYTES, SAMPLING_MAX_TOKENS,
};

/// One MCP server: how to reach it, what its tools may do and which requests of the server the
/// client answers.
///
/// A server is a process started with [`command`](Self::command) (stdio), or an endpoint at
/// [`url`](Self::url) (Streamable HTTP, feature `http`): exactly one of the two.
///
/// ```json
/// {
///   "command": ["python3", "-m", "issue_tracker_mcp", "--read-only"],
///   "env": {"TRACKER_URL": "http://127.0.0.1:9000", "TRACKER_TOKEN": {"from": "TRACKER_TOKEN"}},
///   "effects": ["net"],
///   "idempotent": true,
///   "tools": {"create_issue": {"effects": ["net"], "idempotent": false}}
/// }
/// ```
///
/// ```json
/// {
///   "url": "https://mcp.example.com/mcp",
///   "token": {"env": "TRACKER_MCP_TOKEN"},
///   "effects": ["net"],
///   "elicitation": true,
///   "sampling": {"role": "helper", "max_tokens": 2048}
/// }
/// ```
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServerConfig {
    /// The argument vector of the server. Never run through a shell; the first item is looked up
    /// on `PATH` when it holds no path separator. Empty when the server is reached at
    /// [`url`](Self::url).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub command: Vec<String>,
    /// The MCP endpoint of a server reached over Streamable HTTP: an absolute `https` URL, or
    /// `http` to a loopback host (`127.0.0.0/8`, `::1`, `localhost`); no user information, no
    /// fragment, at most [`MAX_URL_BYTES`](crate::MAX_URL_BYTES) bytes. Not with
    /// [`command`](Self::command) or [`env`](Self::env).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// Where the bearer token of a [`url`](Self::url) server comes from. It is read when the
    /// [`McpServer`](crate::McpServer) is made, trimmed, must be 1 to
    /// [`MAX_TOKEN_BYTES`](crate::MAX_TOKEN_BYTES) visible ASCII characters, and is sent as
    /// `Authorization: Bearer <token>` on every request to that URL and nowhere else (redirects are
    /// never followed). It never appears in messages, diagnostics or `Debug` output.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<TokenSource>,
    /// Variables added to the [baseline](crate::ENV_BASELINE): literals, or `{"from": NAME}` to
    /// copy a variable of the caller's environment (which must then be set). Not with
    /// [`url`](Self::url).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<EnvName, EnvValue>,
    /// The effects of every tool of the server that [`tools`](Self::tools) does not classify.
    /// Absent: every effect class, the most restrictive classification.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effects: Option<Vec<EffectClass>>,
    /// Whether the tools of the server may be called again with the same arguments without harm,
    /// unless [`tools`](Self::tools) says otherwise. Absent: false.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotent: Option<bool>,
    /// Settings of single tools, by their MCP name (not the `mcp.<server>.` name).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub tools: BTreeMap<String, ToolConfig>,
    /// Declare form and URL elicitation to the server (modern servers only): a tool may then ask
    /// for input from the run's host, through the companion tool `mcp.<server>`. Default false.
    #[serde(default, skip_serializing_if = "is_false")]
    pub elicitation: bool,
    /// Declare sampling to the server (modern servers only): a tool may then ask for a model
    /// completion, which the run's controller makes with the model role [`SamplingConfig::role`]
    /// and answers through the companion tool `mcp.<server>`. Absent: not declared.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sampling: Option<SamplingConfig>,
    /// Declare roots and answer roots requests with the root of the call's workspace, as a
    /// `file://` URI. Off by default: it discloses an absolute local path to the server.
    #[serde(default, skip_serializing_if = "is_false")]
    pub roots: bool,
    /// How many rounds of input requests the adapter answers by itself within one call (roots,
    /// and requests it declines itself), [`INPUT_ROUNDS`](crate::INPUT_ROUNDS). Absent:
    /// [`DEFAULT_INPUT_ROUNDS`](crate::DEFAULT_INPUT_ROUNDS).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_rounds: Option<u32>,
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// Where a token comes from: `{"file": PATH}` (the file's content) or `{"env": NAME}` (a variable
/// of the caller's environment, read through [`McpOptions::environment`]). `Debug` shows the
/// source, never a token.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum TokenSource {
    /// The content of a file.
    File(PathBuf),
    /// A variable of the caller's environment.
    Env(String),
}

impl TokenSource {
    /// Read the token: trimmed, 1 to [`MAX_TOKEN_BYTES`](crate::MAX_TOKEN_BYTES) visible ASCII
    /// characters. A message never holds the token or any part of it.
    pub fn read(&self, environment: &EnvironmentSource) -> Result<String, String> {
        let raw = match self {
            TokenSource::File(path) => {
                // A file much larger than a token is refused without reading it all.
                let bound = (MAX_TOKEN_BYTES as u64) * 4 + 1024;
                match std::fs::metadata(path) {
                    Ok(metadata) if metadata.len() > bound => {
                        return Err(format!(
                            "the token file {} holds more than {bound} bytes",
                            path.display()
                        ))
                    }
                    Ok(_) => {}
                    Err(error) => {
                        return Err(format!(
                            "the token file {} cannot be read: {}",
                            path.display(),
                            error.kind()
                        ))
                    }
                }
                let bytes = std::fs::read(path).map_err(|error| {
                    format!(
                        "the token file {} cannot be read: {}",
                        path.display(),
                        error.kind()
                    )
                })?;
                String::from_utf8(bytes)
                    .map_err(|_| format!("the token file {} is not UTF-8 text", path.display()))?
            }
            TokenSource::Env(name) => environment(name)
                .ok_or_else(|| format!("the token variable {name} is not set"))?
                .into_string()
                .map_err(|_| format!("the token variable {name} is not UTF-8 text"))?,
        };
        let token = raw.trim();
        let source = match self {
            TokenSource::File(path) => format!("the token file {}", path.display()),
            TokenSource::Env(name) => format!("the token variable {name}"),
        };
        if token.is_empty() {
            return Err(format!("{source} holds no token"));
        }
        if token.len() > MAX_TOKEN_BYTES {
            return Err(format!(
                "{source} holds a token longer than {MAX_TOKEN_BYTES} characters"
            ));
        }
        if !token.bytes().all(|byte| byte.is_ascii_graphic()) {
            return Err(format!(
                "{source} holds a token with characters other than visible ASCII"
            ));
        }
        Ok(token.to_owned())
    }
}

/// How a server's sampling requests are answered.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SamplingConfig {
    /// The model role of the run that answers: the request becomes a `model` action on it.
    pub role: Name,
    /// The most output tokens a request may ask for; a larger `maxTokens` is lowered to it.
    /// [`SAMPLING_MAX_TOKENS`](crate::SAMPLING_MAX_TOKENS), default
    /// [`DEFAULT_SAMPLING_MAX_TOKENS`](crate::DEFAULT_SAMPLING_MAX_TOKENS).
    #[serde(default = "default_sampling_max_tokens")]
    pub max_tokens: u64,
}

fn default_sampling_max_tokens() -> u64 {
    DEFAULT_SAMPLING_MAX_TOKENS
}

impl SamplingConfig {
    /// Sampling answered by the model role `role`, with the default `max_tokens`.
    pub fn new(role: Name) -> Self {
        Self {
            role,
            max_tokens: DEFAULT_SAMPLING_MAX_TOKENS,
        }
    }
}

/// The settings of one tool of a server.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolConfig {
    /// The effects of the tool. Absent: the server's [`effects`](ServerConfig::effects).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effects: Option<Vec<EffectClass>>,
    /// Whether the tool is idempotent. Absent: the server's
    /// [`idempotent`](ServerConfig::idempotent).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotent: Option<bool>,
}

impl ServerConfig {
    /// The effects of the MCP tool `tool`: its own, else the server's, else every class. Sorted,
    /// without repetitions.
    pub fn effects_of(&self, tool: &str) -> Vec<EffectClass> {
        let configured = self
            .tools
            .get(tool)
            .and_then(|tool| tool.effects.as_ref())
            .or(self.effects.as_ref());
        let mut effects = match configured {
            Some(effects) => effects.clone(),
            None => EffectClass::ALL.to_vec(),
        };
        effects.sort();
        effects.dedup();
        effects
    }

    /// Whether the MCP tool `tool` is idempotent: its own setting, else the server's, else false.
    pub fn idempotent_of(&self, tool: &str) -> bool {
        self.tools
            .get(tool)
            .and_then(|tool| tool.idempotent)
            .or(self.idempotent)
            .unwrap_or(false)
    }

    /// How many rounds of input requests the adapter answers by itself within one call.
    pub fn input_rounds_or_default(&self) -> u32 {
        self.input_rounds.unwrap_or(DEFAULT_INPUT_ROUNDS)
    }

    /// Whether the server's tools may ask for input that the companion tool `mcp.<server>`
    /// answers: [`elicitation`](Self::elicitation) or [`sampling`](Self::sampling) is enabled.
    pub fn has_companion(&self) -> bool {
        self.elicitation || self.sampling.is_some()
    }

    /// The effects of the companion tool `mcp.<server>`: those of every tool of the server
    /// together, since a continuation may continue any of them. Sorted, without repetitions.
    pub fn companion_effects(&self) -> Vec<EffectClass> {
        let mut effects = match &self.effects {
            Some(effects) => effects.clone(),
            None => EffectClass::ALL.to_vec(),
        };
        for tool in self.tools.values() {
            if let Some(own) = &tool.effects {
                effects.extend(own.iter().copied());
            }
        }
        effects.sort();
        effects.dedup();
        effects
    }

    /// Check what can be checked without starting the server: the name, the command or the URL,
    /// the names in [`tools`](Self::tools) and the bounds of the input settings.
    pub fn check(&self, server: &str) -> Result<(), ConfigError> {
        check_server_name(server).map_err(|reason| ConfigError::new("", reason))?;
        if let Some(rounds) = self.input_rounds {
            check_bound("/input_rounds", "input_rounds", rounds, &INPUT_ROUNDS)?;
        }
        if let Some(sampling) = &self.sampling {
            check_bound(
                "/sampling/max_tokens",
                "sampling.max_tokens",
                sampling.max_tokens,
                &SAMPLING_MAX_TOKENS,
            )?;
        }
        if let Some(tool) = self.tools.keys().find(|tool| !is_tool_name(tool)) {
            return Err(ConfigError::new(
                format!("/tools/{}", pointer_escape(tool)),
                format!(
                    "{tool:?} is not an MCP tool name this adapter can offer: 1 to 128 characters from A-Z a-z 0-9 _ - ."
                ),
            ));
        }
        if let Some(url) = &self.url {
            if !self.command.is_empty() {
                return Err(ConfigError::new(
                    "/url",
                    format!(
                        "the MCP server {server} has both a command and a url; it has one of them"
                    ),
                ));
            }
            if !self.env.is_empty() {
                return Err(ConfigError::new(
                    "/env",
                    format!(
                        "the MCP server {server} is reached at a url: it has no environment to set"
                    ),
                ));
            }
            check_url(url).map_err(|reason| {
                ConfigError::new(
                    "/url",
                    format!("the url of the MCP server {server} {reason}"),
                )
            })?;
            return Ok(());
        }
        if self.token.is_some() {
            return Err(ConfigError::new(
                "/token",
                format!("the MCP server {server} is started with a command: a token is only sent to a url"),
            ));
        }
        match self.command.first() {
            None => {
                return Err(ConfigError::new(
                    "/command",
                    format!("the MCP server {server} has neither a command nor a url"),
                ))
            }
            Some(program) if program.is_empty() => {
                return Err(ConfigError::new(
                    "/command/0",
                    format!("the program of the MCP server {server} is an empty string"),
                ))
            }
            Some(_) => {}
        }
        if let Some(index) = self.command.iter().position(|arg| arg.contains('\0')) {
            return Err(ConfigError::new(
                format!("/command/{index}"),
                "an argument holds a NUL character",
            ));
        }
        if let Some((key, _)) = self
            .env
            .iter()
            .find(|(_, value)| matches!(value, EnvValue::Literal(value) if value.contains('\0')))
        {
            return Err(ConfigError::new(
                format!("/env/{key}"),
                "the value holds a NUL character",
            ));
        }
        Ok(())
    }
}

fn check_bound<T: PartialOrd + fmt::Display>(
    path: &str,
    member: &str,
    value: T,
    bounds: &RangeInclusive<T>,
) -> Result<(), ConfigError> {
    if bounds.contains(&value) {
        Ok(())
    } else {
        Err(ConfigError::new(
            path,
            format!(
                "{member} is {value}; it is from {} to {}",
                bounds.start(),
                bounds.end()
            ),
        ))
    }
}

/// Check the URL of a server; the reason completes "the url of the MCP server <s> ...".
pub(crate) fn check_url(text: &str) -> Result<url::Url, String> {
    if text.len() > MAX_URL_BYTES {
        return Err(format!(
            "is {} bytes long; at most {MAX_URL_BYTES} are accepted",
            text.len()
        ));
    }
    let url = url::Url::parse(text).map_err(|error| format!("is not an absolute URL ({error})"))?;
    if !url.username().is_empty() || url.password().is_some() {
        return Err("holds user information; give a token instead".to_owned());
    }
    if url.fragment().is_some() {
        return Err("holds a fragment".to_owned());
    }
    match url.scheme() {
        "https" => {}
        "http" if is_loopback(&url) => {}
        "http" => {
            return Err("uses http to a host that is not a loopback host; use https".to_owned())
        }
        other => return Err(format!("uses the scheme {other}; it is https or http")),
    }
    if url.host().is_none() {
        return Err("has no host".to_owned());
    }
    Ok(url)
}

/// Whether the host of `url` is a loopback host: `localhost`, `127.0.0.0/8` or `::1`.
pub(crate) fn is_loopback(url: &url::Url) -> bool {
    match url.host() {
        Some(url::Host::Domain(domain)) => domain.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(address)) => address.is_loopback(),
        Some(url::Host::Ipv6(address)) => address.is_loopback(),
        None => false,
    }
}

/// Escape a member name for a JSON Pointer (RFC 6901).
pub(crate) fn pointer_escape(member: &str) -> String {
    member.replace('~', "~0").replace('/', "~1")
}

/// Check the name of a server: 1 to 64 characters from `A-Z a-z 0-9 _ -`, not starting with `-`.
/// It becomes the middle part of `mcp.<server>.<tool>`, so it holds no dot.
pub(crate) fn check_server_name(name: &str) -> Result<(), String> {
    let valid = !name.is_empty()
        && name.len() <= 64
        && !name.starts_with('-')
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-');
    if valid {
        Ok(())
    } else {
        Err(format!(
            "{name:?} is not a valid MCP server name: 1 to 64 characters from A-Z a-z 0-9 _ - that do not start with -"
        ))
    }
}

/// Whether an MCP tool name can be offered as `mcp.<server>.<tool>`: 1 to 128 characters from
/// `A-Z a-z 0-9 _ - .` (the characters MCP recommends for tool names).
pub(crate) fn is_tool_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
}

/// A configuration that cannot be used.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfigError {
    /// A JSON Pointer into the server's configuration (`""` for the server itself, `/command/0`,
    /// `/env/NAME`, ...).
    pub path: String,
    /// What is wrong.
    pub message: String,
}

impl ConfigError {
    pub(crate) fn new(path: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            message: message.into(),
        }
    }
}

impl fmt::Display for ConfigError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for ConfigError {}

/// Receives diagnostic lines: what a server writes to its standard error, and what the adapter
/// notices about a server (messages it discards, log notifications, exits).
pub type Diagnostics = Arc<dyn Fn(&str) + Send + Sync>;

/// Reads a variable of the caller's environment: the source of the [baseline](crate::ENV_BASELINE),
/// of `{"from": NAME}` values and of the `PATH` a program is looked up on.
pub type EnvironmentSource = Arc<dyn Fn(&str) -> Option<OsString> + Send + Sync>;

/// A program that starts a server in its place: it is run as `program args... <server program>
/// <server arguments>...`, in a process group of its own on Unix.
///
/// The Reins runtime gives its resident launcher here (`reins_tools::launch`: `program` is the
/// runtime's own executable, `args` is `Launch::new(limits).args()`, which ends with `--`). The
/// launcher stays resident, kills its whole process group when the runtime is gone however it
/// ended, starts the server under the resource limits of its arguments, and ends the way the
/// server ended. On Windows it runs the server in a kill-on-close job object of its own, which
/// [`McpServer::stop`](crate::McpServer::stop) ends by terminating the launcher; without a
/// launcher the adapter puts each server in such a job itself.
///
/// A launcher that stays needs the two functions, or it gets the signals that are meant for the
/// server. They are called with its process ID, and may block for some milliseconds.
#[derive(Clone, Debug)]
pub struct Launcher {
    /// The launcher program.
    pub program: PathBuf,
    /// Its arguments before the server's program.
    pub args: Vec<OsString>,
    /// Send SIGTERM to what the launcher started and not to the launcher
    /// (`reins_tools::launch::terminate_program`). Without it, the whole process group gets it.
    pub terminate: Option<fn(u32)>,
    /// Kill what the launcher started, also what left its process group, before the group is
    /// killed (`reins_tools::launch::end_descendants`). Without it, only the group is killed.
    pub end_descendants: Option<fn(u32)>,
}

/// How the adapter runs servers. The defaults suit most uses.
///
/// Large content goes to the artifacts handle of the call (`ToolCall::artifacts`, revision 1.4),
/// which the engine gives every tool call; [`artifacts`](Self::artifacts) is the deprecated
/// fallback for a call without one.
#[derive(Clone)]
pub struct McpOptions {
    /// How long starting a server may take, in milliseconds: the process, the version probe, the
    /// handshake and the tool listing. Default [`DEFAULT_INIT_MS`].
    pub init_ms: u64,
    /// How long the `server/discover` probe waits before the server is taken to be legacy, in
    /// milliseconds. Default [`DEFAULT_PROBE_MS`].
    pub probe_ms: u64,
    /// How long a server has to exit after its input was closed, and again after SIGTERM, in
    /// milliseconds. Default [`DEFAULT_STOP_MS`].
    pub stop_ms: u64,
    /// How many bytes of content a value holds inline; larger content goes to artifacts of the
    /// run. Default [`DEFAULT_MAX_INLINE_BYTES`].
    pub max_inline_bytes: usize,
    /// Where large content is stored when a call has no artifacts handle
    /// (`ToolCall::artifacts`): the engine's store, so that the references are readable through
    /// `Engine::artifact`. With neither, all content stays inline.
    #[deprecated(
        note = "the engine gives every tool call an artifacts handle (ToolCall::artifacts), \
                which the adapter uses with its bounds; this store is used only for a call \
                without one"
    )]
    pub artifacts: Option<Arc<dyn Store>>,
    /// Start servers through this launcher.
    pub launcher: Option<Launcher>,
    /// Where diagnostic lines go. Without one they are dropped.
    pub diagnostics: Option<Diagnostics>,
    /// The caller's environment. Default: the environment of this process.
    pub environment: EnvironmentSource,
    /// The bounds of the Streamable HTTP transport.
    pub http: HttpOptions,
    /// How many continuations of calls that need input are kept per server; the oldest go first.
    /// Clamped into [`CONTINUATIONS`](crate::CONTINUATIONS); default
    /// [`DEFAULT_CONTINUATIONS`](crate::DEFAULT_CONTINUATIONS).
    pub continuations: usize,
    /// How long a continuation can be used, in milliseconds. Clamped into
    /// [`CONTINUATION_MS`](crate::CONTINUATION_MS); default
    /// [`DEFAULT_CONTINUATION_MS`](crate::DEFAULT_CONTINUATION_MS).
    pub continuation_ms: u64,
}

/// The bounds of the Streamable HTTP transport (runtime settings `mcp.http.*`). Each is clamped
/// into its range when it is used.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HttpOptions {
    /// The largest JSON body, or SSE event, of a response, in bytes; a larger one fails the call
    /// (`response_too_large`). [`HTTP_MAX_RESPONSE_BYTES`](crate::HTTP_MAX_RESPONSE_BYTES),
    /// default [`DEFAULT_HTTP_MAX_RESPONSE_BYTES`](crate::DEFAULT_HTTP_MAX_RESPONSE_BYTES).
    pub max_response_bytes: usize,
    /// How many notifications of one response stream are handled; the rest are dropped and
    /// counted in one diagnostic. [`HTTP_MAX_NOTIFICATIONS`](crate::HTTP_MAX_NOTIFICATIONS),
    /// default [`DEFAULT_HTTP_MAX_NOTIFICATIONS`](crate::DEFAULT_HTTP_MAX_NOTIFICATIONS).
    pub max_notifications: usize,
    /// How many requests to one server are in flight at once; the others wait, within their
    /// deadlines. [`HTTP_MAX_CONCURRENT`](crate::HTTP_MAX_CONCURRENT), default
    /// [`DEFAULT_HTTP_MAX_CONCURRENT`](crate::DEFAULT_HTTP_MAX_CONCURRENT).
    pub max_concurrent: usize,
    /// How long connecting to the server may take, in milliseconds.
    /// [`HTTP_CONNECT_MS`](crate::HTTP_CONNECT_MS), default
    /// [`DEFAULT_HTTP_CONNECT_MS`](crate::DEFAULT_HTTP_CONNECT_MS).
    pub connect_ms: u64,
}

impl Default for HttpOptions {
    fn default() -> Self {
        Self {
            max_response_bytes: DEFAULT_HTTP_MAX_RESPONSE_BYTES,
            max_notifications: DEFAULT_HTTP_MAX_NOTIFICATIONS,
            max_concurrent: DEFAULT_HTTP_MAX_CONCURRENT,
            connect_ms: DEFAULT_HTTP_CONNECT_MS,
        }
    }
}

impl HttpOptions {
    /// The same bounds, each clamped into its range.
    pub fn clamped(self) -> Self {
        let clamp_usize =
            |value: usize, range: &RangeInclusive<usize>| value.clamp(*range.start(), *range.end());
        Self {
            max_response_bytes: clamp_usize(self.max_response_bytes, &HTTP_MAX_RESPONSE_BYTES),
            max_notifications: clamp_usize(self.max_notifications, &HTTP_MAX_NOTIFICATIONS),
            max_concurrent: clamp_usize(self.max_concurrent, &HTTP_MAX_CONCURRENT),
            connect_ms: self
                .connect_ms
                .clamp(*HTTP_CONNECT_MS.start(), *HTTP_CONNECT_MS.end()),
        }
    }
}

impl Default for McpOptions {
    #[allow(deprecated)]
    fn default() -> Self {
        Self {
            init_ms: DEFAULT_INIT_MS,
            probe_ms: DEFAULT_PROBE_MS,
            stop_ms: DEFAULT_STOP_MS,
            max_inline_bytes: DEFAULT_MAX_INLINE_BYTES,
            artifacts: None,
            launcher: None,
            diagnostics: None,
            environment: Arc::new(|name: &str| std::env::var_os(name)),
            http: HttpOptions::default(),
            continuations: DEFAULT_CONTINUATIONS,
            continuation_ms: DEFAULT_CONTINUATION_MS,
        }
    }
}

impl McpOptions {
    /// Store large content in `store` when a call has no artifacts handle.
    #[deprecated(
        note = "the engine gives every tool call an artifacts handle (ToolCall::artifacts), \
                which the adapter uses with its bounds; this store is used only for a call \
                without one"
    )]
    #[allow(deprecated)]
    pub fn with_artifacts(mut self, store: Arc<dyn Store>) -> Self {
        self.artifacts = Some(store);
        self
    }

    /// Send diagnostic lines to `diagnostics`.
    pub fn with_diagnostics(mut self, diagnostics: impl Fn(&str) + Send + Sync + 'static) -> Self {
        self.diagnostics = Some(Arc::new(diagnostics));
        self
    }

    /// Read the caller's environment from `environment` instead of this process's.
    pub fn with_environment(
        mut self,
        environment: impl Fn(&str) -> Option<OsString> + Send + Sync + 'static,
    ) -> Self {
        self.environment = Arc::new(environment);
        self
    }

    /// Start servers through `launcher`.
    pub fn with_launcher(mut self, launcher: Launcher) -> Self {
        self.launcher = Some(launcher);
        self
    }

    /// Use the HTTP bounds `http`.
    pub fn with_http(mut self, http: HttpOptions) -> Self {
        self.http = http;
        self
    }

    pub(crate) fn say(&self, line: &str) {
        if let Some(diagnostics) = &self.diagnostics {
            diagnostics(line);
        }
    }

    /// [`continuations`](Self::continuations), clamped.
    pub(crate) fn continuations_clamped(&self) -> usize {
        self.continuations
            .clamp(*CONTINUATIONS.start(), *CONTINUATIONS.end())
    }

    /// [`continuation_ms`](Self::continuation_ms), clamped.
    pub(crate) fn continuation_ms_clamped(&self) -> u64 {
        self.continuation_ms
            .clamp(*CONTINUATION_MS.start(), *CONTINUATION_MS.end())
    }
}

impl fmt::Debug for McpOptions {
    #[allow(deprecated)]
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("McpOptions")
            .field("init_ms", &self.init_ms)
            .field("probe_ms", &self.probe_ms)
            .field("stop_ms", &self.stop_ms)
            .field("max_inline_bytes", &self.max_inline_bytes)
            .field("artifacts", &self.artifacts.is_some())
            .field("launcher", &self.launcher)
            .field("diagnostics", &self.diagnostics.is_some())
            .field("http", &self.http)
            .field("continuations", &self.continuations)
            .field("continuation_ms", &self.continuation_ms)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn config(value: serde_json::Value) -> ServerConfig {
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn effects_default_to_every_class_and_are_narrowed_by_configuration() {
        let all = config(json!({"command": ["x"]}));
        assert_eq!(all.effects_of("anything"), EffectClass::ALL.to_vec());
        assert!(!all.idempotent_of("anything"));
        let server = config(json!({
            "command": ["x"],
            "effects": ["net", "fs.read", "net"],
            "idempotent": true,
            "tools": {"write": {"effects": ["fs.write"], "idempotent": false}, "pure": {"effects": []}}
        }));
        assert_eq!(
            server.effects_of("other"),
            vec![EffectClass::FsRead, EffectClass::Net]
        );
        assert!(server.idempotent_of("other"));
        assert_eq!(server.effects_of("write"), vec![EffectClass::FsWrite]);
        assert!(!server.idempotent_of("write"));
        assert_eq!(server.effects_of("pure"), Vec::<EffectClass>::new());
        assert!(server.idempotent_of("pure"));
    }

    #[test]
    fn unknown_members_and_bad_values_are_refused() {
        assert!(
            serde_json::from_value::<ServerConfig>(json!({"command": ["x"], "shell": true}))
                .is_err()
        );
        assert!(serde_json::from_value::<ServerConfig>(
            json!({"command": ["x"], "effects": ["fs.delete"]})
        )
        .is_err());
        assert!(serde_json::from_value::<ServerConfig>(
            json!({"command": ["x"], "env": {"1X": "y"}})
        )
        .is_err());
        assert!(serde_json::from_value::<ServerConfig>(
            json!({"command": ["x"], "tools": {"t": {"readOnly": true}}})
        )
        .is_err());
    }

    #[test]
    fn check_reports_the_path_of_what_is_wrong() {
        assert_eq!(
            config(json!({"command": []})).check("s").unwrap_err().path,
            "/command"
        );
        assert_eq!(
            config(json!({"command": [""]}))
                .check("s")
                .unwrap_err()
                .path,
            "/command/0"
        );
        assert_eq!(
            config(json!({"command": ["x", "a\u{0}b"]}))
                .check("s")
                .unwrap_err()
                .path,
            "/command/1"
        );
        assert_eq!(
            config(json!({"command": ["x"], "tools": {"a/b c": {}}}))
                .check("s")
                .unwrap_err()
                .path,
            "/tools/a~1b c"
        );
        assert!(config(json!({"command": ["x"]})).check("a.b").is_err());
        assert!(config(json!({"command": ["x"]})).check("-a").is_err());
        assert!(config(json!({"command": ["x"]})).check("").is_err());
        assert!(config(json!({"command": ["x"]})).check("git_hub-2").is_ok());
    }

    #[test]
    fn tool_names_round_trip() {
        assert_eq!(
            crate::tool_name("fx", "a.b").unwrap().as_str(),
            "mcp.fx.a.b"
        );
        assert_eq!(crate::split_tool_name("mcp.fx.a.b"), Some(("fx", "a.b")));
        assert_eq!(crate::split_tool_name("mcp.fx"), None);
        assert_eq!(crate::split_tool_name("mcpx.fx.a"), None);
        assert!(crate::tool_name("fx", "has space").is_none());
        assert!(crate::tool_name("f.x", "a").is_none());
        assert!(
            crate::tool_name("fx", &"a".repeat(128)).is_none(),
            "too long once prefixed"
        );
    }
}
