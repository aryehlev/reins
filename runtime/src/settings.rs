//! Runtime settings: a JSON settings file and command-line flags.
//!
//! Settings configure the *process*: which store it uses, where workspace state lives, which
//! commands the built-in tools may run, which model endpoints a run configuration may name. They
//! never carry credentials; model adapters read those from the runtime's own environment. Run
//! configurations (protocol section 9) arrive over the wire with each `start` and cannot change
//! any of these settings.
//!
//! ```json
//! {
//!   "store": "sqlite:/var/lib/reins/runs.db",
//!   "state_dir": "/var/lib/reins/state",
//!   "recover": true,
//!   "lease_ms": 30000,
//!   "log": false,
//!   "tools": {
//!     "checks": {"detect": "base", "timeout_ms": 600000},
//!     "exec": [{"argv": ["cargo", "fmt", "--check"]}]
//!   },
//!   "models": {
//!     "allow_endpoints": [
//!       "http://127.0.0.1:8000/v1",
//!       {"url": "https://llm-gateway.internal.example", "key_env": ["LLM_GATEWAY_KEY"]}
//!     ],
//!     "allow_key_env": ["TEAM_ANTHROPIC_KEY"],
//!     "replay": {"recorded": {"file": "/var/lib/reins/model.jsonl", "sequential": false}}
//!   },
//!   "workers": {"hello_ms": 10000, "max_restarts": 3, "stop_ms": 2000, "allow_env_from": ["GOCACHE"]},
//!   "results": {"evidence_item_bytes": 262144, "result_bytes": 16711680},
//!   "http": {
//!     "listen": "127.0.0.1:8411",
//!     "principals": {
//!       "ci": {"tokens": [{"file": "/etc/reins/ci.token"}], "host": true},
//!       "runner": {"tokens": [{"env": "REINS_RUNNER_TOKEN"}], "workers": ["ci-runner"]}
//!     }
//!   },
//!   "mcp": {
//!     "servers": {
//!       "tracker": {
//!         "command": ["python3", "-m", "tracker_mcp"],
//!         "env": {"TRACKER_TOKEN": {"from": "TRACKER_TOKEN"}},
//!         "effects": ["net"],
//!         "tools": {"create_issue": {"idempotent": false}}
//!       }
//!     }
//!   }
//! }
//! ```
//!
//! Flags override the file: see [`Settings::from_args`] and the crate README.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::str::FromStr;

use reins_core::engine::ResultLimits;
use reins_mcp::{ServerConfig, ToolConfig};
use reins_protocol::common::EffectClass;
use reins_protocol::config::{EnvName, EnvValue};
use reins_tools::ExecRule;
use serde::de::{self, Deserializer};
use serde::Deserialize;
use serde_json::Value;

/// How long a worker has to answer `hello`, by default.
pub const DEFAULT_HELLO_MS: u64 = 10_000;
/// How often a worker that exited is started again for one run, by default.
pub const DEFAULT_MAX_RESTARTS: u32 = 3;
/// How long a worker has to exit after its input was closed, by default, before it is killed.
pub const DEFAULT_STOP_MS: u64 = 2_000;

/// The address the HTTP endpoint listens on when the settings name none.
pub const DEFAULT_HTTP_LISTEN: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8411);
/// How long a waiting request (`events`, `result`, `lease`) waits at most, by default.
pub const DEFAULT_HTTP_MAX_WAIT_MS: u64 = 60_000;
/// How long a lease of a remote worker lasts unless it is renewed, by default.
pub const DEFAULT_HTTP_LEASE_MS: u64 = 30_000;

/// The usage text of the binary.
pub const USAGE: &str = "\
usage: reins-runtime [--settings FILE] [--store memory|sqlite:PATH] [--state-dir DIR]
                     [--recover] [--lease-ms N] [--allow-endpoint URL]...
                     [--allow-endpoint-key NAME=URL]... [--allow-key-env NAME]...
                     [--allow-env-from NAME]... [--http ADDR] [--stdio]
                     [--http-address-file FILE] [--log]
       reins-runtime --help | --version

Speaks the Reins protocol (JSON Lines) with one host on standard input and output.
With --http (or http.listen in the settings) it serves the HTTP binding on a loopback address
instead; with --stdio as well, it serves both. Principals and their tokens come from the
settings file only. Standard output carries protocol messages only; diagnostics go to standard
error with --log.";

/// Where runs are stored.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum StoreSetting {
    /// In memory: runs end with the process. The default.
    #[default]
    Memory,
    /// A SQLite database file, shared by every runtime process that opens it (`sqlite:<path>`).
    Sqlite(PathBuf),
}

impl FromStr for StoreSetting {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        if text == "memory" {
            return Ok(StoreSetting::Memory);
        }
        match text.strip_prefix("sqlite:") {
            Some(path) if !path.is_empty() => Ok(StoreSetting::Sqlite(PathBuf::from(path))),
            Some(_) => Err("the store sqlite:<path> needs a path".to_owned()),
            None => Err(format!(
                "unknown store {text:?}: use \"memory\" or \"sqlite:<path>\""
            )),
        }
    }
}

impl fmt::Display for StoreSetting {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StoreSetting::Memory => formatter.write_str("memory"),
            StoreSetting::Sqlite(path) => write!(formatter, "sqlite:{}", path.display()),
        }
    }
}

impl<'de> Deserialize<'de> for StoreSetting {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        text.parse().map_err(de::Error::custom)
    }
}

/// The settings of a runtime process.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    /// Where runs are stored: `"memory"` (default) or `"sqlite:<path>"`.
    #[serde(default)]
    pub store: StoreSetting,
    /// The state directory of the directory workspaces (disposable copies, object store). Absent:
    /// a private directory under the system's temporary directory, removed when the runtime
    /// exits, so workspaces do not survive the process. Set it whenever runs must be recovered
    /// by another process.
    #[serde(default)]
    pub state_dir: Option<PathBuf>,
    /// Recover the non-final runs of the store after the host's `hello` (protocol section 10.3).
    /// Off by default: with a shared store, the process that should take over a run is a
    /// decision of the hosts, which can always `resume` a run explicitly.
    #[serde(default)]
    pub recover: bool,
    /// The ownership lease of active runs, in milliseconds (default: the engine's,
    /// `reins_core::engine::DEFAULT_LEASE_MS`).
    #[serde(default)]
    pub lease_ms: Option<u64>,
    /// Write diagnostics, and the standard error of workers, to standard error. Off by default:
    /// the runtime is silent.
    #[serde(default)]
    pub log: bool,
    /// The built-in tools.
    #[serde(default)]
    pub tools: ToolSettings,
    /// The built-in model adapters.
    #[serde(default)]
    pub models: ModelSettings,
    /// Worker processes.
    #[serde(default)]
    pub workers: WorkerSettings,
    /// MCP servers whose tools runs may use, as `mcp.<server>.<tool>`.
    #[serde(default)]
    pub mcp: McpSettings,
    /// The HTTP endpoint (protocol section 11): absent (the default), the runtime serves one
    /// host on standard input and output only.
    #[serde(default)]
    pub http: Option<HttpSettings>,
    /// The bounds of a run's result (protocol sections 5.3, 5.4, 8.4 and 8.10, revision 1.4).
    #[serde(default)]
    pub results: ResultSettings,
}

