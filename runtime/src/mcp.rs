//! The MCP servers of the settings (`mcp.servers`), through `reins-mcp`.
//!
//! * A run uses the tool `<tool>` of the server `<server>` by listing `mcp.<server>.<tool>` in
//!   `config.tools`. When the run becomes active here, the servers its tools name are started
//!   (unless they run already) and listed; a server that cannot be started, or that does not
//!   offer a tool the run names, refuses the `start` with `validation_failed` (stage `config`,
//!   the path of the tool in `config.tools`). At recovery the tool is missing instead, and the
//!   reason is logged.
//! * Scope `runtime` (the default): one process of the server serves every run; it is stopped
//!   when the runtime shuts down. Scope `run`: each active run has a process of its own, stopped
//!   when the run is no longer active here.
//! * Every server is started the way workers are: no shell, the environment baseline of section 9
//!   plus its `env`, a process group of its own, and on Linux through the worker launcher, so a
//!   runtime that dies takes its servers with it. Large content of results is stored as artifacts
//!   in the runtime's store. With `log`, the servers' standard error and what the client notices
//!   about them are written to standard error.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::Arc;

use reins_core::error::errors;
use reins_core::store::Store;
use reins_mcp::{Launcher, McpOptions, McpServer, McpTool};
use reins_protocol::common::ToolSpec;
use reins_protocol::ident::{Name, RunId};
use reins_protocol::ErrorObject;

use crate::log::Log;
use crate::settings::{McpScope, McpSettings};

/// One server of the settings.
struct Registered {
    scope: McpScope,
    config: reins_mcp::ServerConfig,
    /// The process every run shares (scope `runtime`).
    shared: Option<Arc<McpServer>>,
}

/// The MCP servers of the settings.
pub(crate) struct McpRegistry {
    servers: BTreeMap<String, Registered>,
    options: McpOptions,
    log: Log,
}

/// The MCP servers one open run uses, by server name.
#[derive(Default)]
pub(crate) struct RunMcp {
    servers: BTreeMap<String, (Arc<McpServer>, McpScope)>,
}

impl RunMcp {
    /// The tool `mcp.<server>.<tool>`, when the run's server offers it.
    pub(crate) fn tool(&self, name: &str) -> Option<Arc<McpTool>> {
        let (server, tool) = reins_mcp::split_tool_name(name)?;
        self.servers.get(server)?.0.tool(tool)
    }

    /// The specification of the tool `name`, when the run's server offers it.
    pub(crate) fn spec(&self, name: &str) -> Option<ToolSpec> {
        use reins_core::tool::Tool;
        self.tool(name).map(|tool| tool.spec())
    }

    /// Stop the servers of scope `run`.
    pub(crate) async fn stop(&self) {
        for (server, scope) in self.servers.values() {
            if *scope == McpScope::Run {
                server.stop().await;
            }
        }
    }
}

impl McpRegistry {
    /// The servers of `settings`, checked: names, commands, programs on the `PATH`, variables
    /// that `{"from": NAME}` copies. Nothing is started yet.
    pub(crate) fn new(
        settings: &McpSettings,
        store: Arc<dyn Store>,
        launcher: Option<PathBuf>,
        log: Log,
    ) -> Result<Self, String> {
        let mut options = McpOptions::default().with_artifacts(store);
        options.init_ms = settings.init_ms;
        options.probe_ms = settings.probe_ms;
        options.stop_ms = settings.stop_ms;
        options.max_inline_bytes = settings.max_inline_bytes;
        if log.enabled() {
            options = options.with_diagnostics(move |line| log.say(format_args!("{line}")));
        }
        // The launcher exists on Linux only (`launch_worker`).
        if let Some(program) = launcher.filter(|_| cfg!(target_os = "linux")) {
            options = options.with_launcher(Launcher {
                program,
                args: vec![
                    OsString::from(crate::worker::LAUNCH_WORKER),
                    OsString::from(std::process::id().to_string()),
                    OsString::from("--"),
                ],
            });
        }
        let mut servers = BTreeMap::new();
        for (name, setting) in &settings.servers {
            let config = setting.config();
            let server =
                McpServer::new(name.clone(), config.clone(), options.clone()).map_err(|error| {
                    format!(
                        "mcp.servers.{name}{}: {error}",
                        error.path.replace('/', ".")
                    )
                })?;
            servers.insert(
                name.clone(),
                Registered {
                    scope: setting.scope,
                    config,
                    shared: (setting.scope == McpScope::Runtime).then_some(server),
                },
            );
        }
        Ok(Self {
            servers,
            options,
            log,
        })
    }

