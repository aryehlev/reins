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
//!   },
//!   "lsp": {"servers": {"rust": {"preset": "rust-analyzer"}}}
//! }
//! ```
//!
//! Flags override the file: see [`Settings::from_args`]. Every setting, with its default and
//! bounds, and every flag is in docs/reference/runtime.md; `tests/readme.rs` checks its tables.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::str::FromStr;

use reins_core::engine::{ArtifactLimits, ChildSettings, EngineBuilder, MediaLimits, ResultLimits};
use reins_mcp::{ServerConfig, ToolConfig};
use reins_protocol::common::EffectClass;
use reins_protocol::config::{EnvName, EnvValue};
use reins_tools::launch::{Limits, Platform};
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
                     [--http-address-file FILE] [--isolation-claims accept|refuse]
                     [--log]
       reins-runtime [--settings FILE] --store sqlite:PATH --compact
       reins-runtime --help | --version

Speaks the Reins protocol (JSON Lines) with one host on standard input and output.
With --http (or http.listen in the settings) it serves the HTTP binding on a loopback address
instead; with --stdio as well, it serves both. Principals and their tokens come from the
settings file only. Standard output carries protocol messages only; diagnostics go to standard
error with --log. With --compact it compacts the SQLite store file, prints its size before and
after, and exits; no runtime may use the file meanwhile.";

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
    /// Recover the non-final runs of the store after the host's `hello` (protocol section 10.3), and
    /// after the `provide` that follows it when the host negotiated that.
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
    /// Language servers: with at least one, the tools `code.definition`, `code.references`,
    /// `code.symbols` and `code.diagnostics` exist. A program that is not installed is reported
    /// by the tools, not at the start.
    #[serde(default)]
    pub lsp: reins_lsp::Options,
    /// The HTTP endpoint (protocol section 11): absent (the default), the runtime serves one
    /// host on standard input and output only.
    #[serde(default)]
    pub http: Option<HttpSettings>,
    /// The bounds of a run's result (protocol sections 5.3, 5.4, 8.4 and 8.10, revision 1.4).
    #[serde(default)]
    pub results: ResultSettings,
    /// What the runtime reclaims of final runs, and when (protocol section 10.3, revision 1.4):
    /// by default nothing.
    #[serde(default)]
    pub retention: RetentionSettings,
    /// Settings of an SQLite store (`store` `sqlite:<path>`); ignored with any other store.
    #[serde(default)]
    pub sqlite: SqliteSettings,
    /// Child runs (protocol section 10.8, revision 1.4): whether the runtime offers the
    /// capability `children`, and the bounds of every run's children.
    #[serde(default)]
    pub children: ChildrenSettings,
    /// What the runtime believes about the isolation of tools it does not contain (protocol
    /// section 10.12, revision 1.4).
    #[serde(default)]
    pub isolation: IsolationSettings,
    /// Controllers (revision 1.4): the bound of the `run_info` of a decide request.
    #[serde(default)]
    pub controllers: ControllerSettings,
    /// What a host on a pipe may provide (protocol section 8.15, revision 1.4).
    #[serde(default)]
    pub host: HostSettings,
    /// The delivery of events to the observers a host or a worker serves (protocol section
    /// 7.9, revision 1.4).
    #[serde(default)]
    pub observers: ObserverSettings,
    /// Context assembly (protocol section 7.9, revision 1.4): the bound of a builder's items.
    #[serde(default)]
    pub context: ContextSettings,
    /// The bounds of the artifacts calls create and read (protocol sections 5.5 and 7.10,
    /// revision 1.4).
    #[serde(default)]
    pub artifacts: ArtifactSettings,
    /// The bounds of the images and documents of a model call (protocol section 7.7, revision
    /// 1.4).
    #[serde(default)]
    pub media: MediaSettings,
}

/// The settings `children.*` (protocol section 10.8): [`ChildSettings`] of the engine. Every
/// member has a default and bounds; a settings file with a value out of bounds is refused,
/// naming its path.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChildrenSettings {
    /// Whether the runtime offers the capability `children` (default true).
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// The most children one `spawn` creates, 1 ..= 64 (default 8).
    #[serde(default = "default_children_per_spawn")]
    pub per_spawn: u64,
    /// The most children one run creates over its life, 1 ..= 256 (default 32).
    #[serde(default = "default_children_per_run")]
    pub per_run: u64,
    /// The largest depth of a child, 1 ..= 8 (default 2): a run at this depth cannot spawn.
    #[serde(default = "default_children_depth")]
    pub depth: u64,
    /// The most children of one parent admitted at once, 1 ..= 64 (default 4); a parent's
    /// `max_concurrency` admits fewer.
    #[serde(default = "default_children_concurrency")]
    pub concurrency: u64,
    /// The most child runs this runtime drives at once, 1 ..= 1024 (default 64). Each child run
    /// starts the process workers of its configuration, so this also bounds their number.
    #[serde(default = "default_children_engine_active")]
    pub engine_active: u64,
    /// The largest `finish` output of a child run, in bytes, 1024 ..= 8388608 (default 1048576).
    #[serde(default = "default_children_output_bytes")]
    pub output_bytes: u64,
    /// The largest `join` event value, in bytes, 65536 ..= 12582912 (default 8388608).
    #[serde(default = "default_children_join_bytes")]
    pub join_bytes: u64,
}

impl Default for ChildrenSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            per_spawn: ChildSettings::DEFAULT_PER_SPAWN,
            per_run: ChildSettings::DEFAULT_PER_RUN,
            depth: ChildSettings::DEFAULT_DEPTH,
            concurrency: ChildSettings::DEFAULT_CONCURRENCY,
            engine_active: ChildSettings::DEFAULT_ENGINE_ACTIVE,
            output_bytes: ChildSettings::DEFAULT_OUTPUT_BYTES,
            join_bytes: ChildSettings::DEFAULT_JOIN_BYTES,
        }
    }
}

impl ChildrenSettings {
    /// The engine's settings.
    pub fn engine(&self) -> ChildSettings {
        ChildSettings::default()
            .with_enabled(self.enabled)
            .with_per_spawn(self.per_spawn)
            .with_per_run(self.per_run)
            .with_depth(self.depth)
            .with_concurrency(self.concurrency)
            .with_engine_active(self.engine_active)
            .with_output_bytes(self.output_bytes)
            .with_join_bytes(self.join_bytes)
    }

    fn check(&self) -> Result<(), String> {
        within(
            "children.per_spawn",
            self.per_spawn,
            &ChildSettings::PER_SPAWN,
        )?;
        within("children.per_run", self.per_run, &ChildSettings::PER_RUN)?;
        within("children.depth", self.depth, &ChildSettings::DEPTH)?;
        within(
            "children.concurrency",
            self.concurrency,
            &ChildSettings::CONCURRENCY,
        )?;
        within(
            "children.engine_active",
            self.engine_active,
            &ChildSettings::ENGINE_ACTIVE,
        )?;
        within(
            "children.output_bytes",
            self.output_bytes,
            &ChildSettings::OUTPUT_BYTES,
        )?;
        within(
            "children.join_bytes",
            self.join_bytes,
            &ChildSettings::JOIN_BYTES,
        )
    }
}

fn default_true() -> bool {
    true
}

fn default_children_per_spawn() -> u64 {
    ChildSettings::DEFAULT_PER_SPAWN
}

fn default_children_per_run() -> u64 {
    ChildSettings::DEFAULT_PER_RUN
}

fn default_children_depth() -> u64 {
    ChildSettings::DEFAULT_DEPTH
}

fn default_children_concurrency() -> u64 {
    ChildSettings::DEFAULT_CONCURRENCY
}

fn default_children_engine_active() -> u64 {
    ChildSettings::DEFAULT_ENGINE_ACTIVE
}

fn default_children_output_bytes() -> u64 {
    ChildSettings::DEFAULT_OUTPUT_BYTES
}

fn default_children_join_bytes() -> u64 {
    ChildSettings::DEFAULT_JOIN_BYTES
}

/// The settings `controllers.*` (protocol section 6.1, revision 1.4). A settings file with a
/// value out of bounds is refused, naming its path.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ControllerSettings {
    /// The largest serialized `run_info` of a run, in bytes, 65536 ..= 8388608 (default
    /// 2097152): [`EngineBuilder::run_info_limit`]. With `children.join_bytes` it is at most
    /// 14 MiB (14680064), so that one decide request carrying both stays under the line bound.
    #[serde(default = "default_run_info_bytes")]
    pub run_info_bytes: u64,
}

impl Default for ControllerSettings {
    fn default() -> Self {
        Self {
            run_info_bytes: EngineBuilder::DEFAULT_RUN_INFO_BYTES,
        }
    }
}

impl ControllerSettings {
    fn check(&self) -> Result<(), String> {
        within(
            EngineBuilder::RUN_INFO_BOUND,
            self.run_info_bytes,
            &EngineBuilder::RUN_INFO_BYTES,
        )
    }
}

fn default_run_info_bytes() -> u64 {
    EngineBuilder::DEFAULT_RUN_INFO_BYTES
}

/// The settings `host.*` (protocol section 8.15, revision 1.4): how many items of each kind a
/// host on a pipe may provide, counted per connection, the items of its `hello` included. A
/// `provide` that would exceed one is refused and changes nothing; `hello` itself is not
/// bounded by them. A settings file with a value out of bounds is refused, naming its path.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostSettings {
    /// Controllers, 1 ..= 4096 (default 256).
    #[serde(default = "default_host_max_controllers")]
    pub max_controllers: u64,
    /// Tools, 1 ..= 8192 (default 1024).
    #[serde(default = "default_host_max_tools")]
    pub max_tools: u64,
    /// Model providers, 1 ..= 4096 (default 256).
    #[serde(default = "default_host_max_models")]
    pub max_models: u64,
    /// Policies, 1 ..= 1024 (default 64).
    #[serde(default = "default_host_max_policies")]
    pub max_policies: u64,
    /// Context builders, 1 ..= 1024 (default 64).
    #[serde(default = "default_host_max_context_builders")]
    pub max_context_builders: u64,
    /// Observers, 1 ..= 256 (default 16).
    #[serde(default = "default_host_max_observers")]
    pub max_observers: u64,
}