/// The bounds of what a run's result holds, so that a `result` reply, the `run.completed` event
/// and every `events` page fit in one message (protocol sections 5.3, 5.4, 8.4 and 8.10,
/// revision 1.4). Each is a number of bytes of JSON with a default and bounds; a settings file
/// with a value outside its bounds is refused, naming the setting.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResultSettings {
    /// The largest evidence item a tool may return: 262 144 by default, 1 024 to 1 048 576. A
    /// larger one fails the call with `validation_failed`, `data.reason` `evidence_limit`.
    #[serde(default = "default_evidence_item_bytes")]
    pub evidence_item_bytes: u64,
    /// The most evidence one revision of a workspace may collect: 4 194 304 by default, 65 536 to
    /// 8 388 608.
    #[serde(default = "default_revision_evidence_bytes")]
    pub revision_evidence_bytes: u64,
    /// The longest list of files a diff reference carries; a longer one is omitted and the host
    /// reads the files from the diff artifact: 262 144 by default, 0 to 1 048 576.
    #[serde(default = "default_diff_files_bytes")]
    pub diff_files_bytes: u64,
    /// The largest result of a run, which is also the largest `events` page: 16 711 680 (the
    /// line limit less 64 KiB) by default, 1 048 576 to 16 711 680. A `finish` whose result would
    /// be larger fails the run with `controller_failed`, `data.reason` `result_too_large`.
    #[serde(default = "default_result_bytes")]
    pub result_bytes: u64,
}

impl Default for ResultSettings {
    fn default() -> Self {
        Self {
            evidence_item_bytes: default_evidence_item_bytes(),
            revision_evidence_bytes: default_revision_evidence_bytes(),
            diff_files_bytes: default_diff_files_bytes(),
            result_bytes: default_result_bytes(),
        }
    }
}

fn default_evidence_item_bytes() -> u64 {
    ResultLimits::DEFAULT_EVIDENCE_ITEM_BYTES
}

fn default_revision_evidence_bytes() -> u64 {
    ResultLimits::DEFAULT_REVISION_EVIDENCE_BYTES
}

fn default_diff_files_bytes() -> u64 {
    ResultLimits::DEFAULT_DIFF_FILES_BYTES
}

fn default_result_bytes() -> u64 {
    ResultLimits::DEFAULT_RESULT_BYTES
}

impl ResultSettings {
    /// The limits of the engine.
    pub fn limits(&self) -> ResultLimits {
        ResultLimits::default()
            .with_evidence_item_bytes(self.evidence_item_bytes)
            .with_revision_evidence_bytes(self.revision_evidence_bytes)
            .with_diff_files_bytes(self.diff_files_bytes)
            .with_result_bytes(self.result_bytes)
    }

    /// Refuse a value outside its bounds, naming the setting (the engine would clamp it).
    fn check(&self) -> Result<(), String> {
        let settings = [
            (
                ResultLimits::EVIDENCE_ITEM_BOUND,
                self.evidence_item_bytes,
                ResultLimits::EVIDENCE_ITEM_BYTES,
            ),
            (
                ResultLimits::REVISION_EVIDENCE_BOUND,
                self.revision_evidence_bytes,
                ResultLimits::REVISION_EVIDENCE_BYTES,
            ),
            (
                ResultLimits::DIFF_FILES_BOUND,
                self.diff_files_bytes,
                ResultLimits::DIFF_FILES_BYTES,
            ),
            (
                ResultLimits::RESULT_BOUND,
                self.result_bytes,
                ResultLimits::RESULT_BYTES,
            ),
        ];
        for (path, value, bounds) in settings {
            if !bounds.contains(&value) {
                return Err(format!(
                    "{path} must be between {} and {} (bytes), not {value}",
                    bounds.start(),
                    bounds.end()
                ));
            }
        }
        Ok(())
    }
}

/// The HTTP endpoint: where it listens, who may use it, and its limits (protocol section 11).
///
/// The endpoint speaks plain HTTP/1.1 and listens on loopback addresses only: a deployment that
/// serves other machines puts a TLS-terminating reverse proxy on the same machine in front of
/// it (see the crate README, "Threat model").
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HttpSettings {
    /// The address and port, a loopback address (`127.0.0.1:8411` by default; port 0 picks a
    /// free port, see `address_file`).
    #[serde(default = "default_http_listen")]
    pub listen: SocketAddr,
    /// Serve a host on standard input and output as well. Off by default: with an HTTP
    /// endpoint the process serves HTTP only and runs until it is terminated.
    #[serde(default)]
    pub stdio: bool,
    /// A file the runtime writes the bound address to (`127.0.0.1:41234` and a line feed) once
    /// it listens: for `listen` with port 0.
    #[serde(default)]
    pub address_file: Option<PathBuf>,
    /// The principals, by name (section 11.2). A request without the token of one of them is
    /// refused with `unauthorized`.
    #[serde(default)]
    pub principals: BTreeMap<String, PrincipalSetting>,
    /// Cross-origin requests from browsers: absent (the default), the endpoint sends no CORS
    /// headers and answers `OPTIONS` with `unsupported_op`.
    #[serde(default)]
    pub cors: Option<CorsSettings>,
    /// The longest wait of `events`, `result` and `lease`, in milliseconds (at least 30 000).
    #[serde(default = "default_http_max_wait_ms")]
    pub max_wait_ms: u64,
    /// How long a lease of a remote worker lasts unless it is renewed, in milliseconds
    /// (`expires_in_ms`, section 11.6).
    #[serde(default = "default_http_lease_ms")]
    pub lease_ms: u64,
    /// How often an event stream without events carries a comment, in milliseconds (at most
    /// 15 000, section 11.5).
    #[serde(default = "default_http_heartbeat_ms")]
    pub heartbeat_ms: u64,
    /// Limits (section 11.7).
    #[serde(default)]
    pub limits: HttpLimits,
}

impl Default for HttpSettings {
    fn default() -> Self {
        Self {
            listen: DEFAULT_HTTP_LISTEN,
            stdio: false,
            address_file: None,
            principals: BTreeMap::new(),
            cors: None,
            max_wait_ms: DEFAULT_HTTP_MAX_WAIT_MS,
            lease_ms: DEFAULT_HTTP_LEASE_MS,
            heartbeat_ms: reins_protocol::http::HEARTBEAT_INTERVAL_MS,
            limits: HttpLimits::default(),
        }
    }
}

fn default_http_listen() -> SocketAddr {
    DEFAULT_HTTP_LISTEN
}

fn default_http_max_wait_ms() -> u64 {
    DEFAULT_HTTP_MAX_WAIT_MS
}

fn default_http_lease_ms() -> u64 {
    DEFAULT_HTTP_LEASE_MS
}

fn default_http_heartbeat_ms() -> u64 {
    reins_protocol::http::HEARTBEAT_INTERVAL_MS
}

/// A principal of the HTTP endpoint (section 11.2): its tokens and what it may do.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PrincipalSetting {
    /// Where its bearer tokens are: files and environment variables, never the settings file or
    /// the command line themselves. Several tokens allow rotation.
    pub tokens: Vec<TokenSource>,
    /// The host role: every host operation (section 11.4).
    #[serde(default)]
    pub host: bool,
    /// The remote worker names it may announce and lease as (section 11.6).
    #[serde(default)]
    pub workers: Vec<String>,
    /// Whether a `resolve` of it may record another `identity` than its name.
    #[serde(default)]
    pub act_for_others: bool,
    /// Whether a run it starts may name process workers, which run programs as the runtime's
    /// user. Off by default: such a `start` fails with `denied`.
    #[serde(default)]
    pub process_workers: bool,
}

