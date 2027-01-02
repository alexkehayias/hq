use std::sync::Arc;

use anyhow::Error;
use async_trait::async_trait;
use serde::Serialize;
use serde_json::Value;

use super::{McpClient, McpToolDefinition};
use crate::ai::chat::ToolApprovalHandler;
use crate::openai::{ToolCall, ToolType};

/// An MCP tool exposed as an OpenAI function tool.
///
/// The model sees the tool under a server-prefixed name (for example
/// `gmail_search_threads`), while [`McpTool::call`] forwards the original
/// server-side name.
#[derive(Serialize)]
pub struct McpTool {
    r#type: ToolType,
    function: McpFunction,
    #[serde(skip_serializing)]
    client: McpClient,
    #[serde(skip_serializing)]
    remote_name: String,
    #[serde(skip_serializing)]
    approval: Option<Arc<dyn ToolApprovalHandler>>,
}

#[derive(Serialize)]
struct McpFunction {
    name: String,
    description: String,
    /// MCP already provides a complete JSON Schema, so it is sent verbatim
    /// rather than rebuilt into [`crate::openai::Parameters`].
    parameters: Value,
    strict: bool,
}

#[async_trait]
impl ToolCall for McpTool {
    async fn call(&self, args: &str) -> Result<String, Error> {
        let arguments = if args.trim().is_empty() {
            Value::Null
        } else {
            match serde_json::from_str(args) {
                Ok(value) => value,
                Err(error) => {
                    return Ok(format!(
                        "Error: arguments for MCP tool '{}' were not valid JSON: {error}",
                        self.remote_name
                    ));
                }
            }
        };

        match self
            .client
            .call_tool(&self.remote_name, arguments, self.approval.as_deref())
            .await
        {
            Ok(output) => Ok(output),
            Err(error) => Ok(format!(
                "Error calling MCP tool '{}': {error:#}",
                self.remote_name
            )),
        }
    }

    fn function_name(&self) -> String {
        self.function.name.clone()
    }
}

impl McpTool {
    pub fn new(
        client: McpClient,
        definition: McpToolDefinition,
        approval: Option<Arc<dyn ToolApprovalHandler>>,
    ) -> Self {
        let description = if definition.description.trim().is_empty() {
            format!("MCP tool '{}'", definition.name)
        } else {
            definition.description
        };

        Self {
            r#type: ToolType::Function,
            function: McpFunction {
                name: tool_name(client.server(), &definition.name),
                description,
                parameters: definition.input_schema,
                // MCP schemas are not guaranteed to satisfy OpenAI's strict
                // mode (every property required, no extra properties).
                strict: false,
            },
            client,
            remote_name: definition.name,
            approval,
        }
    }
}

/// Build an OpenAI-safe function name.
///
/// Function names allow `[A-Za-z0-9_-]` and are limited to 64 characters.
fn tool_name(server: &str, tool: &str) -> String {
    let mut name: String = format!("{server}_{tool}")
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || character == '_' || character == '-' {
                character
            } else {
                '_'
            }
        })
        .collect();
    name.truncate(64);
    name
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefixes_and_sanitizes_tool_names() {
        assert_eq!(tool_name("gmail", "search_threads"), "gmail_search_threads");
        assert_eq!(tool_name("gmail", "gmail.search"), "gmail_gmail_search");
        assert_eq!(
            tool_name("server", "tool with spaces"),
            "server_tool_with_spaces"
        );
    }

    #[test]
    fn truncates_long_tool_names() {
        let name = tool_name("server", &"x".repeat(100));
        assert_eq!(name.len(), 64);
    }
}
