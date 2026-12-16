//! An MCP tool as a Reins tool.

use std::sync::Arc;

use async_trait::async_trait;
use reins_core::call::{CancelToken, ProgressSink};
use reins_core::tool::{Tool, ToolCall, ToolOutput};
use reins_protocol::common::ToolSpec;
use reins_protocol::ErrorObject;
use serde_json::Value;

use crate::content::{self, Context};
use crate::server::{CallError, McpServer, ToolDef};

/// One tool of an [`McpServer`], named `mcp.<server>.<tool>`.
///
/// Its specification: the server's description (or title) and input schema; the effects and
/// idempotence the configuration gives it (every effect class and not idempotent when it gives
/// none); no isolation. Its value is described in the crate documentation; its errors are
/// restricted by the adapter itself ([`Tool::restricts_errors`]):
///
/// | What happened | Error |
/// |---|---|
/// | the result has `isError` | `tool_failed`, with the server's text in the message and `data.content` |
/// | the server refused the arguments or does not know the tool (JSON-RPC -32602) | `validation_failed`, `data.stage` `input` |
/// | another JSON-RPC error | `tool_failed` with `data.rpc_error` |
/// | the result is malformed | `tool_failed` with `data.cause` `invalid_message` |
/// | the tool asked for input (`resultType` `input_required`) | `tool_failed` with `data.reason` `input_required` |
/// | structured content missing or failing the tool's `outputSchema` | `validation_failed`, `data.stage` `output` |
/// | the deadline passed / the call was cancelled | `deadline_exceeded` / `cancelled`, after `notifications/cancelled` |
/// | the server exited during the call, idempotent tool | sent once more to a new process; then `tool_failed`, `data.reason` `server_exited`, retryable |
/// | the server exited during the call, other tool | `unknown_outcome` |
/// | the server cannot be started | `tool_failed`, `data.reason` `server_unavailable`, retryable |
/// | the server was stopped | `internal` |
pub struct McpTool {
    server: Arc<McpServer>,
    definition: Arc<ToolDef>,
}

impl std::fmt::Debug for McpTool {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("McpTool")
            .field("name", &self.definition.spec.name)
            .finish_non_exhaustive()
    }
}

impl McpTool {
    pub(crate) fn new(server: Arc<McpServer>, definition: Arc<ToolDef>) -> Self {
        Self { server, definition }
    }

    /// The server the tool belongs to.
    pub fn server(&self) -> &Arc<McpServer> {
        &self.server
    }

    /// The tool's MCP name, as the server lists it.
    pub fn mcp_name(&self) -> &str {
        &self.definition.mcp_name
    }

    /// The tool's annotations (`readOnlyHint`, `destructiveHint`, ...), as the server gave them.
    /// Untrusted hints: they never change the tool's effects.
    pub fn annotations(&self) -> Option<&Value> {
        self.definition.annotations.as_ref()
    }

    /// The tool's definition as the server listed it.
    pub fn definition(&self) -> &Value {
        &self.definition.definition
    }
}

#[async_trait]
impl Tool for McpTool {
    fn spec(&self) -> ToolSpec {
        self.definition.spec.clone()
    }

    async fn invoke(
        &self,
        call: ToolCall,
        progress: ProgressSink,
        cancel: CancelToken,
    ) -> Result<ToolOutput, ErrorObject> {
        let result = self
            .server
            .call_tool(
                &self.definition.mcp_name,
                call.args,
                call.deadline_ms,
                self.definition.spec.idempotent,
                &progress,
                &cancel,
            )
            .await;
        let options = self.server.options();
        let say =
            |line: &str| options.say(&format!("[the MCP server {}] {line}", self.server.name()));
        let context = Context {
            server: self.server.name(),
            tool: &self.definition.mcp_name,
            run: &call.run,
            store: options.artifacts.as_ref(),
            inline_bytes: options.max_inline_bytes,
            output_schema: self.definition.output_schema.as_ref(),
            say: &say,
        };
        match result {
            Ok(result) => content::convert(result, &context)
                .await
                .map(ToolOutput::new),
            Err(CallError::Error(error)) => Err(error),
            Err(CallError::Rpc(error)) => Err(content::refused(&error, &context).await),
        }
    }

    fn restricts_errors(&self) -> bool {
        true
    }
}