/// Where a bearer token is: `{"file": PATH}` (the file holds the token; surrounding white space
/// is ignored) or `{"env": NAME}` (the runtime's environment variable `NAME` holds it).
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "snake_case")]
pub enum TokenSource {
    /// A file that holds the token.
    File(PathBuf),
    /// An environment variable of the runtime that holds the token.
    Env(String),
}

/// Browser origins that may call the endpoint.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CorsSettings {
    /// The origins (`https://console.example`), compared exactly.
    pub origins: Vec<String>,
}

/// Limits of the HTTP endpoint (section 11.7).
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HttpLimits {
    /// Open connections; a connection beyond them is closed at once.
    #[serde(default = "default_connections")]
    pub connections: usize,
    /// Requests in flight; more are answered `internal`, `data.reason` `too_many_requests`.
    #[serde(default = "default_requests_in_flight")]
    pub requests_in_flight: usize,
    /// Waiting requests (`events`, `result`, `lease` with `wait_ms`) of one principal at once
    /// (at least 16); more are answered at once, with `Retry-After`.
    #[serde(default = "default_per_principal")]
    pub waits_per_principal: usize,
    /// Event streams of one principal at once (at least 16).
    #[serde(default = "default_per_principal")]
    pub streams_per_principal: usize,
    /// Leases one principal holds at once; `lease` answers 204 beyond.
    #[serde(default = "default_leases_per_principal")]
    pub leases_per_principal: usize,
    /// Leases held at once by every principal together.
    #[serde(default = "default_leases_total")]
    pub leases_total: usize,
    /// Requests waiting for one remote worker name; more fail with `internal`.
    #[serde(default = "default_queued_per_worker")]
    pub queued_per_worker: usize,
    /// Messages one event stream holds before the client takes them. When it is full,
    /// ephemeral events are dropped, and a stream that cannot take a durable event for
    /// `stream_stall_ms` is closed: the client reconnects with `Last-Event-ID`.
    #[serde(default = "default_stream_queue")]
    pub stream_queue: usize,
    /// See `stream_queue`, in milliseconds.
    #[serde(default = "default_stream_stall_ms")]
    pub stream_stall_ms: u64,
    /// How long a client has to send a request's headers, in milliseconds, which is also how
    /// long an idle connection stays open.
    #[serde(default = "default_header_read_ms")]
    pub header_read_ms: u64,
    /// How long a client has to send a request's body, in milliseconds.
    #[serde(default = "default_body_read_ms")]
    pub body_read_ms: u64,
    /// How long a write to a client may wait for it to take bytes, in milliseconds; then the
    /// connection is closed. Without it, a client that sends requests and reads none of the
    /// answers would keep its connection, and with enough of them every connection, forever.
    #[serde(default = "default_write_stall_ms")]
    pub write_stall_ms: u64,
}

impl Default for HttpLimits {
    fn default() -> Self {
        Self {
            connections: default_connections(),
            requests_in_flight: default_requests_in_flight(),
            waits_per_principal: default_per_principal(),
            streams_per_principal: default_per_principal(),
            leases_per_principal: default_leases_per_principal(),
            leases_total: default_leases_total(),
            queued_per_worker: default_queued_per_worker(),
            stream_queue: default_stream_queue(),
            stream_stall_ms: default_stream_stall_ms(),
            header_read_ms: default_header_read_ms(),
            body_read_ms: default_body_read_ms(),
            write_stall_ms: default_write_stall_ms(),
        }
    }
}

fn default_connections() -> usize {
    256
}

fn default_requests_in_flight() -> usize {
    1024
}

fn default_per_principal() -> usize {
    reins_protocol::http::MIN_CONCURRENT_PER_PRINCIPAL
}

fn default_leases_per_principal() -> usize {
    256
}

fn default_leases_total() -> usize {
    4096
}

fn default_queued_per_worker() -> usize {
    4096
}

fn default_stream_queue() -> usize {
    64
}

fn default_stream_stall_ms() -> u64 {
    10_000
}

fn default_header_read_ms() -> u64 {
    30_000
}

fn default_body_read_ms() -> u64 {
    30_000
}

fn default_write_stall_ms() -> u64 {
    10_000
}

impl HttpSettings {
    /// Check what serde cannot. `allowed_elsewhere` lists the variables other settings allow to
    /// leave the process (to workers or model endpoints): a token variable must not be one.
    fn check(&self, allowed_elsewhere: &BTreeSet<&str>) -> Result<(), String> {
        if !self.listen.ip().is_loopback() {
            return Err(format!(
                "http.listen: {} is not a loopback address; the endpoint speaks plain HTTP, so it \
                 listens on loopback only and a TLS-terminating proxy on the same machine serves \
                 other machines",
                self.listen
            ));
        }
        if self.principals.is_empty() {
            return Err(
                "http.principals: the HTTP endpoint needs at least one principal with a token"
                    .to_owned(),
            );
        }
        for (name, principal) in &self.principals {
            if name.parse::<reins_protocol::ident::Name>().is_err() {
                return Err(format!("http.principals: {name:?} is not a name"));
            }
            if principal.tokens.is_empty() {
                return Err(format!("http.principals.{name}.tokens: no token"));
            }
            for source in &principal.tokens {
                if let TokenSource::Env(variable) = source {
                    if !crate::allow::is_variable_name(variable) {
                        return Err(format!(
                            "http.principals.{name}.tokens: {variable:?} is not the name of an environment variable"
                        ));
                    }
                    if allowed_elsewhere.contains(variable.as_str()) {
                        return Err(format!(
                            "http.principals.{name}.tokens: the variable {variable} is also allowed \
                             to leave the process (workers.allow_env_from, models or an MCP \
                             server's env); a token variable must not be"
                        ));
                    }
                }
            }
            let mut workers = BTreeSet::new();
            for worker in &principal.workers {
                if worker.parse::<reins_protocol::ident::Name>().is_err() {
                    return Err(format!(
                        "http.principals.{name}.workers: {worker:?} is not a worker name"
                    ));
                }
                if !workers.insert(worker) {
                    return Err(format!(
                        "http.principals.{name}.workers: {worker} is listed twice"
                    ));
                }
            }
        }
        if let Some(cors) = &self.cors {
            if cors.origins.is_empty() {
                return Err("http.cors.origins: no origin".to_owned());
            }
            for origin in &cors.origins {
                let valid = (origin.starts_with("http://") || origin.starts_with("https://"))
                    && !origin.ends_with('/')
                    && origin.is_ascii()
                    && !origin
                        .bytes()
                        .any(|byte| byte.is_ascii_control() || byte == b' ');
                if !valid {
                    return Err(format!(
                        "http.cors.origins: {origin:?} is not an origin such as https://console.example"
                    ));
                }
            }
        }
        if self.max_wait_ms < reins_protocol::http::MIN_WAIT_CAP_MS {
            return Err(format!(
                "http.max_wait_ms must be at least {}",
                reins_protocol::http::MIN_WAIT_CAP_MS
            ));
        }
        if self.lease_ms == 0 {
            return Err("http.lease_ms must be positive".to_owned());
        }
        if self.heartbeat_ms == 0 || self.heartbeat_ms > reins_protocol::http::HEARTBEAT_INTERVAL_MS
        {
            return Err(format!(
                "http.heartbeat_ms must be between 1 and {}",
                reins_protocol::http::HEARTBEAT_INTERVAL_MS
            ));
        }
        let limits = &self.limits;
        let floor = reins_protocol::http::MIN_CONCURRENT_PER_PRINCIPAL;
        if limits.waits_per_principal < floor || limits.streams_per_principal < floor {
            return Err(format!(
                "http.limits.waits_per_principal and streams_per_principal must be at least {floor}"
            ));
        }
        let positive = [
            ("connections", limits.connections as u64),
            ("requests_in_flight", limits.requests_in_flight as u64),
            ("leases_per_principal", limits.leases_per_principal as u64),
            ("leases_total", limits.leases_total as u64),
            ("queued_per_worker", limits.queued_per_worker as u64),
            ("stream_queue", limits.stream_queue as u64),
            ("stream_stall_ms", limits.stream_stall_ms),
            ("header_read_ms", limits.header_read_ms),
            ("body_read_ms", limits.body_read_ms),
            ("write_stall_ms", limits.write_stall_ms),
        ];
        for (name, value) in positive {
            if value == 0 {
                return Err(format!("http.limits.{name} must be positive"));
            }
        }
        Ok(())
    }
}

