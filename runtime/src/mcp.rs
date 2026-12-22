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
//! * Every server with a `command` is started the way workers are: no shell, the environment
//!   baseline of section 9 plus its `env`, through the resident launcher (the runtime's own
//!   binary, `reins_tools::launch`) with the `workers.limits`, so a runtime that dies takes its
//!   servers with it. A server with a `url` is reached over Streamable HTTP with its bearer
//!   token, read when the runtime starts. Large content of results is put as artifacts of the
//!   run through the call's artifacts handle (`ToolCall::artifacts`). With `log`, the servers' standard error and what the client notices about
//!   them are written to standard error.
//! * A server whose settings enable `elicitation` or `sampling` also offers the companion tool
//!   `mcp.<server>`, which continues a call that failed with `data.reason` `input_required`
//!   (`reins_mcp::McpCompanion`). A run lists it in `config.tools` like any tool.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use reins_core::error::errors;
use reins_core::tool::Tool;
use reins_mcp::{Launcher, McpCompanion, McpOptions, McpServer};
use reins_protocol::common::ToolSpec;
use reins_protocol::ident::{Name, RunId};
use reins_protocol::ErrorObject;
use tokio::task::JoinSet;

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

/// One server an open run uses.
struct RunServer {
    server: Arc<McpServer>,
    scope: McpScope,
    /// Its companion tool `mcp.<server>`, when its settings enable elicitation or sampling.
    companion: Option<Arc<McpCompanion>>,
}

/// The MCP servers one open run uses, by server name.
#[derive(Default)]
pub(crate) struct RunMcp {
    servers: BTreeMap<String, RunServer>,
}

impl RunMcp {
    /// The tool `mcp.<server>.<tool>`, or the companion tool `mcp.<server>`, when the run's
    /// server offers it.
    pub(crate) fn tool(&self, name: &str) -> Option<Arc<dyn Tool>> {
        if let Some(server) = reins_mcp::companion_server(name) {
            return self
                .servers
                .get(server)?
                .companion
                .clone()
                .map(|tool| tool as Arc<dyn Tool>);
        }
        let (server, tool) = reins_mcp::split_tool_name(name)?;
        self.servers
            .get(server)?
            .server
            .tool(tool)
            .map(|tool| tool as Arc<dyn Tool>)
    }

    /// The server of the tool `name` (`mcp.<server>.<tool>` or `mcp.<server>`), when the run uses
    /// it and it offers the tool.
    pub(crate) fn server_of<'a>(&self, name: &'a str) -> Option<&'a str> {
        self.tool(name)?;
        reins_mcp::companion_server(name)
            .or_else(|| reins_mcp::split_tool_name(name).map(|(server, _)| server))
    }

    /// The specification of the tool `name`, when the run's server offers it.
    pub(crate) fn spec(&self, name: &str) -> Option<ToolSpec> {
        self.tool(name).map(|tool| tool.spec())
    }

    /// Stop the servers of scope `run`, all at the same time.
    async fn stop(&self) {
        let mut stops = JoinSet::new();
        self.begin_stop(&mut stops);
        stops.join_all().await;
    }

    /// Add stopping each server of scope `run` to `stops`.
    pub(crate) fn begin_stop(&self, stops: &mut JoinSet<()>) {
        for run_server in self.servers.values() {
            if run_server.scope == McpScope::Run {
                let server = run_server.server.clone();
                stops.spawn(async move { server.stop().await });
            }
        }
    }
}

impl McpRegistry {
    /// The servers of `settings`, checked: names, commands, programs on the `PATH`, variables
    /// that `{"from": NAME}` copies. Nothing is started yet.
    ///
    /// `launcher` starts the servers with a `command`: the runtime's own binary and the
    /// arguments of `reins_tools::launch::Launch` with the `workers.limits`. Without one (a
    /// runtime embedded in another program), the servers are started directly.
    pub(crate) fn new(
        settings: &McpSettings,
        launcher: Option<Launcher>,
        log: Log,
    ) -> Result<Self, String> {
        // Large content goes to the artifacts handle the engine gives every tool call
        // (`ToolCall::artifacts`, revision 1.4), with the `artifacts.*` bounds of the engine.
        let mut options = McpOptions::default().with_http(settings.http.options());
        options.init_ms = settings.init_ms;
        options.probe_ms = settings.probe_ms;
        options.stop_ms = settings.stop_ms;
        options.max_inline_bytes = settings.max_inline_bytes;
        options.continuations = settings.continuations;
        options.continuation_ms = settings.continuation_ms;
        if log.enabled() {
            options = options.with_diagnostics(move |line| log.say(format_args!("{line}")));
        }
        if let Some(launcher) = launcher {
            options = options.with_launcher(launcher);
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

    /// The server a tool name refers to, when it is `mcp.<server>.<tool>` or the companion
    /// `mcp.<server>`, and the server is one of the settings.
    pub(crate) fn server_of<'a>(&self, name: &'a str) -> Option<&'a str> {
        let server = reins_mcp::companion_server(name)
            .or_else(|| reins_mcp::split_tool_name(name).map(|(server, _)| server))?;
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
                let companion = server.companion();
                opened.servers.insert(
                    server_name.to_owned(),
                    RunServer {
                        server,
                        scope: registered.scope,
                        companion,
                    },
                );
            }
            if opened.tool(name.as_str()).is_none() && !provided(name.as_str()) {
                let Some(run_server) = opened.servers.get(server_name) else {
                    continue;
                };
                let reason = match reins_mcp::split_tool_name(name.as_str()) {
                    None => format!(
                        "the MCP server {server_name} has no companion tool {name}: its settings \
                         enable neither elicitation nor sampling"
                    ),
                    Some((_, tool)) => match run_server
                        .server
                        .skipped()
                        .into_iter()
                        .find(|skip| skip.name == tool)
                    {
                        Some(skip) => format!(
                            "the MCP server {server_name} lists the tool {tool}, which cannot be used: {}",
                            skip.reason
                        ),
                        None => {
                            format!("the MCP server {server_name} does not offer a tool {tool}")
                        }
                    },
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

    /// Add stopping each server every run shares to `stops` (the runtime is shutting down).
    pub(crate) fn begin_stop(&self, stops: &mut JoinSet<()>) {
        for server in self
            .servers
            .values()
            .filter_map(|server| server.shared.clone())
        {
            stops.spawn(async move { server.stop().await });
        }
    }

    /// How long a server may take to exit: `mcp.stop_ms` after its input was closed, and again
    /// after SIGTERM.
    pub(crate) fn stop_limit(&self) -> Duration {
        Duration::from_millis(self.options.stop_ms.saturating_mul(2))
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn servers_and_workers_get_the_same_environment_baseline() {
        assert_eq!(crate::worker::BASELINE, reins_mcp::ENV_BASELINE);
    }
}
