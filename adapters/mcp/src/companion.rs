//! The companion tool `mcp.<server>`: it continues a call that needed input.

use std::sync::Arc;

use async_trait::async_trait;
use reins_core::call::{CancelToken, ProgressSink};
use reins_core::error::errors;
use reins_core::tool::{Tool, ToolCall, ToolOutput};
use reins_protocol::common::{JsonSchema, ToolSpec};
use reins_protocol::ErrorObject;
use serde_json::{json, Value};

use crate::input::MAX_INPUT_REQUESTS;
use crate::server::McpServer;

/// The companion tool `mcp.<server>` of an [`McpServer`] whose configuration enables elicitation
/// or sampling ([`McpServer::companion`]).
///
/// When a tool of the server asks for input the controller gives (an elicitation or a sampling
/// request), the call fails with `tool_failed`, `data.reason` `input_required`, a
/// `data.continuation` handle (`mc_` and 32 hexadecimal digits) and `data.input_requests`.
/// Calling this tool with `{"continuation": <handle>, "responses": {<key>: <response>}}` sends
/// the call again with the responses: its value or error is that of the continued call, which
/// can need input once more.
///
/// A response is the value the input request's `schema` describes (elicitation), or the value of
/// a `model` action, a canonical chat output of which `text` and `stop` count and which has no
/// tool calls (sampling). A key the request did not
/// ask for or an invalid response fails with `validation_failed` (`data.stage` `input`) and
/// leaves the continuation usable; a key without a response is left out, and the server asks
/// again for what it still needs. A continuation is used once, by the run it was issued to,
/// within `mcp.continuation_ms`; an unknown, used, expired or evicted one (also after the
/// runtime restarted: continuations are held in memory) fails with `tool_failed`, `data.reason`
/// `continuation_unknown`, not retryable.
///
/// Its effects are those of every tool of the server together; it is not idempotent.
pub struct McpCompanion {
    server: Arc<McpServer>,
    spec: ToolSpec,
}

impl std::fmt::Debug for McpCompanion {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("McpCompanion")
            .field("name", &self.spec.name)
            .finish_non_exhaustive()
    }
}

impl McpCompanion {
    /// `None` when the server's name cannot make a tool name (a checked configuration always
    /// can).
    pub(crate) fn new(server: Arc<McpServer>) -> Option<Self> {
        let name = crate::companion_name(server.name())?;
        let input_schema = JsonSchema::new(json!({
            "type": "object",
            "properties": {
                "continuation": {
                    "type": "string",
                    "pattern": "^mc_[0-9a-f]{32}$",
                    "description": "The data.continuation of the input_required error."
                },
                "responses": {
                    "type": "object",
                    "maxProperties": MAX_INPUT_REQUESTS,
                    "description": "A response for each key of data.input_requests."
                }
            },
            "required": ["continuation", "responses"],
            "additionalProperties": false
        }))
        .ok()?;
        let spec = ToolSpec {
            name,
            description: format!(
                "Continue a call of a tool of the MCP server {} that needed input.",
                server.name()
            ),
            input_schema,
            output_schema: None,
            effects: server.config().companion_effects(),
            idempotent: false,
            isolation: None,
            path_args: None,
        };
        Some(Self { server, spec })
    }

    /// The server the tool continues calls of.
    pub fn server(&self) -> &Arc<McpServer> {
        &self.server
    }
}

#[async_trait]
impl Tool for McpCompanion {
    fn spec(&self) -> ToolSpec {
        self.spec.clone()
    }

    async fn invoke(
        &self,
        call: ToolCall,
        progress: ProgressSink,
        cancel: CancelToken,
    ) -> Result<ToolOutput, ErrorObject> {
        // The engine validated the arguments against the input schema; a direct caller may not
        // have.
        let Some(Value::String(handle)) = call.args.get("continuation") else {
            return Err(errors::validation_failed_at(
                "input",
                "/continuation",
                "the continuation is missing or not a string",
            ));
        };
        let Some(Value::Object(responses)) = call.args.get("responses") else {
            return Err(errors::validation_failed_at(
                "input",
                "/responses",
                "the responses are missing or not an object",
            ));
        };
        if responses.len() > MAX_INPUT_REQUESTS {
            return Err(errors::validation_failed_at(
                "input",
                "/responses",
                format!("there are more than {MAX_INPUT_REQUESTS} responses"),
            ));
        }
        self.server
            .resume(handle, responses, &call, &progress, &cancel)
            .await
            .map(ToolOutput::new)
    }

    fn restricts_errors(&self) -> bool {
        true
    }
}