/// Settings of the built-in tools (`reins-tools`).
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolSettings {
    /// Options of the `check` tool, as `CheckTool::from_options` reads them: `detect`,
    /// `profiles`, `isolation`, `timeout_ms`. Absent: detection from marker files.
    #[serde(default)]
    pub checks: Option<Value>,
    /// The commands `exec.run` may run. Empty (the default): there is no `exec.run`.
    #[serde(default)]
    pub exec: Vec<ExecRule>,
}

/// Settings of the built-in model adapters (`reins-models`).
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelSettings {
    /// The endpoints (`base_url` values) a run configuration may name in the options of a
    /// binding of a built-in live provider (`anthropic`, `openai`), each with the credential
    /// variables that may be sent to it. Empty by default: a binding that sets `base_url` is
    /// refused with `denied`, because the adapter would send a credential of the runtime to it.
    /// Compared after removing trailing slashes.
    #[serde(default)]
    pub allow_endpoints: Vec<AllowedEndpoint>,
    /// The environment variables a binding of a provider's own endpoint (no `base_url`) may name
    /// in `api_key_env`, the option of a built-in live provider that says which variable of the
    /// runtime's environment holds the credential, besides the provider's own
    /// (`ANTHROPIC_API_KEY` for `anthropic`, `OPENAI_API_KEY` for `openai`). Empty by default:
    /// any other name is refused with `denied`, because the adapter would send that variable's
    /// value to the endpoint. What an endpoint of `allow_endpoints` receives is in its entry.
    #[serde(default)]
    pub allow_key_env: Vec<String>,
    /// Additional providers that replay recorded model calls (`ReplayProvider`), by provider
    /// name. They make no network requests.
    #[serde(default)]
    pub replay: BTreeMap<String, ReplaySetting>,
}

/// An endpoint run configurations may name as `base_url`, and the credential variables of the
/// runtime's environment that may be sent to it.
///
/// In a settings file an entry is the URL alone (no credential may be sent there) or
/// `{"url": URL, "key_env": [NAME, ...]}`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AllowedEndpoint {
    /// The `base_url` value, an `http` or `https` URL with a host and without credentials.
    pub url: String,
    /// The variables a binding at this endpoint may name in `api_key_env`. An `anthropic`
    /// binding that names none sends `ANTHROPIC_API_KEY` or `ANTHROPIC_AUTH_TOKEN`, so it is
    /// allowed only when both are listed. Empty: no credential is sent to the endpoint.
    pub key_env: Vec<String>,
}

impl AllowedEndpoint {
    /// An endpoint that receives no credential.
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            key_env: Vec::new(),
        }
    }

    /// Allow the variable `name` to be sent to the endpoint as well.
    #[must_use]
    pub fn with_key_env(mut self, name: impl Into<String>) -> Self {
        self.key_env.push(name.into());
        self
    }
}

impl From<&str> for AllowedEndpoint {
    fn from(url: &str) -> Self {
        Self::new(url)
    }
}

impl<'de> Deserialize<'de> for AllowedEndpoint {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Entry {
            url: String,
            #[serde(default)]
            key_env: Vec<String>,
        }
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Form {
            Url(String),
            Entry(Entry),
        }
        match Form::deserialize(deserializer).map_err(|_| {
            de::Error::custom("an endpoint is a URL or {\"url\": URL, \"key_env\": [NAME, ...]}")
        })? {
            Form::Url(url) => Ok(Self::new(url)),
            Form::Entry(Entry { url, key_env }) => Ok(Self { url, key_env }),
        }
    }
}

/// A provider that replays a recording file.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReplaySetting {
    /// The JSON Lines recording (`RecordingProvider` output).
    pub file: PathBuf,
    /// Answer calls in recorded order instead of by request key.
    #[serde(default)]
    pub sequential: bool,
}

/// Settings of worker processes (protocol sections 7 and 9).
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerSettings {
    /// How long a worker has to answer `hello`, in milliseconds.
    #[serde(default = "default_hello_ms")]
    pub hello_ms: u64,
    /// How often a worker that exited is started again for one run. Requests in flight when it
    /// exited are sent again where the protocol allows it.
    #[serde(default = "default_max_restarts")]
    pub max_restarts: u32,
    /// How long a worker has to exit after its standard input was closed, in milliseconds,
    /// before it is killed.
    #[serde(default = "default_stop_ms")]
    pub stop_ms: u64,
    /// The variables of the runtime's environment a run configuration may copy into a worker's
    /// environment with `{"from": NAME}`. Empty by default: any `{"from": NAME}` is refused
    /// with `denied`, because the worker is a program the configuration chooses.
    #[serde(default)]
    pub allow_env_from: Vec<String>,
}

impl Default for WorkerSettings {
    fn default() -> Self {
        Self {
            hello_ms: DEFAULT_HELLO_MS,
            max_restarts: DEFAULT_MAX_RESTARTS,
            stop_ms: DEFAULT_STOP_MS,
            allow_env_from: Vec::new(),
        }
    }
}

fn default_hello_ms() -> u64 {
    DEFAULT_HELLO_MS
}

fn default_max_restarts() -> u32 {
    DEFAULT_MAX_RESTARTS
}

fn default_stop_ms() -> u64 {
    DEFAULT_STOP_MS
}

/// MCP servers (`reins-mcp`): processes the runtime starts and speaks the Model Context
/// Protocol with over stdio. Their tools are named `mcp.<server>.<tool>`; a run uses one by
/// listing it in `config.tools`. What a tool may do is what its entry here says, never what the
/// server says: without `effects`, a tool declares every effect class.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct McpSettings {
    /// The servers, by name (`[A-Za-z0-9_-]`, at most 64 characters, not starting with `-`).
    #[serde(default)]
    pub servers: BTreeMap<String, McpServerSetting>,
    /// How long starting a server may take, in milliseconds: the process, the version probe,
    /// the handshake and the tool listing.
    #[serde(default = "default_mcp_init_ms")]
    pub init_ms: u64,
    /// How long the `server/discover` probe waits before a server is taken to be legacy and
    /// sent `initialize`, in milliseconds.
    #[serde(default = "default_mcp_probe_ms")]
    pub probe_ms: u64,
    /// How long a server has to exit after its input was closed, and again after SIGTERM, in
    /// milliseconds.
    #[serde(default = "default_mcp_stop_ms")]
    pub stop_ms: u64,
    /// How many bytes of content a tool's value holds inline; larger content is stored as an
    /// artifact of the run.
    #[serde(default = "default_mcp_max_inline_bytes")]
    pub max_inline_bytes: usize,
}