    /// No servers.
    pub(crate) fn empty(log: Log) -> Self {
        Self {
            servers: BTreeMap::new(),
            options: McpOptions::default(),
            log,
        }
    }

    /// The server a tool name refers to, when it is `mcp.<server>.<tool>` and the server is one
    /// of the settings.
    pub(crate) fn server_of<'a>(&self, name: &'a str) -> Option<&'a str> {
        let (server, _) = reins_mcp::split_tool_name(name)?;
        self.servers.contains_key(server).then_some(server)
    }

    /// Start the servers the run's tools name, unless they run already. `provided` tells whether
    /// another source (the host, a worker, the runtime) provides a name; such a name is left to
    /// that source, and refused there as provided twice if the server offers it too.
    pub(crate) async fn open(
        &self,
        run: &RunId,
        tools: &[Name],
        recovering: bool,
        provided: impl Fn(&str) -> bool,
    ) -> Result<RunMcp, ErrorObject> {
        let mut opened = RunMcp::default();
        for (index, name) in tools.iter().enumerate() {
            let Some(server_name) = self.server_of(name.as_str()) else {
                continue;
            };
            let refuse = |reason: String| {
                errors::validation_failed_at("config", &format!("/config/tools/{index}"), reason)
            };
            if !opened.servers.contains_key(server_name) {
                let registered = &self.servers[server_name];
                let server = match &registered.shared {
                    Some(server) => server.clone(),
                    None => {
                        match McpServer::new(
                            server_name,
                            registered.config.clone(),
                            self.options.clone(),
                        ) {
                            Ok(server) => server,
                            Err(error) => {
                                let reason = format!("the MCP server {server_name}: {error}");
                                if recovering {
                                    self.log.say(format_args!("run {run}: {reason}"));
                                    continue;
                                }
                                opened.stop().await;
                                return Err(refuse(reason));
                            }
                        }
                    }
                };
                if let Err(error) = server.start().await {
                    if registered.scope == McpScope::Run {
                        server.stop().await;
                    }
                    let reason =
                        format!("the MCP server {server_name} could not be started: {error}");
                    if recovering {
                        self.log.say(format_args!("run {run}: {reason}"));
                        continue;
                    }
                    opened.stop().await;
                    return Err(refuse(reason));
                }
                opened
                    .servers
                    .insert(server_name.to_owned(), (server, registered.scope));
            }
            if opened.tool(name.as_str()).is_none() && !provided(name.as_str()) {
                let Some((server, _)) = opened.servers.get(server_name) else {
                    continue;
                };
                let (_, tool) = reins_mcp::split_tool_name(name.as_str()).unwrap_or_default();
                let reason = match server.skipped().into_iter().find(|skip| skip.name == tool) {
                    Some(skip) => format!(
                        "the MCP server {server_name} lists the tool {tool}, which cannot be used: {}",
                        skip.reason
                    ),
                    None => format!("the MCP server {server_name} does not offer a tool {tool}"),
                };
                if recovering {
                    self.log.say(format_args!("run {run}: {reason}"));
                    continue;
                }
                opened.stop().await;
                return Err(refuse(reason));
            }
        }
        Ok(opened)
    }

    /// Stop the servers every run shares (the runtime is shutting down).
    pub(crate) async fn stop_all(&self) {
        for registered in self.servers.values() {
            if let Some(server) = &registered.shared {
                server.stop().await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn servers_and_workers_get_the_same_environment_baseline() {
        assert_eq!(crate::worker::BASELINE, reins_mcp::ENV_BASELINE);
    }
}