impl HostSettings {
    /// Default of `host.max_controllers`.
    pub const DEFAULT_MAX_CONTROLLERS: u64 = 256;
    /// Bounds of `host.max_controllers`.
    pub const MAX_CONTROLLERS: std::ops::RangeInclusive<u64> = 1..=4096;
    /// Default of `host.max_tools`.
    pub const DEFAULT_MAX_TOOLS: u64 = 1024;
    /// Bounds of `host.max_tools`.
    pub const MAX_TOOLS: std::ops::RangeInclusive<u64> = 1..=8192;
    /// Default of `host.max_models`.
    pub const DEFAULT_MAX_MODELS: u64 = 256;
    /// Bounds of `host.max_models`.
    pub const MAX_MODELS: std::ops::RangeInclusive<u64> = 1..=4096;
    /// Default of `host.max_policies`.
    pub const DEFAULT_MAX_POLICIES: u64 = 64;
    /// Bounds of `host.max_policies`.
    pub const MAX_POLICIES: std::ops::RangeInclusive<u64> = 1..=1024;
    /// Default of `host.max_context_builders`.
    pub const DEFAULT_MAX_CONTEXT_BUILDERS: u64 = 64;
    /// Bounds of `host.max_context_builders`.
    pub const MAX_CONTEXT_BUILDERS: std::ops::RangeInclusive<u64> = 1..=1024;
    /// Default of `host.max_observers`.
    pub const DEFAULT_MAX_OBSERVERS: u64 = 16;
    /// Bounds of `host.max_observers`.
    pub const MAX_OBSERVERS: std::ops::RangeInclusive<u64> = 1..=256;

    fn check(&self) -> Result<(), String> {
        within(
            "host.max_controllers",
            self.max_controllers,
            &Self::MAX_CONTROLLERS,
        )?;
        within("host.max_tools", self.max_tools, &Self::MAX_TOOLS)?;
        within("host.max_models", self.max_models, &Self::MAX_MODELS)?;
        within("host.max_policies", self.max_policies, &Self::MAX_POLICIES)?;
        within(
            "host.max_context_builders",
            self.max_context_builders,
            &Self::MAX_CONTEXT_BUILDERS,
        )?;
        within(
            "host.max_observers",
            self.max_observers,
            &Self::MAX_OBSERVERS,
        )
    }
}

impl Default for HostSettings {
    fn default() -> Self {
        Self {
            max_controllers: Self::DEFAULT_MAX_CONTROLLERS,
            max_tools: Self::DEFAULT_MAX_TOOLS,
            max_models: Self::DEFAULT_MAX_MODELS,
            max_policies: Self::DEFAULT_MAX_POLICIES,
            max_context_builders: Self::DEFAULT_MAX_CONTEXT_BUILDERS,
            max_observers: Self::DEFAULT_MAX_OBSERVERS,
        }
    }
}

fn default_host_max_controllers() -> u64 {
    HostSettings::DEFAULT_MAX_CONTROLLERS
}

fn default_host_max_tools() -> u64 {
    HostSettings::DEFAULT_MAX_TOOLS
}

fn default_host_max_models() -> u64 {
    HostSettings::DEFAULT_MAX_MODELS
}

fn default_host_max_policies() -> u64 {
    HostSettings::DEFAULT_MAX_POLICIES
}

fn default_host_max_context_builders() -> u64 {
    HostSettings::DEFAULT_MAX_CONTEXT_BUILDERS
}

fn default_host_max_observers() -> u64 {
    HostSettings::DEFAULT_MAX_OBSERVERS
}

/// The settings `observers.*` (protocol section 7.9, revision 1.4): how the events of a run are
/// delivered to the observers a host or a worker serves. Per (observer, run), one batch is in
/// flight at a time and a queue holds what waits; when the queue is full the oldest events are
/// dropped and the next batch counts them in `dropped`. A settings file with a value out of
/// bounds is refused, naming its path.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ObserverSettings {
    /// Events the queue of one (observer, run) holds, 16 ..= 65536 (default 1024).
    #[serde(default = "default_observers_queue_events")]
    pub queue_events: u64,
    /// Serialized bytes the queue of one (observer, run) holds, 65536 ..= 67108864 (default
    /// 4194304).
    #[serde(default = "default_observers_queue_bytes")]
    pub queue_bytes: u64,
    /// Events of one batch, 1 ..= 4096 (default 256).
    #[serde(default = "default_observers_batch_events")]
    pub batch_events: u64,
    /// Serialized bytes of the events of one batch, 4096 ..= 8388608 (default 1048576). An event
    /// larger than this travels in a batch of its own.
    #[serde(default = "default_observers_batch_bytes")]
    pub batch_bytes: u64,
    /// The `deadline_ms` of an `invoke` that delivers a batch, 100 ..= 300000 (default 10000).
    #[serde(default = "default_observers_deadline_ms")]
    pub deadline_ms: u64,
    /// How long the queue of a run that reached a final status, or is no longer active here,
    /// is still delivered before it is discarded, 0 ..= 60000 milliseconds (default 5000).
    #[serde(default = "default_observers_flush_ms")]
    pub flush_ms: u64,
}

impl ObserverSettings {
    /// Default of `observers.queue_events`.
    pub const DEFAULT_QUEUE_EVENTS: u64 = 1024;
    /// Bounds of `observers.queue_events`.
    pub const QUEUE_EVENTS: std::ops::RangeInclusive<u64> = 16..=65_536;
    /// Default of `observers.queue_bytes`.
    pub const DEFAULT_QUEUE_BYTES: u64 = 4_194_304;
    /// Bounds of `observers.queue_bytes`.
    pub const QUEUE_BYTES: std::ops::RangeInclusive<u64> = 65_536..=67_108_864;
    /// Default of `observers.batch_events`.
    pub const DEFAULT_BATCH_EVENTS: u64 = 256;
    /// Bounds of `observers.batch_events`.
    pub const BATCH_EVENTS: std::ops::RangeInclusive<u64> = 1..=4096;
    /// Default of `observers.batch_bytes`.
    pub const DEFAULT_BATCH_BYTES: u64 = 1_048_576;
    /// Bounds of `observers.batch_bytes`.
    pub const BATCH_BYTES: std::ops::RangeInclusive<u64> = 4096..=8_388_608;
    /// Default of `observers.deadline_ms`.
    pub const DEFAULT_DEADLINE_MS: u64 = 10_000;
    /// Bounds of `observers.deadline_ms`.
    pub const DEADLINE_MS: std::ops::RangeInclusive<u64> = 100..=300_000;
    /// Default of `observers.flush_ms`.
    pub const DEFAULT_FLUSH_MS: u64 = 5_000;
    /// Bounds of `observers.flush_ms`.
    pub const FLUSH_MS: std::ops::RangeInclusive<u64> = 0..=60_000;

    fn check(&self) -> Result<(), String> {
        within(
            "observers.queue_events",
            self.queue_events,
            &Self::QUEUE_EVENTS,
        )?;
        within(
            "observers.queue_bytes",
            self.queue_bytes,
            &Self::QUEUE_BYTES,
        )?;
        within(
            "observers.batch_events",
            self.batch_events,
            &Self::BATCH_EVENTS,
        )?;
        within(
            "observers.batch_bytes",
            self.batch_bytes,
            &Self::BATCH_BYTES,
        )?;
        within(
            "observers.deadline_ms",
            self.deadline_ms,
            &Self::DEADLINE_MS,
        )?;
        within("observers.flush_ms", self.flush_ms, &Self::FLUSH_MS)
    }
}

impl Default for ObserverSettings {
    fn default() -> Self {
        Self {
            queue_events: Self::DEFAULT_QUEUE_EVENTS,
            queue_bytes: Self::DEFAULT_QUEUE_BYTES,
            batch_events: Self::DEFAULT_BATCH_EVENTS,
            batch_bytes: Self::DEFAULT_BATCH_BYTES,
            deadline_ms: Self::DEFAULT_DEADLINE_MS,
            flush_ms: Self::DEFAULT_FLUSH_MS,
        }
    }
}

fn default_observers_queue_events() -> u64 {
    ObserverSettings::DEFAULT_QUEUE_EVENTS
}

fn default_observers_queue_bytes() -> u64 {
    ObserverSettings::DEFAULT_QUEUE_BYTES
}

fn default_observers_batch_events() -> u64 {
    ObserverSettings::DEFAULT_BATCH_EVENTS
}

fn default_observers_batch_bytes() -> u64 {
    ObserverSettings::DEFAULT_BATCH_BYTES
}

fn default_observers_deadline_ms() -> u64 {
    ObserverSettings::DEFAULT_DEADLINE_MS
}

fn default_observers_flush_ms() -> u64 {
    ObserverSettings::DEFAULT_FLUSH_MS
}

/// The settings `context.*` (protocol section 7.9, revision 1.4). A settings file with a value
/// out of bounds is refused, naming its path.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContextSettings {
    /// The most items a context builder may report for one model call, 1 ..= 65536 (default
    /// 4096): [`EngineBuilder::context_items`]. More fail the model attempt.
    #[serde(default = "default_context_items")]
    pub items: u64,
}

impl Default for ContextSettings {
    fn default() -> Self {
        Self {
            items: default_context_items(),
        }
    }
}

impl ContextSettings {
    fn check(&self) -> Result<(), String> {
        let bounds = EngineBuilder::CONTEXT_ITEMS;
        within(
            EngineBuilder::CONTEXT_ITEMS_BOUND,
            self.items,
            &(*bounds.start() as u64..=*bounds.end() as u64),
        )
    }

    /// The engine's setting (checked against the same bounds at load).
    pub fn items(&self) -> usize {
        usize::try_from(self.items).unwrap_or(usize::MAX)
    }
}

fn default_context_items() -> u64 {
    EngineBuilder::DEFAULT_CONTEXT_ITEMS as u64
}

/// The settings `artifacts.*` (protocol sections 5.5 and 7.10, revision 1.4): the bounds of the
/// artifacts tools and controllers create and read while a call is in flight, in process and on
/// the wire alike: [`ArtifactLimits`]. A settings file with a value out of bounds is refused,
/// naming its path.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArtifactSettings {
    /// The content bytes of one put, 4096 ..= 8388608 (default 4194304).
    #[serde(default = "default_artifacts_put_bytes")]
    pub put_bytes: u64,
    /// Puts per call, 1 ..= 1024 (default 64).
    #[serde(default = "default_artifacts_call_puts")]
    pub call_puts: u64,
    /// Bytes put per call, 1048576 ..= 268435456 (default 33554432).
    #[serde(default = "default_artifacts_call_bytes")]
    pub call_bytes: u64,
    /// Reads per call, 1 ..= 65536 (default 1024); also how many references the runtime takes
    /// from a request it sends to a peer, which is what that peer may read.
    #[serde(default = "default_artifacts_call_reads")]
    pub call_reads: u64,
    /// Bytes put per run while it is active in this process, 1048576 ..= 4294967296 (default
    /// 268435456).
    #[serde(default = "default_artifacts_run_bytes")]
    pub run_bytes: u64,
}