impl Default for McpSettings {
    fn default() -> Self {
        Self {
            servers: BTreeMap::new(),
            init_ms: reins_mcp::DEFAULT_INIT_MS,
            probe_ms: reins_mcp::DEFAULT_PROBE_MS,
            stop_ms: reins_mcp::DEFAULT_STOP_MS,
            max_inline_bytes: reins_mcp::DEFAULT_MAX_INLINE_BYTES,
        }
    }
}

fn default_mcp_init_ms() -> u64 {
    reins_mcp::DEFAULT_INIT_MS
}

fn default_mcp_probe_ms() -> u64 {
    reins_mcp::DEFAULT_PROBE_MS
}

fn default_mcp_stop_ms() -> u64 {
    reins_mcp::DEFAULT_STOP_MS
}

fn default_mcp_max_inline_bytes() -> usize {
    reins_mcp::DEFAULT_MAX_INLINE_BYTES
}

/// One MCP server: [`reins_mcp::ServerConfig`] and its scope.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct McpServerSetting {
    /// The argument vector. Never run through a shell; the first item is looked up on the
    /// runtime's `PATH` when it holds no path separator.
    pub command: Vec<String>,
    /// Variables added to the baseline of protocol section 9: literals, or `{"from": NAME}` to
    /// copy a variable of the runtime's environment, which must then be set. The settings are
    /// the operator's, so no allowlist applies (unlike `workers.allow_env_from`).
    #[serde(default)]
    pub env: BTreeMap<EnvName, EnvValue>,
    /// The effects of every tool the server offers that `tools` does not classify. Absent:
    /// every effect class.
    #[serde(default)]
    pub effects: Option<Vec<EffectClass>>,
    /// Whether the tools are idempotent unless `tools` says otherwise. Absent: false.
    #[serde(default)]
    pub idempotent: Option<bool>,
    /// Settings of single tools, by their MCP name: `effects`, `idempotent`.
    #[serde(default)]
    pub tools: BTreeMap<String, ToolConfig>,
    /// Who shares a process of the server: `runtime` (the default) or `run`.
    #[serde(default)]
    pub scope: McpScope,
}

impl McpServerSetting {
    /// The server's configuration for `reins-mcp`.
    pub fn config(&self) -> ServerConfig {
        ServerConfig {
            command: self.command.clone(),
            env: self.env.clone(),
            effects: self.effects.clone(),
            idempotent: self.idempotent,
            tools: self.tools.clone(),
        }
    }
}

/// Who shares a process of an MCP server.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpScope {
    /// One process for every run of the runtime, started when the first run that uses the server
    /// becomes active, and stopped when the runtime shuts down. The protocol is stateless (every
    /// request carries what the server needs), so one process can serve calls of many runs.
    #[default]
    Runtime,
    /// One process for each active run, started when the run becomes active here and stopped
    /// when it is no longer: for servers that keep state between calls.
    Run,
}

/// What the command line asks for.
#[derive(Clone, Debug, PartialEq)]
pub enum Invocation {
    /// Serve one host with these settings.
    Serve(Box<Settings>),
    /// Print the usage.
    Help,
    /// Print the version.
    Version,
}

impl Settings {
    /// Settings from the text of a settings file.
    pub fn from_json(text: &str) -> Result<Self, String> {
        let settings: Settings =
            serde_json::from_str(text).map_err(|error| format!("bad settings: {error}"))?;
        settings.check()?;
        Ok(settings)
    }

