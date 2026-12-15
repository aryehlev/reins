//! What a server is (its configuration) and how this adapter treats it (its options).

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;

use reins_core::store::Store;
use reins_protocol::common::EffectClass;
use reins_protocol::config::{EnvName, EnvValue};
use serde::{Deserialize, Serialize};

use crate::{DEFAULT_INIT_MS, DEFAULT_MAX_INLINE_BYTES, DEFAULT_PROBE_MS, DEFAULT_STOP_MS};

/// One MCP server: how to start it and what its tools may do.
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
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServerConfig {
    /// The argument vector of the server. Never run through a shell; the first item is looked up
    /// on `PATH` when it holds no path separator.
    pub command: Vec<String>,
    /// Variables added to the [baseline](crate::ENV_BASELINE): literals, or `{"from": NAME}` to
    /// copy a variable of the caller's environment (which must then be set).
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

    /// Check what can be checked without starting the server: the name, the command and the
    /// names in [`tools`](Self::tools).
    pub fn check(&self, server: &str) -> Result<(), ConfigError> {
        check_server_name(server).map_err(|reason| ConfigError::new("", reason))?;
        match self.command.first() {
            None => {
                return Err(ConfigError::new(
                    "/command",
                    format!("the MCP server {server} has an empty command"),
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
        if let Some(tool) = self.tools.keys().find(|tool| !is_tool_name(tool)) {
            return Err(ConfigError::new(
                format!("/tools/{}", pointer_escape(tool)),
                format!(
                    "{tool:?} is not an MCP tool name this adapter can offer: 1 to 128 characters from A-Z a-z 0-9 _ - ."
                ),
            ));
        }
        Ok(())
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
/// <server arguments>...`. The Reins runtime uses its worker launcher here, which ties the
/// server's life to the runtime's (on Linux, `PR_SET_PDEATHSIG`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Launcher {
    /// The launcher program.
    pub program: PathBuf,
    /// Its arguments before the server's program.
    pub args: Vec<OsString>,
}

/// How the adapter runs servers. The defaults suit most uses; [`artifacts`](Self::artifacts) is
/// the one to set when the tools run inside an engine.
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
    /// How many bytes of content a value holds inline; larger content goes to
    /// [`artifacts`](Self::artifacts). Default [`DEFAULT_MAX_INLINE_BYTES`].
    pub max_inline_bytes: usize,
    /// Where large content is stored: the engine's store, so that the references are readable
    /// through `Engine::artifact`. Without one, all content stays inline.
    pub artifacts: Option<Arc<dyn Store>>,
    /// Start servers through this launcher.
    pub launcher: Option<Launcher>,
    /// Where diagnostic lines go. Without one they are dropped.
    pub diagnostics: Option<Diagnostics>,
    /// The caller's environment. Default: the environment of this process.
    pub environment: EnvironmentSource,
}

impl Default for McpOptions {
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
        }
    }
}

impl McpOptions {
    /// Store large content in `store`.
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

    pub(crate) fn say(&self, line: &str) {
        if let Some(diagnostics) = &self.diagnostics {
            diagnostics(line);
        }
    }
}

impl fmt::Debug for McpOptions {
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