impl Default for ArtifactSettings {
    fn default() -> Self {
        Self {
            put_bytes: ArtifactLimits::DEFAULT_PUT_BYTES,
            call_puts: u64::from(ArtifactLimits::DEFAULT_CALL_PUTS),
            call_bytes: ArtifactLimits::DEFAULT_CALL_BYTES,
            call_reads: u64::from(ArtifactLimits::DEFAULT_CALL_READS),
            run_bytes: ArtifactLimits::DEFAULT_RUN_BYTES,
        }
    }
}

impl ArtifactSettings {
    /// The engine's limits (checked against the same bounds at load).
    pub fn limits(&self) -> ArtifactLimits {
        let count = |value: u64| u32::try_from(value).unwrap_or(u32::MAX);
        ArtifactLimits::default()
            .with_put_bytes(self.put_bytes)
            .with_call_puts(count(self.call_puts))
            .with_call_bytes(self.call_bytes)
            .with_call_reads(count(self.call_reads))
            .with_run_bytes(self.run_bytes)
    }

    fn check(&self) -> Result<(), String> {
        let counts = |bounds: std::ops::RangeInclusive<u32>| {
            u64::from(*bounds.start())..=u64::from(*bounds.end())
        };
        within(
            ArtifactLimits::PUT_BOUND,
            self.put_bytes,
            &ArtifactLimits::PUT_BYTES,
        )?;
        within(
            ArtifactLimits::CALL_PUTS_BOUND,
            self.call_puts,
            &counts(ArtifactLimits::CALL_PUTS),
        )?;
        within(
            ArtifactLimits::CALL_BYTES_BOUND,
            self.call_bytes,
            &ArtifactLimits::CALL_BYTES,
        )?;
        within(
            ArtifactLimits::CALL_READS_BOUND,
            self.call_reads,
            &counts(ArtifactLimits::CALL_READS),
        )?;
        within(
            ArtifactLimits::RUN_BOUND,
            self.run_bytes,
            &ArtifactLimits::RUN_BYTES,
        )
    }
}

fn default_artifacts_put_bytes() -> u64 {
    ArtifactLimits::DEFAULT_PUT_BYTES
}

fn default_artifacts_call_puts() -> u64 {
    u64::from(ArtifactLimits::DEFAULT_CALL_PUTS)
}

fn default_artifacts_call_bytes() -> u64 {
    ArtifactLimits::DEFAULT_CALL_BYTES
}

fn default_artifacts_call_reads() -> u64 {
    u64::from(ArtifactLimits::DEFAULT_CALL_READS)
}

fn default_artifacts_run_bytes() -> u64 {
    ArtifactLimits::DEFAULT_RUN_BYTES
}

/// The settings `media.*` (protocol section 7.7, revision 1.4): the decoded bytes of the image
/// and document blocks of a model call, whether inline or read from artifacts:
/// [`MediaLimits`]. A settings file with a value out of bounds is refused, naming its path.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MediaSettings {
    /// One block, 1024 ..= 8388608 (default 5242880).
    #[serde(default = "default_media_item_bytes")]
    pub item_bytes: u64,
    /// All blocks of one call, 1024 ..= 10485760 (default 8388608).
    #[serde(default = "default_media_call_bytes")]
    pub call_bytes: u64,
}

impl Default for MediaSettings {
    fn default() -> Self {
        Self {
            item_bytes: MediaLimits::DEFAULT_ITEM_BYTES,
            call_bytes: MediaLimits::DEFAULT_CALL_BYTES,
        }
    }
}

impl MediaSettings {
    /// The engine's limits (checked against the same bounds at load).
    pub fn limits(&self) -> MediaLimits {
        MediaLimits::default()
            .with_item_bytes(self.item_bytes)
            .with_call_bytes(self.call_bytes)
    }

    fn check(&self) -> Result<(), String> {
        within(
            MediaLimits::ITEM_BOUND,
            self.item_bytes,
            &MediaLimits::ITEM_BYTES,
        )?;
        within(
            MediaLimits::CALL_BOUND,
            self.call_bytes,
            &MediaLimits::CALL_BYTES,
        )
    }
}

fn default_media_item_bytes() -> u64 {
    MediaLimits::DEFAULT_ITEM_BYTES
}

fn default_media_call_bytes() -> u64 {
    MediaLimits::DEFAULT_CALL_BYTES
}

/// The settings `isolation.*`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IsolationSettings {
    /// What the runtime does with the isolation level a tool served by a host or a remote worker
    /// declares (flag `--isolation-claims`): `accept` it as the peer's claim (the default) or
    /// `refuse` it, so that such a tool declaring `process` or `sandbox` is disabled with
    /// `isolation_unavailable` and `data.reason` `not_contained`.
    #[serde(default)]
    pub peer_claims: PeerClaims,
}

/// `isolation.peer_claims`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PeerClaims {
    /// The level a peer's tool declares is its claim, as in revision 1.3.
    #[default]
    Accept,
    /// The runtime does not contain a peer's tool, so one declaring `process` or `sandbox` is
    /// disabled.
    Refuse,
}

impl FromStr for PeerClaims {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        match text {
            "accept" => Ok(PeerClaims::Accept),
            "refuse" => Ok(PeerClaims::Refuse),
            _ => Err(format!(
                "--isolation-claims is accept or refuse, not {text:?}"
            )),
        }
    }
}

/// Resource limits of the processes the runtime starts (`workers.limits` for workers and MCP
/// servers, `tools.limits` for the commands of the built-in tools): [`Limits`] of the
/// launcher. Each member is optional; an absent one leaves the limit the runtime has. A member
/// the platform cannot enforce is refused when the settings are loaded, never ignored:
/// `memory_mb` on macOS, every member on Windows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LimitsSetting {
    /// The address space in MiB, 16 ..= 1048576.
    #[serde(default)]
    pub memory_mb: Option<u64>,
    /// CPU time in seconds over the life of the process, 1 ..= 2592000. A worker that uses it up
    /// is ended by the kernel and restarted within `workers.max_restarts`.
    #[serde(default)]
    pub cpu_seconds: Option<u64>,
    /// Open file descriptors, 16 ..= 1048576.
    #[serde(default)]
    pub open_files: Option<u64>,
    /// The largest file the process may write, in MiB, 1 ..= 1048576.
    #[serde(default)]
    pub file_size_mb: Option<u64>,
}

impl LimitsSetting {
    /// The launcher's limits, checked for `platform`; an error names the member under `section`
    /// (`workers.limits.memory_mb: ...`).
    pub fn limits_for(&self, section: &str, platform: Platform) -> Result<Limits, String> {
        let mut limits = Limits::default();
        let members = [
            ("memory_mb", self.memory_mb),
            ("cpu_seconds", self.cpu_seconds),
            ("open_files", self.open_files),
            ("file_size_mb", self.file_size_mb),
        ];
        for (member, value) in members {
            if let Some(value) = value {
                limits.set(member, value).map_err(|error| {
                    format!("{section}.limits.{}: {}", error.member, error.message)
                })?;
            }
        }
        limits
            .check(platform)
            .map_err(|error| format!("{section}.limits.{}: {}", error.member, error.message))?;
        Ok(limits)
    }

    /// The launcher's limits on this platform (checked by [`Settings::check`]).
    pub fn limits(&self) -> Limits {
        self.limits_for("", Platform::current()).unwrap_or_default()
    }
}

/// The longest retention period, in milliseconds: 365 days.
pub const MAX_RETENTION_MS: u64 = 31_536_000_000;
/// How often the retention sweeper runs, by default (milliseconds).
pub const DEFAULT_SWEEP_INTERVAL_MS: u64 = 60_000;
/// The bounds of `retention.sweep_interval_ms`.
pub const SWEEP_INTERVAL_MS: std::ops::RangeInclusive<u64> = 1_000..=86_400_000;
/// How many runs one sweep handles in each of its passes, by default.
pub const DEFAULT_SWEEP_BATCH: usize = 100;
/// The bounds of `retention.sweep_batch`.
pub const SWEEP_BATCH: std::ops::RangeInclusive<usize> = 1..=10_000;
/// How many pages of the store file a sweep that deleted runs gives back, by default (16 MiB at
/// 4 KiB pages).
pub const DEFAULT_RECLAIM_PAGES: u32 = 4_096;
/// The bounds of `retention.reclaim_pages` (0 gives nothing back).
pub const RECLAIM_PAGES: std::ops::RangeInclusive<u32> = 0..=1_048_576;

/// Retention (protocol section 10.3, revision 1.4): the runtime may reclaim the workspaces of a
/// final run, and remove a final run from its store, once it ended this long ago. Both are off
/// by default. A sweeper runs every `sweep_interval_ms` while either period is set; a run whose
/// workspaces are reclaimed keeps its result, events and artifacts, and a removed run is
/// `not_found` for every operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RetentionSettings {
    /// Reclaim the workspaces of a final run this many milliseconds after it ended: absent
    /// (never) by default, 0 to 31 536 000 000.
    #[serde(default)]
    pub workspaces_after_ms: Option<u64>,
    /// Remove a final run from the store this many milliseconds after it ended (its workspaces
    /// go first): absent (never) by default, 0 to 31 536 000 000, and not less than
    /// `workspaces_after_ms` when both are set.
    #[serde(default)]
    pub runs_after_ms: Option<u64>,
    /// How often the sweeper runs: 60 000 by default, 1 000 to 86 400 000.
    #[serde(default = "default_sweep_interval_ms")]
    pub sweep_interval_ms: u64,
    /// How many runs one sweep handles in each pass (workspaces, runs): 100 by default, 1 to
    /// 10 000. The sweep goes on where it stopped the next time.
    #[serde(default = "default_sweep_batch")]
    pub sweep_batch: usize,
    /// How many pages of the store file a sweep that removed runs gives back to the file
    /// system (`Store::reclaim`; SQLite files created by revision 1.4 or converted by
    /// `--compact`): 4 096 by default, 0 to 1 048 576; 0 gives nothing back.
    #[serde(default = "default_reclaim_pages")]
    pub reclaim_pages: u32,
}

