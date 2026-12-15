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

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;
use std::str::FromStr;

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

/// The usage text of the binary.
pub const USAGE: &str = "\
usage: reins-runtime [--settings FILE] [--store memory|sqlite:PATH] [--state-dir DIR]
                     [--recover] [--lease-ms N] [--allow-endpoint URL]...
                     [--allow-endpoint-key NAME=URL]... [--allow-key-env NAME]...
                     [--allow-env-from NAME]... [--log]
       reins-runtime --help | --version

Speaks the Reins protocol (JSON Lines) with one host on standard input and output.
Standard output carries protocol messages only; diagnostics go to standard error with --log.";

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
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