    /// Interpret the command line (without the program name).
    ///
    /// `--settings FILE` is read first, whatever its position; the other flags override it:
    /// `--store SPEC`, `--state-dir DIR`, `--recover`, `--lease-ms N`, `--log`, and
    /// `--allow-endpoint URL`, which may be repeated and adds an endpoint that receives no
    /// credential to `models.allow_endpoints`, `--allow-endpoint-key NAME=URL`, which may be
    /// repeated and allows the endpoint `URL` together with the variable `NAME` sent to it,
    /// `--allow-key-env NAME`, which may be repeated and adds to `models.allow_key_env`, and
    /// `--allow-env-from NAME`, which may be repeated and adds to `workers.allow_env_from`.
    /// `--http ADDR` sets `http.listen` (a port alone means `127.0.0.1:<port>`),
    /// `--http-address-file FILE` sets `http.address_file` and `--stdio` sets `http.stdio`.
    /// `--help` and `--version` win over everything else.
    pub fn from_args<I, S>(args: I) -> Result<Invocation, String>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let args: Vec<String> = args.into_iter().map(Into::into).collect();
        if args.iter().any(|arg| arg == "--help" || arg == "-h") {
            return Ok(Invocation::Help);
        }
        if args.iter().any(|arg| arg == "--version") {
            return Ok(Invocation::Version);
        }
        let mut flags = Vec::new();
        let mut file = None;
        let mut index = 0;
        while index < args.len() {
            let (flag, inline) = match args[index].split_once('=') {
                Some((flag, value)) if flag.starts_with("--") => (flag, Some(value.to_owned())),
                _ => (args[index].as_str(), None),
            };
            let takes_value = matches!(
                flag,
                "--settings"
                    | "--store"
                    | "--state-dir"
                    | "--lease-ms"
                    | "--allow-endpoint"
                    | "--allow-endpoint-key"
                    | "--allow-key-env"
                    | "--allow-env-from"
                    | "--http"
                    | "--http-address-file"
            );
            let value = if takes_value {
                match inline {
                    Some(value) => Some(value),
                    None => {
                        index += 1;
                        Some(
                            args.get(index)
                                .cloned()
                                .ok_or_else(|| format!("{flag} needs a value"))?,
                        )
                    }
                }
            } else if inline.is_some() {
                return Err(format!("{flag} takes no value"));
            } else {
                None
            };
            match flag {
                "--settings" => {
                    if file.is_some() {
                        return Err("--settings is given twice".to_owned());
                    }
                    file = value;
                }
                "--store"
                | "--state-dir"
                | "--lease-ms"
                | "--allow-endpoint"
                | "--allow-endpoint-key"
                | "--allow-key-env"
                | "--allow-env-from"
                | "--http"
                | "--http-address-file"
                | "--stdio"
                | "--recover"
                | "--log" => flags.push((flag.to_owned(), value)),
                other => return Err(format!("unknown argument {other:?}")),
            }
            index += 1;
        }
        let mut settings = match file {
            Some(path) => {
                let text = std::fs::read_to_string(&path)
                    .map_err(|error| format!("cannot read the settings file {path}: {error}"))?;
                Self::from_json(&text).map_err(|error| format!("{path}: {error}"))?
            }
            None => Settings::default(),
        };
        for (flag, value) in flags {
            let value = value.unwrap_or_default();
            match flag.as_str() {
                "--store" => settings.store = value.parse()?,
                "--state-dir" => {
                    if value.is_empty() {
                        return Err("--state-dir needs a directory".to_owned());
                    }
                    settings.state_dir = Some(PathBuf::from(value));
                }
                "--lease-ms" => {
                    settings.lease_ms = Some(
                        value
                            .parse::<u64>()
                            .ok()
                            .filter(|ms| *ms > 0)
                            .ok_or_else(|| "--lease-ms needs a positive integer".to_owned())?,
                    );
                }
                "--allow-endpoint" => settings
                    .models
                    .allow_endpoints
                    .push(AllowedEndpoint::new(value)),
                "--allow-endpoint-key" => {
                    let (name, url) = value.split_once('=').ok_or_else(|| {
                        format!("--allow-endpoint-key needs NAME=URL, not {value:?}")
                    })?;
                    settings
                        .models
                        .allow_endpoints
                        .push(AllowedEndpoint::new(url).with_key_env(name));
                }
                "--allow-key-env" => settings.models.allow_key_env.push(value),
                "--allow-env-from" => settings.workers.allow_env_from.push(value),
                "--http" => {
                    settings
                        .http
                        .get_or_insert_with(HttpSettings::default)
                        .listen = parse_listen(&value)?;
                }
                "--http-address-file" => {
                    if value.is_empty() {
                        return Err("--http-address-file needs a file".to_owned());
                    }
                    settings
                        .http
                        .get_or_insert_with(HttpSettings::default)
                        .address_file = Some(PathBuf::from(value));
                }
                "--stdio" => {
                    settings
                        .http
                        .get_or_insert_with(HttpSettings::default)
                        .stdio = true
                }
                "--recover" => settings.recover = true,
                "--log" => settings.log = true,
                _ => unreachable!("only known flags are collected"),
            }
        }
        settings.check()?;
        Ok(Invocation::Serve(Box::new(settings)))
    }

    /// Check what serde cannot: endpoints are http or https URLs with a host and without
    /// credentials, numbers are positive.
    pub fn check(&self) -> Result<(), String> {
        let variable = |setting: &str, name: &String| {
            if crate::allow::is_variable_name(name) {
                Ok(())
            } else {
                Err(format!(
                    "{setting}: {name:?} is not the name of an environment variable"
                ))
            }
        };
        for endpoint in &self.models.allow_endpoints {
            crate::allow::normalize(&endpoint.url).map_err(|reason| {
                format!("models.allow_endpoints: {:?}: {reason}", endpoint.url)
            })?;
            for name in &endpoint.key_env {
                variable("models.allow_endpoints key_env", name)?;
            }
        }
        for name in &self.models.allow_key_env {
            variable("models.allow_key_env", name)?;
        }
        for name in &self.workers.allow_env_from {
            variable("workers.allow_env_from", name)?;
        }
        if self.lease_ms == Some(0) {
            return Err("lease_ms must be positive".to_owned());
        }
        if self.workers.hello_ms == 0 || self.workers.stop_ms == 0 {
            return Err("workers.hello_ms and workers.stop_ms must be positive".to_owned());
        }
        self.results.check()?;
        if let Some(checks) = &self.tools.checks {
            if !checks.is_object() {
                return Err("tools.checks must be an object".to_owned());
            }
        }
        for name in self.models.replay.keys() {
            if name.parse::<reins_protocol::ident::Name>().is_err() {
                return Err(format!("models.replay: {name:?} is not a provider name"));
            }
        }
        let mcp = &self.mcp;
        if mcp.init_ms == 0 || mcp.probe_ms == 0 || mcp.stop_ms == 0 {
            return Err("mcp.init_ms, mcp.probe_ms and mcp.stop_ms must be positive".to_owned());
        }
        for (name, server) in &mcp.servers {
            server.config().check(name).map_err(|error| {
                format!(
                    "mcp.servers.{name}{}: {error}",
                    error.path.replace('/', ".")
                )
            })?;
        }
        if let Some(http) = &self.http {
            let mut leaving: BTreeSet<&str> = self
                .workers
                .allow_env_from
                .iter()
                .chain(&self.models.allow_key_env)
                .map(String::as_str)
                .collect();
            for endpoint in &self.models.allow_endpoints {
                leaving.extend(endpoint.key_env.iter().map(String::as_str));
            }
            for server in self.mcp.servers.values() {
                leaving.extend(server.env.values().filter_map(|value| match value {
                    EnvValue::FromEnvironment(name) => Some(name.as_str()),
                    EnvValue::Literal(_) => None,
                }));
            }
            http.check(&leaving)?;
        }
        Ok(())
    }
}