impl Default for RetentionSettings {
    fn default() -> Self {
        Self {
            workspaces_after_ms: None,
            runs_after_ms: None,
            sweep_interval_ms: DEFAULT_SWEEP_INTERVAL_MS,
            sweep_batch: DEFAULT_SWEEP_BATCH,
            reclaim_pages: DEFAULT_RECLAIM_PAGES,
        }
    }
}

fn default_sweep_interval_ms() -> u64 {
    DEFAULT_SWEEP_INTERVAL_MS
}

fn default_sweep_batch() -> usize {
    DEFAULT_SWEEP_BATCH
}

fn default_reclaim_pages() -> u32 {
    DEFAULT_RECLAIM_PAGES
}

impl RetentionSettings {
    /// Whether anything is reclaimed: the sweeper runs.
    pub fn enabled(&self) -> bool {
        self.workspaces_after_ms.is_some() || self.runs_after_ms.is_some()
    }

    /// Refuse a value outside its bounds, naming the setting.
    fn check(&self) -> Result<(), String> {
        for (path, value) in [
            ("retention.workspaces_after_ms", self.workspaces_after_ms),
            ("retention.runs_after_ms", self.runs_after_ms),
        ] {
            if let Some(value) = value.filter(|value| *value > MAX_RETENTION_MS) {
                return Err(format!(
                    "{path} must be between 0 and {MAX_RETENTION_MS} (milliseconds), not {value}"
                ));
            }
        }
        if let (Some(workspaces), Some(runs)) = (self.workspaces_after_ms, self.runs_after_ms) {
            if runs < workspaces {
                return Err(format!(
                    "retention.runs_after_ms ({runs}) must not be less than \
                     retention.workspaces_after_ms ({workspaces}): a run's workspaces are \
                     reclaimed before the run"
                ));
            }
        }
        if !SWEEP_INTERVAL_MS.contains(&self.sweep_interval_ms) {
            return Err(format!(
                "retention.sweep_interval_ms must be between {} and {} (milliseconds), not {}",
                SWEEP_INTERVAL_MS.start(),
                SWEEP_INTERVAL_MS.end(),
                self.sweep_interval_ms
            ));
        }
        if !SWEEP_BATCH.contains(&self.sweep_batch) {
            return Err(format!(
                "retention.sweep_batch must be between {} and {} (runs), not {}",
                SWEEP_BATCH.start(),
                SWEEP_BATCH.end(),
                self.sweep_batch
            ));
        }
        if !RECLAIM_PAGES.contains(&self.reclaim_pages) {
            return Err(format!(
                "retention.reclaim_pages must be between {} and {} (pages), not {}",
                RECLAIM_PAGES.start(),
                RECLAIM_PAGES.end(),
                self.reclaim_pages
            ));
        }
        Ok(())
    }
}

/// Settings of an SQLite store.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SqliteSettings {
    /// Open a store file on a network or FUSE file system (NFS, SMB, sshfs, a Windows share)
    /// instead of refusing it: `false` by default. SQLite's locks and its write-ahead log are
    /// unsafe there when more than one host opens the file; set it only if exactly one host ever
    /// opens the file and its locks are known to work. It never makes sharing a store between
    /// machines safe.
    #[serde(default)]
    pub allow_network_filesystem: bool,
}

impl SqliteSettings {
    /// The options of the store.
    pub fn options(&self) -> reins_sqlite::SqliteOptions {
        reins_sqlite::SqliteOptions::default()
            .with_allow_network_filesystem(self.allow_network_filesystem)
    }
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
/// it (docs/reference/runtime.md, "Threat model").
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
    /// The runs its host operations may name: every run of the store (`"all"`, the default) or
    /// only those it started over HTTP (`"own"`); every other run does not exist for it
    /// (revision 1.4).
    #[serde(default)]
    pub runs: RunScope,
    /// The remote workers its runs may name, at most [`MAX_PRINCIPAL_REMOTE_WORKERS`]; absent,
    /// any. A `start` that names another fails with `denied` (revision 1.4).
    #[serde(default)]
    pub remote_workers: Option<Vec<String>>,
}

/// The most remote worker names `http.principals.<name>.remote_workers` lists.
pub const MAX_PRINCIPAL_REMOTE_WORKERS: usize = 1024;