/// The value of `--http`: `HOST:PORT`, `[IPv6]:PORT`, or a port alone on `127.0.0.1`.
fn parse_listen(value: &str) -> Result<SocketAddr, String> {
    if let Ok(port) = value.parse::<u16>() {
        return Ok(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port));
    }
    if let Ok(address) = value.parse::<SocketAddr>() {
        return Ok(address);
    }
    match value.rsplit_once(':') {
        Some(("localhost", port)) => port
            .parse::<u16>()
            .map(|port| SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port))
            .map_err(|_| format!("--http: {value:?} has no valid port")),
        _ => Err(format!(
            "--http needs ADDRESS:PORT or a port, such as 127.0.0.1:8411, not {value:?}"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn serve(args: &[&str]) -> Settings {
        match Settings::from_args(args.iter().copied()).unwrap() {
            Invocation::Serve(settings) => *settings,
            other => panic!("expected settings, got {other:?}"),
        }
    }

    #[test]
    fn defaults() {
        let settings = serve(&[]);
        assert_eq!(settings, Settings::default());
        assert_eq!(settings.store, StoreSetting::Memory);
        assert!(!settings.recover && !settings.log);
        assert_eq!(settings.workers.hello_ms, DEFAULT_HELLO_MS);
        assert!(settings.models.allow_endpoints.is_empty());
    }

    #[test]
    fn flags_override_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        std::fs::write(
            &path,
            r#"{"store": "memory", "recover": false, "models": {"allow_endpoints": ["https://a.example",
                {"url": "https://c.example/v1", "key_env": ["C_KEY"]}], "allow_key_env": ["A_KEY"]},
                "tools": {"exec": [{"argv": ["cargo", "fmt"]}]}, "workers": {"max_restarts": 1, "allow_env_from": ["GOCACHE"]}}"#,
        )
        .unwrap();
        let settings = serve(&[
            "--store=sqlite:/tmp/x.db",
            "--settings",
            path.to_str().unwrap(),
            "--recover",
            "--allow-endpoint",
            "https://b.example/",
            "--allow-key-env=B_KEY",
            "--allow-endpoint-key=D_KEY=https://d.example/v1?x=1",
            "--allow-env-from",
            "CARGO_HOME",
            "--lease-ms",
            "5000",
            "--log",
            "--state-dir",
            "/tmp/state",
        ]);
        assert_eq!(settings.store, StoreSetting::Sqlite("/tmp/x.db".into()));
        assert!(settings.recover && settings.log);
        assert_eq!(settings.lease_ms, Some(5000));
        assert_eq!(settings.state_dir, Some(PathBuf::from("/tmp/state")));
        assert_eq!(
            settings.models.allow_endpoints,
            [
                AllowedEndpoint::new("https://a.example"),
                AllowedEndpoint::new("https://c.example/v1").with_key_env("C_KEY"),
                AllowedEndpoint::new("https://b.example/"),
                AllowedEndpoint::new("https://d.example/v1?x=1").with_key_env("D_KEY"),
            ]
        );
        assert_eq!(settings.models.allow_key_env, ["A_KEY", "B_KEY"]);
        assert_eq!(settings.workers.allow_env_from, ["GOCACHE", "CARGO_HOME"]);
        assert_eq!(settings.tools.exec.len(), 1);
        assert_eq!(settings.workers.max_restarts, 1);
        assert_eq!(settings.workers.hello_ms, DEFAULT_HELLO_MS);
    }

    #[test]
    fn bad_input_is_refused() {
        for args in [
            &["--unknown"][..],
            &["--store"],
            &["--store", "postgres:x"],
            &["--store", "sqlite:"],
            &["--lease-ms", "0"],
            &["--lease-ms", "soon"],
            &["--recover=yes"],
            &["--allow-endpoint", "ftp://x.example"],
            &["--allow-endpoint", "https://user:secret@x.example"],
            &["--allow-endpoint", "not a url"],
            &["--allow-key-env", ""],
            &["--allow-key-env", "A=B"],
            &["--allow-key-env"],
            &["--allow-endpoint-key", "https://x.example"],
            &["--allow-endpoint-key", "=https://x.example"],
            &["--allow-endpoint-key", "KEY=ftp://x.example"],
            &["--allow-env-from", ""],
            &["--allow-env-from", "A=B"],
            &["--settings", "/nonexistent/settings.json"],
        ] {
            assert!(
                Settings::from_args(args.iter().copied()).is_err(),
                "{args:?}"
            );
        }
        for text in [
            r#"{"unknown": 1}"#,
            r#"{"store": "elsewhere"}"#,
            r#"{"tools": {"checks": []}}"#,
            r#"{"workers": {"hello_ms": 0}}"#,
            r#"{"models": {"replay": {"bad name!": {"file": "x"}}}}"#,
            r#"{"models": {"allow_endpoints": [{"url": "https://x.example", "keys": []}]}}"#,
            r#"{"models": {"allow_endpoints": [{"key_env": ["K"]}]}}"#,
            r#"{"models": {"allow_endpoints": [{"url": "https://x.example", "key_env": [""]}]}}"#,
            r#"{"models": {"allow_endpoints": [7]}}"#,
            r#"{"workers": {"allow_env_from": ["A=B"]}}"#,
            r#"{"mcp": {"servers": {"fx": {"command": []}}}}"#,
            r#"{"mcp": {"servers": {"f.x": {"command": ["x"]}}}}"#,
            r#"{"mcp": {"servers": {"fx": {"command": ["x"], "shell": true}}}}"#,
            r#"{"mcp": {"servers": {"fx": {"command": ["x"], "effects": ["fs.delete"]}}}}"#,
            r#"{"mcp": {"servers": {"fx": {"command": ["x"], "scope": "process"}}}}"#,
            r#"{"mcp": {"servers": {"fx": {"command": ["x"], "tools": {"a b": {}}}}}}"#,
            r#"{"mcp": {"init_ms": 0}}"#,
            r#"{"mcp": {"timeout": 1}}"#,
        ] {
            assert!(Settings::from_json(text).is_err(), "{text}");
        }
    }

    /// `results.*` (revision 1.4): defaults and bounds of plan section 4.4; a value outside its
    /// bounds refuses the settings file, naming the setting (the engine would clamp it).
    #[test]
    fn result_bounds_are_checked_naming_the_setting() {
        let defaults = Settings::from_json("{}").unwrap().results;
        assert_eq!(defaults, ResultSettings::default());
        assert_eq!(defaults.limits(), ResultLimits::default());
        assert_eq!(
            (
                defaults.evidence_item_bytes,
                defaults.revision_evidence_bytes,
                defaults.diff_files_bytes,
                defaults.result_bytes
            ),
            (262_144, 4_194_304, 262_144, 16_711_680)
        );
        let edges = Settings::from_json(
            r#"{"results": {"evidence_item_bytes": 1024, "revision_evidence_bytes": 8388608,
                "diff_files_bytes": 0, "result_bytes": 1048576}}"#,
        )
        .unwrap()
        .results;
        assert_eq!(
            edges.limits(),
            ResultLimits::default()
                .with_evidence_item_bytes(1024)
                .with_revision_evidence_bytes(8_388_608)
                .with_diff_files_bytes(0)
                .with_result_bytes(1_048_576)
        );
        for (text, path) in [
            (
                r#"{"results": {"evidence_item_bytes": 1023}}"#,
                "results.evidence_item_bytes",
            ),
            (
                r#"{"results": {"evidence_item_bytes": 1048577}}"#,
                "results.evidence_item_bytes",
            ),
            (
                r#"{"results": {"revision_evidence_bytes": 65535}}"#,
                "results.revision_evidence_bytes",
            ),
            (
                r#"{"results": {"diff_files_bytes": 1048577}}"#,
                "results.diff_files_bytes",
            ),
            (
                r#"{"results": {"result_bytes": 16711681}}"#,
                "results.result_bytes",
            ),
            (
                r#"{"results": {"result_bytes": 1048575}}"#,
                "results.result_bytes",
            ),
        ] {
            let error = Settings::from_json(text).unwrap_err();
            assert!(error.starts_with(path), "{text}: {error}");
        }
        assert!(Settings::from_json(r#"{"results": {"limit": 1}}"#).is_err());
        assert!(Settings::from_json(r#"{"results": {"result_bytes": -1}}"#).is_err());
    }

    #[test]
    fn mcp_servers() {
        let settings = Settings::from_json(
            r#"{"mcp": {"stop_ms": 700, "servers": {
                "fx": {"command": ["python3", "server.py"], "env": {"A": "1", "B": {"from": "C"}},
                       "effects": ["net"], "idempotent": true,
                       "tools": {"write": {"effects": ["fs.write"], "idempotent": false}}},
                "other": {"command": ["/opt/mcp"], "scope": "run"}
            }}}"#,
        )
        .unwrap();
        let mcp = &settings.mcp;
        assert_eq!(mcp.stop_ms, 700);
        assert_eq!(mcp.init_ms, reins_mcp::DEFAULT_INIT_MS);
        assert_eq!(mcp.servers["fx"].scope, McpScope::Runtime);
        assert_eq!(mcp.servers["other"].scope, McpScope::Run);
        let config = mcp.servers["fx"].config();
        assert_eq!(config.effects_of("write"), [EffectClass::FsWrite]);
        assert_eq!(config.effects_of("read"), [EffectClass::Net]);
        assert!(config.idempotent_of("read") && !config.idempotent_of("write"));
        assert_eq!(
            config.env[&EnvName::new("B").unwrap()],
            EnvValue::FromEnvironment(EnvName::new("C").unwrap())
        );
        let config = mcp.servers["other"].config();
        assert_eq!(config.effects_of("any"), EffectClass::ALL);
        assert_eq!(Settings::default().mcp, McpSettings::default());
    }

    /// A settings file with one host principal whose token is in a file, and `extra` merged
    /// into `http`.
    fn http_file(dir: &Path, extra: serde_json::Value) -> PathBuf {
        let mut http = serde_json::json!({
            "principals": {"ops": {"tokens": [{"file": dir.join("ops.token")}], "host": true}}
        });
        for (key, value) in extra.as_object().cloned().unwrap_or_default() {
            http[key] = value;
        }
        let path = dir.join("settings.json");
        std::fs::write(&path, serde_json::json!({"http": http}).to_string()).unwrap();
        path
    }

    #[test]
    fn http_settings_and_flags() {
        let dir = tempfile::tempdir().unwrap();
        let file = http_file(dir.path(), serde_json::json!({}));
        let file = file.to_str().unwrap();
        assert_eq!(serve(&[]).http, None, "no HTTP unless asked for");

        let http = serve(&["--settings", file]).http.unwrap();
        assert_eq!(http.listen, DEFAULT_HTTP_LISTEN);
        assert!(!http.stdio && http.cors.is_none() && http.address_file.is_none());
        assert_eq!(http.max_wait_ms, DEFAULT_HTTP_MAX_WAIT_MS);
        assert_eq!(http.lease_ms, DEFAULT_HTTP_LEASE_MS);
        assert_eq!(
            http.heartbeat_ms,
            reins_protocol::http::HEARTBEAT_INTERVAL_MS
        );
        assert_eq!(http.limits, HttpLimits::default());
        let ops = &http.principals["ops"];
        assert!(ops.host && !ops.act_for_others && !ops.process_workers && ops.workers.is_empty());

        for (flag, expected) in [
            ("9000", "127.0.0.1:9000"),
            ("localhost:9001", "127.0.0.1:9001"),
            ("127.0.0.2:9002", "127.0.0.2:9002"),
            ("[::1]:9003", "[::1]:9003"),
        ] {
            let http = serve(&["--settings", file, "--http", flag]).http.unwrap();
            assert_eq!(http.listen, expected.parse().unwrap(), "{flag}");
        }
        let http = serve(&[
            "--settings",
            file,
            "--stdio",
            "--http-address-file=/run/x/address",
        ])
        .http
        .unwrap();
        assert!(http.stdio);
        assert_eq!(http.address_file, Some(PathBuf::from("/run/x/address")));

        let file = http_file(
            dir.path(),
            serde_json::json!({
                "listen": "127.0.0.1:0", "stdio": true, "max_wait_ms": 30000, "lease_ms": 15000,
                "cors": {"origins": ["https://console.example", "http://localhost:3000"]},
                "principals": {
                    "ops": {"tokens": [{"env": "REINS_OPS_TOKEN"}, {"file": "/etc/reins/ops.token"}],
                            "host": true, "act_for_others": true, "process_workers": true,
                            "workers": ["ci-runner", "gpu-box"]}
                },
                "limits": {"connections": 8, "streams_per_principal": 32}
            }),
        );
        let http = serve(&["--settings", file.to_str().unwrap()]).http.unwrap();
        assert_eq!(http.limits.connections, 8);
        assert_eq!(http.limits.streams_per_principal, 32);
        assert_eq!(
            http.limits.waits_per_principal,
            HttpLimits::default().waits_per_principal
        );
        let ops = &http.principals["ops"];
        assert_eq!(
            ops.tokens,
            [
                TokenSource::Env("REINS_OPS_TOKEN".into()),
                TokenSource::File("/etc/reins/ops.token".into())
            ]
        );
        assert!(ops.act_for_others && ops.process_workers);
        assert_eq!(ops.workers, ["ci-runner", "gpu-box"]);
    }

    #[test]
    fn http_settings_that_would_weaken_the_endpoint_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let refused = |extra: serde_json::Value, args: &[&str]| {
            let file = http_file(dir.path(), extra.clone());
            let mut all = vec!["--settings", file.to_str().unwrap()];
            all.extend_from_slice(args);
            let error = Settings::from_args(all.iter().copied())
                .expect_err(&format!("{extra} {args:?} is refused"));
            assert!(!error.is_empty());
            error
        };
        // Other machines: plain HTTP is for loopback only.
        let error = refused(serde_json::json!({}), &["--http", "0.0.0.0:8411"]);
        assert!(error.contains("loopback"), "{error}");
        refused(serde_json::json!({"listen": "192.0.2.1:8411"}), &[]);
        refused(serde_json::json!({}), &["--http", "[::]:8411"]);
        refused(serde_json::json!({}), &["--http", "example.com:80"]);
        refused(serde_json::json!({}), &["--http", "8411x"]);
        refused(serde_json::json!({}), &["--http-address-file="]);
        // Principals and their tokens.
        refused(serde_json::json!({"principals": {}}), &[]);
        refused(
            serde_json::json!({"principals": {"ops": {"tokens": [], "host": true}}}),
            &[],
        );
        refused(
            serde_json::json!({"principals": {"bad name": {"tokens": [{"file": "/x"}]}}}),
            &[],
        );
        refused(
            serde_json::json!({"principals": {"ops": {"tokens": [{"env": "A=B"}]}}}),
            &[],
        );
        refused(
            serde_json::json!({"principals": {"ops": {"tokens": [{"value": "inline"}]}}}),
            &[],
        );
        refused(
            serde_json::json!({"principals": {"ops": {"tokens": [{"file": "/x"}], "workers": ["a b"]}}}),
            &[],
        );
        refused(
            serde_json::json!({"principals": {"ops": {"tokens": [{"file": "/x"}], "workers": ["w", "w"]}}}),
            &[],
        );
        refused(
            serde_json::json!({"principals": {"ops": {"tokens": [{"file": "/x"}], "admin": true}}}),
            &[],
        );
        // A token variable must not be one that may leave the process.
        let leaving = serde_json::json!({"principals": {"ops": {"tokens": [{"env": "SHARED"}], "host": true}}});
        let error = refused(leaving.clone(), &["--allow-env-from", "SHARED"]);
        assert!(error.contains("SHARED"), "{error}");
        refused(leaving.clone(), &["--allow-key-env", "SHARED"]);
        refused(
            leaving.clone(),
            &["--allow-endpoint-key", "SHARED=https://x.example"],
        );
        let file = http_file(dir.path(), leaving);
        let mut settings: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        settings["mcp"] = serde_json::json!({"servers": {"fx": {"command": ["fx"], "env": {"T": {"from": "SHARED"}}}}});
        let error = Settings::from_json(&settings.to_string())
            .expect_err("a token variable handed to an MCP server is refused");
        assert!(error.contains("SHARED"), "{error}");
        // CORS and the limits.
        refused(serde_json::json!({"cors": {"origins": []}}), &[]);
        refused(serde_json::json!({"cors": {"origins": ["*"]}}), &[]);
        refused(
            serde_json::json!({"cors": {"origins": ["https://a.example/"]}}),
            &[],
        );
        refused(serde_json::json!({"max_wait_ms": 29999}), &[]);
        refused(serde_json::json!({"lease_ms": 0}), &[]);
        refused(serde_json::json!({"heartbeat_ms": 0}), &[]);
        refused(serde_json::json!({"heartbeat_ms": 15001}), &[]);
        refused(
            serde_json::json!({"limits": {"waits_per_principal": 15}}),
            &[],
        );
        refused(
            serde_json::json!({"limits": {"streams_per_principal": 1}}),
            &[],
        );
        for limit in [
            "connections",
            "requests_in_flight",
            "leases_per_principal",
            "leases_total",
            "queued_per_worker",
            "stream_queue",
            "stream_stall_ms",
            "header_read_ms",
            "body_read_ms",
            "write_stall_ms",
        ] {
            refused(serde_json::json!({"limits": {limit: 0}}), &[]);
        }
        refused(serde_json::json!({"limits": {"unknown": 1}}), &[]);
        // `--stdio` alone names no principal.
        assert!(Settings::from_args(["--stdio"]).is_err());
    }

    #[test]
    fn help_and_version() {
        assert_eq!(
            Settings::from_args(["--store", "memory", "--help"]).unwrap(),
            Invocation::Help
        );
        assert_eq!(
            Settings::from_args(["--version"]).unwrap(),
            Invocation::Version
        );
    }
}