/// Which runs the host operations of an HTTP principal may name
/// (`http.principals.<name>.runs`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunScope {
    /// Every run of the store, as before revision 1.4.
    #[default]
    All,
    /// Only the runs it started over HTTP: their `x-owner` mark names it.
    Own,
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
    /// The origins as a browser sends them (`https://console.example`: lower case, no default
    /// port, no path), compared exactly.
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
                             to leave the process (workers.allow_env_from, models, the env or \
                             token of an MCP server, the env of a language server); a token \
                             variable must not be"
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
            if let Some(remote) = &principal.remote_workers {
                if remote.len() > MAX_PRINCIPAL_REMOTE_WORKERS {
                    return Err(format!(
                        "http.principals.{name}.remote_workers lists at most {MAX_PRINCIPAL_REMOTE_WORKERS} names, not {}",
                        remote.len()
                    ));
                }
                let mut names = BTreeSet::new();
                for worker in remote {
                    if worker.parse::<reins_protocol::ident::Name>().is_err() {
                        return Err(format!(
                            "http.principals.{name}.remote_workers: {worker:?} is not a worker name"
                        ));
                    }
                    if !names.insert(worker) {
                        return Err(format!(
                            "http.principals.{name}.remote_workers: {worker} is listed twice"
                        ));
                    }
                }
            }
        }
        if let Some(cors) = &self.cors {
            if cors.origins.is_empty() {
                return Err("http.cors.origins: no origin".to_owned());
            }
            for origin in &cors.origins {
                // As a browser sends it: lower case, no default port, no path. Another spelling
                // would never equal an `Origin` header.
                let sent = reins_models::reqwest::Url::parse(origin)
                    .ok()
                    .filter(|url| matches!(url.scheme(), "http" | "https"))
                    .map(|url| url.origin().ascii_serialization());
                match sent {
                    Some(sent) if sent == *origin => {}
                    Some(sent) => {
                        return Err(format!(
                            "http.cors.origins: {origin:?} never matches; a browser sends {sent:?}"
                        ))
                    }
                    None => {
                        return Err(format!(
                            "http.cors.origins: {origin:?} is not an origin such as https://console.example"
                        ))
                    }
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
    /// The commands `exec.run` may run, each with a program. Empty (the default): there is no
    /// `exec.run`.
    #[serde(default)]
    pub exec: Vec<ExecRule>,
    /// The resource limits of the commands the built-in tools run (`exec.run`, git, checks).
    #[serde(default)]
    pub limits: LimitsSetting,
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
    /// The resource limits of worker processes and of MCP servers started with a `command`, not
    /// of language servers.
    #[serde(default)]
    pub limits: LimitsSetting,
}

impl Default for WorkerSettings {
    fn default() -> Self {
        Self {
            hello_ms: DEFAULT_HELLO_MS,
            max_restarts: DEFAULT_MAX_RESTARTS,
            stop_ms: DEFAULT_STOP_MS,
            allow_env_from: Vec::new(),
            limits: LimitsSetting::default(),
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
    /// The bounds of the Streamable HTTP transport.
    #[serde(default)]
    pub http: McpHttpSettings,
    /// How many continuations of tool calls that wait for input (elicitation, sampling) are kept
    /// per server, 1 ..= 65536 (default 1024); the oldest go first.
    #[serde(default = "default_mcp_continuations")]
    pub continuations: usize,
    /// How long such a continuation can be used, in milliseconds, 1000 ..= 604800000 (default
    /// 86400000, a day).
    #[serde(default = "default_mcp_continuation_ms")]
    pub continuation_ms: u64,
}

impl Default for McpSettings {
    fn default() -> Self {
        Self {
            servers: BTreeMap::new(),
            init_ms: reins_mcp::DEFAULT_INIT_MS,
            probe_ms: reins_mcp::DEFAULT_PROBE_MS,
            stop_ms: reins_mcp::DEFAULT_STOP_MS,
            max_inline_bytes: reins_mcp::DEFAULT_MAX_INLINE_BYTES,
            http: McpHttpSettings::default(),
            continuations: reins_mcp::DEFAULT_CONTINUATIONS,
            continuation_ms: reins_mcp::DEFAULT_CONTINUATION_MS,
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

/// One MCP server: [`reins_mcp::ServerConfig`] and its scope. A server has exactly one of
/// `command` (a process the runtime starts, speaking stdio) and `url` (a Streamable HTTP
/// endpoint).
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct McpServerSetting {
    /// The argument vector. Never run through a shell; the first item is looked up on the
    /// runtime's `PATH` when it holds no path separator. Empty with `url`.
    #[serde(default)]
    pub command: Vec<String>,
    /// The MCP endpoint of a server reached over Streamable HTTP: an absolute `https` URL, or
    /// `http` to a loopback host; no user information, no fragment, at most 2048 bytes. Not with
    /// `command` or `env`.
    #[serde(default)]
    pub url: Option<String>,
    /// Where the bearer token of a `url` server is: `{"file": PATH}` or `{"env": NAME}`, read
    /// when the runtime starts. Never from the wire or a run configuration; the variable must
    /// not also be allowed to leave the process (`workers.allow_env_from`,
    /// `models.allow_key_env`, a `key_env` of `models.allow_endpoints`, the `env` of an MCP or
    /// language server).
    #[serde(default)]
    pub token: Option<reins_mcp::TokenSource>,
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
    /// Who shares a process of the server: `runtime` (the default) or `run`. With `url`, `run`
    /// keeps one link per run (for the session state of a legacy server).
    #[serde(default)]
    pub scope: McpScope,
    /// Declare form and URL elicitation to the server (modern servers only): a tool may then ask
    /// the run's host for input through the companion tool `mcp.<server>`. Off by default.
    #[serde(default)]
    pub elicitation: bool,
    /// Declare sampling to the server (modern servers only): `{"role": ROLE, "max_tokens": N}`
    /// (`max_tokens` 1 ..= 1000000, default 4096). The run's controller answers with a `model`
    /// action on the role and the companion tool `mcp.<server>`. Absent: not declared.
    #[serde(default)]
    pub sampling: Option<reins_mcp::SamplingConfig>,
    /// Declare roots and answer roots requests with the root of the call's workspace as a
    /// `file://` URI. Off by default: it discloses an absolute local path to the server.
    #[serde(default)]
    pub roots: bool,
    /// How many rounds of input requests the adapter answers by itself within one call,
    /// 1 ..= 64; absent: 8.
    #[serde(default)]
    pub input_rounds: Option<u32>,
}

impl McpServerSetting {
    /// The server's configuration for `reins-mcp`.
    pub fn config(&self) -> ServerConfig {
        ServerConfig {
            command: self.command.clone(),
            url: self.url.clone(),
            token: self.token.clone(),
            env: self.env.clone(),
            effects: self.effects.clone(),
            idempotent: self.idempotent,
            tools: self.tools.clone(),
            elicitation: self.elicitation,
            sampling: self.sampling.clone(),
            roots: self.roots,
            input_rounds: self.input_rounds,
        }
    }

    /// The variable the token is read from, if any.
    pub fn token_variable(&self) -> Option<&str> {
        match &self.token {
            Some(reins_mcp::TokenSource::Env(name)) => Some(name),
            _ => None,
        }
    }
}

/// The bounds of the Streamable HTTP transport of MCP servers (`mcp.http`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct McpHttpSettings {
    /// The largest JSON body, or SSE event, of a response, in bytes, 1024 ..= 268435456
    /// (default 16777216); a larger one fails the call with `data.reason`
    /// `response_too_large`.
    #[serde(default = "default_mcp_http_max_response_bytes")]
    pub max_response_bytes: usize,
    /// How many notifications of one response stream are handled, 0 ..= 1000000 (default
    /// 10000); the rest are dropped and counted in one diagnostic.
    #[serde(default = "default_mcp_http_max_notifications")]
    pub max_notifications: usize,
    /// How many requests to one server are in flight at once, 1 ..= 256 (default 16).
    #[serde(default = "default_mcp_http_max_concurrent")]
    pub max_concurrent: usize,
    /// How long connecting to a server may take, in milliseconds, 100 ..= 120000 (default
    /// 10000).
    #[serde(default = "default_mcp_http_connect_ms")]
    pub connect_ms: u64,
}

impl Default for McpHttpSettings {
    fn default() -> Self {
        Self {
            max_response_bytes: reins_mcp::DEFAULT_HTTP_MAX_RESPONSE_BYTES,
            max_notifications: reins_mcp::DEFAULT_HTTP_MAX_NOTIFICATIONS,
            max_concurrent: reins_mcp::DEFAULT_HTTP_MAX_CONCURRENT,
            connect_ms: reins_mcp::DEFAULT_HTTP_CONNECT_MS,
        }
    }
}

impl McpHttpSettings {
    /// The options of `reins-mcp`.
    pub fn options(&self) -> reins_mcp::HttpOptions {
        reins_mcp::HttpOptions {
            max_response_bytes: self.max_response_bytes,
            max_notifications: self.max_notifications,
            max_concurrent: self.max_concurrent,
            connect_ms: self.connect_ms,
        }
    }

    fn check(&self) -> Result<(), String> {
        within(
            "mcp.http.max_response_bytes",
            self.max_response_bytes,
            &reins_mcp::HTTP_MAX_RESPONSE_BYTES,
        )?;
        within(
            "mcp.http.max_notifications",
            self.max_notifications,
            &reins_mcp::HTTP_MAX_NOTIFICATIONS,
        )?;
        within(
            "mcp.http.max_concurrent",
            self.max_concurrent,
            &reins_mcp::HTTP_MAX_CONCURRENT,
        )?;
        within(
            "mcp.http.connect_ms",
            self.connect_ms,
            &reins_mcp::HTTP_CONNECT_MS,
        )
    }
}

fn default_mcp_http_max_response_bytes() -> usize {
    reins_mcp::DEFAULT_HTTP_MAX_RESPONSE_BYTES
}

fn default_mcp_http_max_notifications() -> usize {
    reins_mcp::DEFAULT_HTTP_MAX_NOTIFICATIONS
}

fn default_mcp_http_max_concurrent() -> usize {
    reins_mcp::DEFAULT_HTTP_MAX_CONCURRENT
}

fn default_mcp_http_connect_ms() -> u64 {
    reins_mcp::DEFAULT_HTTP_CONNECT_MS
}

fn default_mcp_continuations() -> usize {
    reins_mcp::DEFAULT_CONTINUATIONS
}

fn default_mcp_continuation_ms() -> u64 {
    reins_mcp::DEFAULT_CONTINUATION_MS
}

/// `value` is within `bounds`; otherwise an error naming the setting `path`.
fn within<T: PartialOrd + fmt::Display>(
    path: &str,
    value: T,
    bounds: &std::ops::RangeInclusive<T>,
) -> Result<(), String> {
    if bounds.contains(&value) {
        Ok(())
    } else {
        Err(format!(
            "{path} is {value}; it is from {} to {}",
            bounds.start(),
            bounds.end()
        ))
    }
}

/// The message of an error in `lsp`: where it is, `lsp.servers.go.command.0`, and what is wrong.
pub(crate) fn lsp_error(error: &reins_lsp::ConfigError) -> String {
    format!("lsp{}: {error}", error.path.replace('/', "."))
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
    /// Compact the SQLite store file at `path` and print its size before and after
    /// (`--compact` with `--store sqlite:PATH`): it is converted to incremental auto-vacuum, so
    /// that `retention.reclaim_pages` can shrink it, and rewritten without free pages. Refused
    /// while a runtime uses the file.
    Compact {
        /// The store file.
        path: PathBuf,
        /// The SQLite settings it is opened with.
        sqlite: SqliteSettings,
    },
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
    /// `--compact` asks for [`Invocation::Compact`] of the SQLite store instead of serving; it
    /// cannot be combined with `--http`, `--stdio` or `--recover`.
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
                    | "--isolation-claims"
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
                | "--isolation-claims"
                | "--stdio"
                | "--recover"
                | "--compact"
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
        let compact = flags.iter().any(|(flag, _)| flag == "--compact");
        if compact {
            if let Some((flag, _)) = flags
                .iter()
                .find(|(flag, _)| matches!(flag.as_str(), "--http" | "--stdio" | "--recover"))
            {
                return Err(format!(
                    "--compact cannot be combined with {flag}: it compacts the store and exits"
                ));
            }
        }
        for (flag, value) in flags {
            let value = value.unwrap_or_default();
            match flag.as_str() {
                "--compact" => {}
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
                "--isolation-claims" => settings.isolation.peer_claims = value.parse()?,
                "--recover" => settings.recover = true,
                "--log" => settings.log = true,
                _ => unreachable!("only known flags are collected"),
            }
        }
        settings.check()?;
        if compact {
            return match settings.store {
                StoreSetting::Sqlite(path) => Ok(Invocation::Compact {
                    path,
                    sqlite: settings.sqlite,
                }),
                StoreSetting::Memory => {
                    Err("--compact needs an SQLite store: --store sqlite:PATH".to_owned())
                }
            };
        }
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
            // `{"from": NAME}` of a run configuration takes no other names.
            if name.parse::<EnvName>().is_err() {
                return Err(format!(
                    "workers.allow_env_from: {name:?} is not the name of an environment variable that a worker can be given"
                ));
            }
        }
        if self.lease_ms == Some(0) {
            return Err("lease_ms must be positive".to_owned());
        }
        if self.workers.hello_ms == 0 || self.workers.stop_ms == 0 {
            return Err("workers.hello_ms and workers.stop_ms must be positive".to_owned());
        }
        self.results.check()?;
        self.retention.check()?;
        self.children.check()?;
        self.controllers.check()?;
        self.host.check()?;
        self.observers.check()?;
        self.context.check()?;
        self.artifacts.check()?;
        self.media.check()?;
        // One decide request may carry both a `join` value and `run_info`: together they stay
        // under 14 MiB, so that the request stays under the 16 MiB line (revision 1.4).
        let together = self.controllers.run_info_bytes + self.children.join_bytes;
        if together > EngineBuilder::RUN_INFO_AND_JOIN_BYTES {
            return Err(format!(
                "controllers.run_info_bytes ({}) and children.join_bytes ({}) are {together} \
                 together; together they are at most {}",
                self.controllers.run_info_bytes,
                self.children.join_bytes,
                EngineBuilder::RUN_INFO_AND_JOIN_BYTES
            ));
        }
        self.workers
            .limits
            .limits_for("workers", Platform::current())?;
        self.tools.limits.limits_for("tools", Platform::current())?;
        for (index, rule) in self.tools.exec.iter().enumerate() {
            if rule.argv.first().is_none_or(String::is_empty) {
                return Err(format!(
                    "tools.exec.{index}.argv: names no program, so the entry allows nothing"
                ));
            }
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
        mcp.http.check()?;
        within(
            "mcp.continuations",
            mcp.continuations,
            &reins_mcp::CONTINUATIONS,
        )?;
        within(
            "mcp.continuation_ms",
            mcp.continuation_ms,
            &reins_mcp::CONTINUATION_MS,
        )?;
        for (name, server) in &mcp.servers {
            server.config().check(name).map_err(|error| {
                format!(
                    "mcp.servers.{name}{}: {error}",
                    error.path.replace('/', ".")
                )
            })?;
        }
        self.lsp.check().map_err(|error| lsp_error(&error))?;
        // The variables other settings allow to leave the process, to workers, model endpoints
        // or server processes. A token variable must not be one of them, or a run configuration
        // could have the token sent elsewhere, and a language server runs code of the project.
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
        let copied = mcp.servers.values().map(|server| &server.env);
        let copied = copied.chain(self.lsp.servers.values().map(|server| &server.env));
        leaving.extend(
            copied
                .flat_map(BTreeMap::values)
                .filter_map(|value| match value {
                    EnvValue::FromEnvironment(name) => Some(name.as_str()),
                    EnvValue::Literal(_) => None,
                }),
        );
        for (name, server) in &mcp.servers {
            let Some(variable) = server.token_variable() else {
                continue;
            };
            if !crate::allow::is_variable_name(variable) {
                return Err(format!(
                    "mcp.servers.{name}.token: {variable:?} is not the name of an environment variable"
                ));
            }
            if leaving.contains(variable) {
                return Err(format!(
                    "mcp.servers.{name}.token: the variable {variable} is also allowed to leave \
                     the process (workers.allow_env_from, models or the env of an MCP or \
                     language server); a token variable must not be"
                ));
            }
        }
        if let Some(http) = &self.http {
            // A principal's token must not be sent to an MCP server either.
            let mut leaving = leaving;
            leaving.extend(
                mcp.servers
                    .values()
                    .filter_map(McpServerSetting::token_variable),
            );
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

    /// A rule that can never match would silently allow nothing: the message names the member.
    #[test]
    fn rules_that_can_never_match_are_refused() {
        let origins = |origin: &str| {
            serde_json::json!({"http": {
                "principals": {"ops": {"tokens": [{"file": "/x"}], "host": true}},
                "cors": {"origins": ["https://console.example", origin]}
            }})
            .to_string()
        };
        for (text, member) in [
            (
                r#"{"tools": {"exec": [{"argv": []}]}}"#.to_owned(),
                "tools.exec.0.argv: ",
            ),
            (
                r#"{"tools": {"exec": [{"argv": ["make"]}, {"argv": [], "extra_args": true}]}}"#
                    .to_owned(),
                "tools.exec.1.argv: ",
            ),
            (
                r#"{"tools": {"exec": [{"argv": ["", "test"]}]}}"#.to_owned(),
                "tools.exec.0.argv: ",
            ),
            // `{"from": NAME}` of a run configuration cannot say these.
            (
                r#"{"workers": {"allow_env_from": ["GOCACHE", "$HOME"]}}"#.to_owned(),
                r#"workers.allow_env_from: "$HOME" "#,
            ),
            // A browser sends its origin in lower case, without the default port or a path.
            (
                origins("https://Console.example"),
                r#"http.cors.origins: "https://Console.example" never matches; a browser sends "https://console.example""#,
            ),
            (
                origins("https://console.example:443"),
                r#"http.cors.origins: "https://console.example:443" "#,
            ),
            (
                origins("https://console.example/app"),
                r#"http.cors.origins: "https://console.example/app" "#,
            ),
            (origins("https://"), r#"http.cors.origins: "https://" "#),
        ] {
            let error = Settings::from_json(&text).expect_err(&text);
            assert!(error.starts_with(member), "{text}: {error}");
        }
        for text in [
            r#"{"tools": {"exec": []}, "workers": {"allow_env_from": ["_x1", "GOCACHE"]}}"#
                .to_owned(),
            origins("http://localhost:3000"),
            origins("http://[::1]:8080"),
        ] {
            Settings::from_json(&text).unwrap_or_else(|error| panic!("{text}: {error}"));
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

    /// `children.*`: defaults are the engine's, every member is bounded and refused out of
    /// bounds naming its path.
    #[test]
    fn children_settings_are_validated() {
        let children = |value: serde_json::Value| {
            Settings::from_json(&serde_json::json!({"children": value}).to_string())
                .map(|settings| settings.children)
        };
        let default = children(serde_json::json!({})).unwrap();
        assert_eq!(default, ChildrenSettings::default());
        assert_eq!(Settings::default().children, default);
        assert_eq!(default.engine(), ChildSettings::default());
        assert!(default.enabled);
        let off = children(serde_json::json!({"enabled": false})).unwrap();
        assert!(!off.engine().enabled);
        let set = children(serde_json::json!({
            "per_spawn": 64, "per_run": 1, "depth": 8, "concurrency": 1,
            "engine_active": 1024, "output_bytes": 1024, "join_bytes": 65536
        }))
        .unwrap();
        let engine = set.engine();
        assert_eq!(
            (
                engine.per_spawn,
                engine.per_run,
                engine.depth,
                engine.concurrency
            ),
            (64, 1, 8, 1)
        );
        assert_eq!(
            (engine.engine_active, engine.output_bytes, engine.join_bytes),
            (1024, 1024, 65536)
        );
        for (member, value) in [
            ("per_spawn", 0),
            ("per_spawn", 65),
            ("per_run", 257),
            ("depth", 0),
            ("depth", 9),
            ("concurrency", 65),
            ("engine_active", 1025),
            ("output_bytes", 1023),
            ("join_bytes", 12_582_913),
        ] {
            let error = children(serde_json::json!({ member: value })).unwrap_err();
            assert!(
                error.starts_with(&format!("children.{member} is {value}; it is from ")),
                "{member} = {value}: {error}"
            );
        }
        assert!(children(serde_json::json!({"spawns": 1}))
            .unwrap_err()
            .contains("unknown field"));
    }

    /// `controllers.run_info_bytes` (revision 1.4): default, bounds, and the rule that it and
    /// `children.join_bytes` are at most 14 MiB together, whose error names both paths.
    #[test]
    fn run_info_bytes_are_validated_with_join_bytes() {
        let settings = |value: serde_json::Value| Settings::from_json(&value.to_string());
        let default = settings(serde_json::json!({})).unwrap();
        assert_eq!(default.controllers.run_info_bytes, 2_097_152);
        assert_eq!(Settings::default().controllers, default.controllers);
        let set = settings(serde_json::json!({"controllers": {"run_info_bytes": 65536}})).unwrap();
        assert_eq!(set.controllers.run_info_bytes, 65536);
        for value in [65535_u64, 8_388_609] {
            let error = settings(serde_json::json!({"controllers": {"run_info_bytes": value}}))
                .unwrap_err();
            assert!(
                error.starts_with(&format!(
                    "controllers.run_info_bytes is {value}; it is from 65536 to 8388608"
                )),
                "{error}"
            );
        }
        // 14 MiB together is accepted; one byte more is refused, naming both paths.
        settings(serde_json::json!({
            "controllers": {"run_info_bytes": 2_097_152},
            "children": {"join_bytes": 12_582_912}
        }))
        .unwrap();
        settings(serde_json::json!({
            "controllers": {"run_info_bytes": 6_291_456},
            "children": {"join_bytes": 8_388_608}
        }))
        .unwrap();
        let error = settings(serde_json::json!({
            "controllers": {"run_info_bytes": 6_291_457},
        }))
        .unwrap_err();
        assert!(
            error.contains("controllers.run_info_bytes")
                && error.contains("children.join_bytes")
                && error.contains("14680064"),
            "{error}"
        );
        let error = settings(serde_json::json!({
            "controllers": {"run_info_bytes": 8_388_608},
            "children": {"join_bytes": 6_291_457}
        }))
        .unwrap_err();
        assert!(error.contains("children.join_bytes"), "{error}");
        assert!(
            settings(serde_json::json!({"controllers": {"run_info": 1}}))
                .unwrap_err()
                .contains("unknown field")
        );
    }

    /// `host.max_*` (protocol section 8.15, revision 1.4): defaults and bounds.
    #[test]
    fn host_settings_are_validated() {
        let host = |value: serde_json::Value| {
            Settings::from_json(&serde_json::json!({"host": value}).to_string())
                .map(|settings| settings.host)
        };
        let default = host(serde_json::json!({})).unwrap();
        assert_eq!(default, HostSettings::default());
        assert_eq!(
            (
                default.max_controllers,
                default.max_tools,
                default.max_models,
                default.max_policies,
                default.max_context_builders,
                default.max_observers
            ),
            (256, 1024, 256, 64, 64, 16)
        );
        let set = host(serde_json::json!({
            "max_controllers": 1, "max_tools": 8192, "max_models": 4096,
            "max_policies": 1024, "max_context_builders": 1, "max_observers": 256
        }))
        .unwrap();
        assert_eq!((set.max_controllers, set.max_tools), (1, 8192));
        for (member, value) in [
            ("max_controllers", 0),
            ("max_controllers", 4097),
            ("max_tools", 8193),
            ("max_models", 4097),
            ("max_policies", 1025),
            ("max_context_builders", 0),
            ("max_observers", 257),
        ] {
            let error = host(serde_json::json!({ member: value })).unwrap_err();
            assert!(
                error.starts_with(&format!("host.{member} is {value}; it is from ")),
                "{member} = {value}: {error}"
            );
        }
        assert!(host(serde_json::json!({"max_workers": 1}))
            .unwrap_err()
            .contains("unknown field"));
    }

    /// `observers.*`, `context.items`, `artifacts.*` and `media.*` (revision 1.4): defaults,
    /// both ends of every range accepted, one past each end refused naming the path, and the
    /// engine's limits built from them.
    #[test]
    fn extension_bounds_settings_are_validated() {
        let settings = |value: serde_json::Value| Settings::from_json(&value.to_string());
        let default = settings(serde_json::json!({})).unwrap();
        assert_eq!(default.observers, ObserverSettings::default());
        assert_eq!(
            (
                default.observers.queue_events,
                default.observers.queue_bytes,
                default.observers.batch_events,
                default.observers.batch_bytes,
                default.observers.deadline_ms,
                default.observers.flush_ms
            ),
            (1024, 4_194_304, 256, 1_048_576, 10_000, 5_000)
        );
        assert_eq!(default.context.items(), 4096);
        assert_eq!(default.artifacts.limits(), ArtifactLimits::default());
        assert_eq!(default.media.limits(), MediaLimits::default());
        let cases: [(&str, &str, u64, u64); 14] = [
            ("observers", "queue_events", 16, 65_536),
            ("observers", "queue_bytes", 65_536, 67_108_864),
            ("observers", "batch_events", 1, 4096),
            ("observers", "batch_bytes", 4096, 8_388_608),
            ("observers", "deadline_ms", 100, 300_000),
            ("observers", "flush_ms", 0, 60_000),
            ("context", "items", 1, 65_536),
            ("artifacts", "put_bytes", 4096, 8_388_608),
            ("artifacts", "call_puts", 1, 1024),
            ("artifacts", "call_bytes", 1_048_576, 268_435_456),
            ("artifacts", "call_reads", 1, 65_536),
            ("artifacts", "run_bytes", 1_048_576, 4_294_967_296),
            ("media", "item_bytes", 1024, 8_388_608),
            ("media", "call_bytes", 1024, 10_485_760),
        ];
        for (section, member, low, high) in cases {
            for value in [low, high] {
                settings(serde_json::json!({ section: { member: value } }))
                    .unwrap_or_else(|error| panic!("{section}.{member} = {value}: {error}"));
            }
            let mut outside = vec![high + 1];
            if low > 0 {
                outside.push(low - 1);
            }
            for value in outside {
                let error =
                    settings(serde_json::json!({ section: { member: value } })).unwrap_err();
                assert!(
                    error.starts_with(&format!(
                        "{section}.{member} is {value}; it is from {low} to {high}"
                    )),
                    "{section}.{member} = {value}: {error}"
                );
            }
        }
        let set = settings(serde_json::json!({
            "context": {"items": 7},
            "artifacts": {"put_bytes": 5000, "call_puts": 2, "call_bytes": 2_000_000,
                          "call_reads": 3, "run_bytes": 3_000_000},
            "media": {"item_bytes": 2048, "call_bytes": 4096}
        }))
        .unwrap();
        assert_eq!(set.context.items(), 7);
        let limits = set.artifacts.limits();
        assert_eq!(
            (
                limits.put_bytes,
                limits.call_puts,
                limits.call_bytes,
                limits.call_reads,
                limits.run_bytes
            ),
            (5000, 2, 2_000_000, 3, 3_000_000)
        );
        let media = set.media.limits();
        assert_eq!((media.item_bytes, media.call_bytes), (2048, 4096));
        for section in ["observers", "context", "artifacts", "media"] {
            assert!(
                settings(serde_json::json!({ section: {"unknown": 1} }))
                    .unwrap_err()
                    .contains("unknown field"),
                "{section}"
            );
        }
    }

    /// `isolation.peer_claims` and `--isolation-claims`.
    #[test]
    fn isolation_claims_are_parsed() {
        assert_eq!(
            Settings::default().isolation.peer_claims,
            PeerClaims::Accept
        );
        let settings = Settings::from_json(r#"{"isolation": {"peer_claims": "refuse"}}"#).unwrap();
        assert_eq!(settings.isolation.peer_claims, PeerClaims::Refuse);
        assert!(Settings::from_json(r#"{"isolation": {"peer_claims": "maybe"}}"#).is_err());
        assert_eq!(
            serve(&["--isolation-claims", "refuse"])
                .isolation
                .peer_claims,
            PeerClaims::Refuse
        );
        assert_eq!(
            serve(&["--isolation-claims", "accept"])
                .isolation
                .peer_claims,
            PeerClaims::Accept
        );
        let error = Settings::from_args(["--isolation-claims", "never"]).unwrap_err();
        assert!(
            error.contains("--isolation-claims is accept or refuse"),
            "{error}"
        );
        assert!(Settings::from_args(["--isolation-claims"]).is_err());
    }

    /// `workers.limits` and `tools.limits`: bounded members, refused on a platform that cannot
    /// enforce them, naming the member.
    #[test]
    fn limits_are_refused_where_they_cannot_be_enforced() {
        let limits = LimitsSetting {
            memory_mb: Some(512),
            cpu_seconds: Some(60),
            open_files: Some(256),
            file_size_mb: Some(64),
        };
        let linux = limits.limits_for("workers", Platform::Linux).unwrap();
        assert_eq!(linux.memory_mb, Some(512));
        assert_eq!(linux.file_size_mb, Some(64));
        assert_eq!(
            limits.limits_for("tools", Platform::MacOs).unwrap_err(),
            "tools.limits.memory_mb: macOS cannot enforce this limit; remove it from the settings"
        );
        let macos = LimitsSetting {
            memory_mb: None,
            ..limits
        };
        assert!(macos.limits_for("tools", Platform::MacOs).is_ok());
        // Windows enforces none of them (the job object of the reins-sys crate sets no limit).
        for member in Limits::MEMBERS {
            let mut one = LimitsSetting::default();
            match member {
                "memory_mb" => one.memory_mb = Some(64),
                "cpu_seconds" => one.cpu_seconds = Some(64),
                "open_files" => one.open_files = Some(64),
                _ => one.file_size_mb = Some(64),
            }
            let error = one.limits_for("workers", Platform::Windows).unwrap_err();
            assert!(
                error.starts_with(&format!("workers.limits.{member}: Windows cannot enforce")),
                "{error}"
            );
        }
        assert!(LimitsSetting::default()
            .limits_for("workers", Platform::Windows)
            .unwrap()
            .is_empty());
        let error = LimitsSetting {
            open_files: Some(8),
            ..LimitsSetting::default()
        }
        .limits_for("tools", Platform::Linux)
        .unwrap_err();
        assert!(
            error.starts_with("tools.limits.open_files: 8 is not within"),
            "{error}"
        );
        // In a settings file, on this platform.
        let file = Settings::from_json(r#"{"workers": {"limits": {"open_files": 8}}}"#);
        assert!(file.unwrap_err().starts_with("workers.limits.open_files: "));
        assert!(
            Settings::from_json(r#"{"tools": {"limits": {"stack_mb": 8}}}"#)
                .unwrap_err()
                .contains("unknown field")
        );
        if Platform::current() == Platform::Linux {
            let settings =
                Settings::from_json(r#"{"tools": {"limits": {"cpu_seconds": 30}}}"#).unwrap();
            assert_eq!(settings.tools.limits.limits().cpu_seconds, Some(30));
        }
    }

    /// `mcp.http.*`, `mcp.continuations` and `mcp.continuation_ms`: defaults from reins-mcp,
    /// refused out of bounds naming the path.
    #[test]
    fn mcp_bounds_are_validated() {
        let mcp = |value: serde_json::Value| {
            Settings::from_json(&serde_json::json!({"mcp": value}).to_string())
                .map(|settings| settings.mcp)
        };
        let default = mcp(serde_json::json!({})).unwrap();
        assert_eq!(default.http.max_response_bytes, 16_777_216);
        assert_eq!(default.http.max_notifications, 10_000);
        assert_eq!(default.http.max_concurrent, 16);
        assert_eq!(default.http.connect_ms, 10_000);
        assert_eq!(default.continuations, 1024);
        assert_eq!(default.continuation_ms, 86_400_000);
        let options = default.http.options();
        assert_eq!(options.max_concurrent, 16);
        let edges = mcp(serde_json::json!({
            "http": {"max_response_bytes": 1024, "max_notifications": 0, "max_concurrent": 256, "connect_ms": 120_000},
            "continuations": 65_536,
            "continuation_ms": 1000
        }))
        .unwrap();
        assert_eq!(edges.http.options().max_notifications, 0);
        for (value, path) in [
            (
                serde_json::json!({"http": {"max_response_bytes": 1023}}),
                "mcp.http.max_response_bytes",
            ),
            (
                serde_json::json!({"http": {"max_response_bytes": 268_435_457}}),
                "mcp.http.max_response_bytes",
            ),
            (
                serde_json::json!({"http": {"max_notifications": 1_000_001}}),
                "mcp.http.max_notifications",
            ),
            (
                serde_json::json!({"http": {"max_concurrent": 0}}),
                "mcp.http.max_concurrent",
            ),
            (
                serde_json::json!({"http": {"max_concurrent": 257}}),
                "mcp.http.max_concurrent",
            ),
            (
                serde_json::json!({"http": {"connect_ms": 99}}),
                "mcp.http.connect_ms",
            ),
            (
                serde_json::json!({"http": {"connect_ms": 120_001}}),
                "mcp.http.connect_ms",
            ),
            (serde_json::json!({"continuations": 0}), "mcp.continuations"),
            (
                serde_json::json!({"continuations": 65_537}),
                "mcp.continuations",
            ),
            (
                serde_json::json!({"continuation_ms": 999}),
                "mcp.continuation_ms",
            ),
            (
                serde_json::json!({"continuation_ms": 604_800_001}),
                "mcp.continuation_ms",
            ),
        ] {
            let error = mcp(value.clone()).unwrap_err();
            assert!(
                error.starts_with(&format!("{path} is ")),
                "{value}: {error}"
            );
        }
    }

    /// An MCP server at a url: the token and input settings reach its configuration; what does
    /// not go together is refused, naming the server and member.
    #[test]
    fn mcp_http_settings_are_validated() {
        let settings = Settings::from_json(
            r#"{"mcp": {"servers": {
                "remote": {"url": "https://mcp.example.test/mcp", "token": {"env": "MCP_REMOTE_TOKEN"},
                           "elicitation": true, "sampling": {"role": "fast", "max_tokens": 512},
                           "roots": true, "input_rounds": 3},
                "local": {"url": "http://127.0.0.1:9/mcp", "token": {"file": "/run/mcp.token"}},
                "plain": {"command": ["/opt/mcp"]}
            }}}"#,
        )
        .unwrap();
        let remote = &settings.mcp.servers["remote"];
        assert_eq!(remote.token_variable(), Some("MCP_REMOTE_TOKEN"));
        let config = remote.config();
        assert_eq!(config.url.as_deref(), Some("https://mcp.example.test/mcp"));
        assert!(config.elicitation && config.roots && config.has_companion());
        assert_eq!(config.sampling.as_ref().map(|s| s.max_tokens), Some(512));
        assert_eq!(config.input_rounds, Some(3));
        assert_eq!(settings.mcp.servers["local"].token_variable(), None);
        let plain = settings.mcp.servers["plain"].config();
        assert!(!plain.elicitation && !plain.roots && plain.sampling.is_none());
        assert!(!plain.has_companion());

        let refused = |servers: serde_json::Value, wanted: &str| {
            let error =
                Settings::from_json(&serde_json::json!({"mcp": {"servers": servers}}).to_string())
                    .expect_err(wanted);
            assert!(error.contains(wanted), "{error}");
        };
        refused(
            serde_json::json!({"s": {"command": ["/opt/mcp"], "url": "https://h.test/mcp"}}),
            "mcp.servers.s.url: ",
        );
        refused(
            serde_json::json!({"s": {"url": "http://h.example.test/mcp"}}),
            "mcp.servers.s.url: ",
        );
        refused(
            serde_json::json!({"s": {"url": "https://user:secret@h.test/mcp"}}),
            "mcp.servers.s.url: ",
        );
        refused(
            serde_json::json!({"s": {"url": "https://h.test/mcp", "env": {"A": "1"}}}),
            "mcp.servers.s.env: ",
        );
        refused(
            serde_json::json!({"s": {"command": ["/opt/mcp"], "token": {"env": "T"}}}),
            "mcp.servers.s.token: ",
        );
        refused(
            serde_json::json!({"s": {"command": ["/opt/mcp"], "input_rounds": 0}}),
            "mcp.servers.s.input_rounds: ",
        );
        refused(
            serde_json::json!({"s": {"url": "https://h.test/mcp", "token": {"env": "A=B"}}}),
            "mcp.servers.s.token: ",
        );
        // A token variable that is also allowed to leave the process, either way round.
        let both = |extra: serde_json::Value| {
            let mut settings = serde_json::json!({"mcp": {"servers": {
                "s": {"url": "https://h.test/mcp", "token": {"env": "MCP_TOKEN"}}
            }}});
            for (key, value) in extra.as_object().cloned().unwrap_or_default() {
                if key == "mcp" {
                    for (name, server) in value["servers"].as_object().cloned().unwrap() {
                        settings["mcp"]["servers"][name] = server;
                    }
                } else {
                    settings[key] = value;
                }
            }
            Settings::from_json(&settings.to_string())
        };
        assert!(both(serde_json::json!({})).is_ok());
        for extra in [
            serde_json::json!({"workers": {"allow_env_from": ["MCP_TOKEN"]}}),
            serde_json::json!({"models": {"allow_key_env": ["MCP_TOKEN"]}}),
            serde_json::json!({"mcp": {"servers": {"other": {"command": ["/opt/mcp"], "env": {"X": {"from": "MCP_TOKEN"}}}}}}),
        ] {
            let error = both(extra.clone()).expect_err("the token variable leaves");
            assert!(
                error.starts_with("mcp.servers.s.token: the variable MCP_TOKEN is also allowed"),
                "{extra}: {error}"
            );
        }
    }

    /// `lsp` is checked by `reins-lsp`; the message says where the mistake is in the settings.
    #[test]
    fn language_servers_are_checked_naming_the_setting() {
        let settings = |lsp: serde_json::Value| {
            Settings::from_json(&serde_json::json!({ "lsp": lsp }).to_string())
        };
        let good = serde_json::json!({"servers": {
            "go": {"preset": "gopls", "env": {"GOFLAGS": "-tags=x", "GOPATH": {"from": "GOPATH"}}},
            "zig": {"command": ["zls"], "files": {"zig": "zig"}},
        }, "wait_ms": 1});
        assert_eq!(settings(good).unwrap().lsp.wait_ms, 1);
        for (lsp, start) in [
            (serde_json::json!({"wait_ms": 0}), "lsp.wait_ms: "),
            (serde_json::json!({"max_running": 65}), "lsp.max_running: "),
            (
                serde_json::json!({"servers": {"zig": {"files": {"zig": "zig"}}}}),
                "lsp.servers.zig.command: ",
            ),
            (
                serde_json::json!({"servers": {"go": {"preset": "gopls", "command": [""]}}}),
                "lsp.servers.go.command.0: ",
            ),
            (
                serde_json::json!({"servers": {"go": {"preset": "gopls", "env": {"API_KEY": "x"}}}}),
                "lsp.servers.go.env.API_KEY: ",
            ),
            (
                serde_json::json!({"servers": {"a": {"preset": "gopls"}, "b": {"preset": "gopls"}}}),
                "lsp.servers.b.files: ",
            ),
            (
                serde_json::json!({"servers": {"go": {"preset": "go"}}}),
                "bad settings: ",
            ),
            (serde_json::json!({"timeout": 1}), "bad settings: "),
        ] {
            let error = settings(lsp.clone()).expect_err(&lsp.to_string());
            assert!(error.starts_with(start), "{lsp}: {error}");
        }
        // A language server runs code of the project: no token variable may be copied to one.
        let copies = serde_json::json!({"servers": {
            "go": {"preset": "gopls", "env": {"X": {"from": "SHARED"}}}
        }});
        let token = serde_json::json!([{"env": "SHARED"}]);
        let mut both = serde_json::json!({
            "lsp": copies,
            "mcp": {"servers": {"s": {"url": "https://h.test/mcp", "token": token[0]}}},
        });
        let error = Settings::from_json(&both.to_string()).unwrap_err();
        assert!(error.starts_with("mcp.servers.s.token: "), "{error}");
        both["mcp"] = serde_json::json!({});
        both["http"] = serde_json::json!({"principals": {"ops": {"tokens": token}}});
        let error = Settings::from_json(&both.to_string()).unwrap_err();
        assert!(error.starts_with("http.principals.ops.tokens: "), "{error}");
        both["lsp"] = serde_json::json!({});
        Settings::from_json(&both.to_string()).unwrap();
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

    /// `runs` and `remote_workers` of a principal (revision 1.4): defaults, values, and the
    /// bound of 1024 distinct worker names.
    #[test]
    fn principal_scopes_are_validated() {
        let dir = tempfile::tempdir().unwrap();
        let load = |principal: serde_json::Value| {
            let mut ops = serde_json::json!({"tokens": [{"file": dir.path().join("ops.token")}], "host": true});
            for (key, value) in principal.as_object().cloned().unwrap_or_default() {
                ops[key] = value;
            }
            let file = http_file(dir.path(), serde_json::json!({"principals": {"ops": ops}}));
            Settings::from_args(["--settings", file.to_str().unwrap()])
        };
        let principal = |principal: serde_json::Value| match load(principal).unwrap() {
            Invocation::Serve(settings) => settings.http.unwrap().principals["ops"].clone(),
            other => panic!("expected settings, got {other:?}"),
        };
        let default = principal(serde_json::json!({}));
        assert_eq!(default.runs, RunScope::All);
        assert_eq!(default.remote_workers, None);
        let own = principal(serde_json::json!({"runs": "own", "remote_workers": ["ci-runner"]}));
        assert_eq!(own.runs, RunScope::Own);
        assert_eq!(own.remote_workers, Some(vec!["ci-runner".to_owned()]));
        assert_eq!(
            principal(serde_json::json!({"runs": "all"})).runs,
            RunScope::All
        );
        assert!(principal(serde_json::json!({"remote_workers": []}))
            .remote_workers
            .is_some_and(|names| names.is_empty()));
        let most: Vec<String> = (0..MAX_PRINCIPAL_REMOTE_WORKERS)
            .map(|index| format!("w{index}"))
            .collect();
        principal(serde_json::json!({"remote_workers": most}));
        let refused = |value: serde_json::Value| {
            let error = load(value.clone()).expect_err(&format!("{value} is refused"));
            assert!(!error.is_empty());
            error
        };
        let error = refused(serde_json::json!({"runs": "mine"}));
        assert!(error.contains("`all` or `own`"), "{error}");
        refused(serde_json::json!({"runs": true}));
        let too_many: Vec<String> = (0..=MAX_PRINCIPAL_REMOTE_WORKERS)
            .map(|index| format!("w{index}"))
            .collect();
        let error = refused(serde_json::json!({"remote_workers": too_many}));
        assert!(
            error.contains("ops.remote_workers") && error.contains("1024"),
            "{error}"
        );
        let error = refused(serde_json::json!({"remote_workers": ["w", "w"]}));
        assert!(error.contains("twice"), "{error}");
        let error = refused(serde_json::json!({"remote_workers": ["a b"]}));
        assert!(error.contains("not a worker name"), "{error}");
    }

    /// `retention.*` (protocol section 10.3, revision 1.4): defaults, bounds naming the setting,
    /// and runs never removed before their workspaces.
    #[test]
    fn retention_settings_are_validated() {
        let retention = |value: serde_json::Value| {
            Settings::from_json(&serde_json::json!({"retention": value}).to_string())
                .map(|settings| settings.retention)
        };
        let default = retention(serde_json::json!({})).unwrap();
        assert_eq!(default, RetentionSettings::default());
        assert!(!default.enabled());
        assert_eq!(default.sweep_interval_ms, 60_000);
        assert_eq!(default.sweep_batch, 100);
        assert_eq!(default.reclaim_pages, 4_096);
        assert_eq!(Settings::default().retention, default);
        let full = retention(serde_json::json!({
            "workspaces_after_ms": 0,
            "runs_after_ms": MAX_RETENTION_MS,
            "sweep_interval_ms": 1_000,
            "sweep_batch": 10_000,
            "reclaim_pages": 0
        }))
        .unwrap();
        assert!(full.enabled());
        assert_eq!(full.workspaces_after_ms, Some(0));
        assert_eq!(full.runs_after_ms, Some(MAX_RETENTION_MS));
        assert!(retention(serde_json::json!({"runs_after_ms": 5}))
            .unwrap()
            .enabled());
        retention(serde_json::json!({"sweep_interval_ms": 86_400_000, "sweep_batch": 1, "reclaim_pages": 1_048_576}))
            .unwrap();
        let refused = |value: serde_json::Value, path: &str| {
            let error = retention(value.clone()).expect_err(&format!("{value} is refused"));
            assert!(error.contains(path), "{value}: {error}");
        };
        refused(
            serde_json::json!({"workspaces_after_ms": MAX_RETENTION_MS + 1}),
            "retention.workspaces_after_ms",
        );
        refused(
            serde_json::json!({"runs_after_ms": MAX_RETENTION_MS + 1}),
            "retention.runs_after_ms",
        );
        refused(
            serde_json::json!({"workspaces_after_ms": 10, "runs_after_ms": 9}),
            "must not be less than retention.workspaces_after_ms",
        );
        refused(
            serde_json::json!({"sweep_interval_ms": 999}),
            "retention.sweep_interval_ms",
        );
        refused(
            serde_json::json!({"sweep_interval_ms": 86_400_001}),
            "retention.sweep_interval_ms",
        );
        refused(
            serde_json::json!({"sweep_batch": 0}),
            "retention.sweep_batch",
        );
        refused(
            serde_json::json!({"sweep_batch": 10_001}),
            "retention.sweep_batch",
        );
        refused(
            serde_json::json!({"reclaim_pages": 1_048_577}),
            "retention.reclaim_pages",
        );
        refused(serde_json::json!({"runs_after_ms": -1}), "invalid value");
        refused(serde_json::json!({"keep": true}), "unknown field");
    }

    /// `sqlite`: one member, `allow_network_filesystem`, off by default; `--compact` needs an
    /// SQLite store and serves nothing.
    #[test]
    fn sqlite_settings_and_compact_are_parsed() {
        let settings = Settings::from_json("{}").unwrap();
        assert!(!settings.sqlite.allow_network_filesystem);
        assert!(!settings.sqlite.options().allow_network_filesystem);
        let settings =
            Settings::from_json(r#"{"sqlite": {"allow_network_filesystem": true}}"#).unwrap();
        assert!(settings.sqlite.options().allow_network_filesystem);
        let error = Settings::from_json(r#"{"sqlite": {"busy_timeout_ms": 5}}"#).unwrap_err();
        assert!(error.contains("unknown field"), "{error}");
        assert_eq!(
            Settings::from_args(["--store", "sqlite:/data/runs.db", "--compact"]).unwrap(),
            Invocation::Compact {
                path: PathBuf::from("/data/runs.db"),
                sqlite: SqliteSettings::default(),
            }
        );
        let error = Settings::from_args(["--compact"]).unwrap_err();
        assert!(error.contains("--compact needs an SQLite store"), "{error}");
        let error =
            Settings::from_args(["--store", "sqlite:/x.db", "--compact", "--recover"]).unwrap_err();
        assert!(
            error.contains("--compact cannot be combined with --recover"),
            "{error}"
        );
        let error = Settings::from_args(["--store", "sqlite:/x.db", "--http", "0", "--compact"])
            .unwrap_err();
        assert!(error.contains("--http"), "{error}");
        let error = Settings::from_args(["--compact=yes"]).unwrap_err();
        assert!(error.contains("takes no value"), "{error}");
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
