//! Model Context Protocol (MCP) client integration.
//!
//! Connects to MCP servers with [`rmcp`] and exposes their tools to the chat
//! agent as ordinary [`ToolCall`](crate::openai::ToolCall) functions.
//!
//! The Google Workspace Gmail MCP server is a first-class preset. It is a
//! remote [Streamable HTTP] server that authenticates with a Google OAuth
//! access token. Rather than implementing a second OAuth flow, [`McpServer::Gmail`]
//! reuses the refresh token stored by `hq auth` to mint a short-lived access
//! token for the server.
//!
//! The OAuth client used to connect must have **Use this client for an
//! AI-powered agent** selected in the Google Auth Platform, and the Gmail MCP
//! service must be enabled in the project. See
//! <https://developers.google.com/workspace/gmail/api/guides/configure-mcp-server>.
//!
//! MCP elicitation (server-driven human approval) and long-running tasks are
//! not implemented: tools that require either return an explanatory error
//! instead of performing the action.
//!
//! [Streamable HTTP]: https://modelcontextprotocol.io/specification/latest/basic/transports/streamable-http

mod tool;

pub use tool::McpTool;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use rmcp::RoleClient;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ClientCapabilities, ClientConfig,
    ContentBlock, Implementation,
};
use rmcp::service::{RunningService, ServiceExt};
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use rmcp::transport::{StreamableHttpClientTransport, TokioChildProcess};
use serde_json::{Map, Value};
use tokio::process::Command;
use tokio::sync::Mutex;
use tokio_rusqlite::Connection;

use crate::core::AppConfig;
use crate::google::oauth::{find_refresh_token, refresh_access_token};
use crate::openai::BoxedToolCall;

pub use crate::core::GMAIL_MCP_URL;

/// How to reach an MCP server.
pub enum McpTransport {
    /// Spawn a local MCP server and speak JSON-RPC over its stdin/stdout.
    Stdio {
        command: String,
        args: Vec<String>,
        env: Vec<(String, String)>,
    },
    /// Connect to a remote Streamable HTTP MCP server.
    StreamableHttp {
        url: String,
        /// Value for the `Authorization` header, e.g. `Bearer <token>`.
        auth_header: Option<String>,
    },
}

/// A configured MCP server that can be connected to on demand.
pub enum McpServer {
    /// The Google Workspace Gmail MCP server.
    ///
    /// `account` selects which stored Gmail refresh token to mint the access
    /// token from.
    Gmail {
        account: String,
        url: String,
        client_id: String,
        client_secret: String,
    },
    /// Any other MCP server reachable over stdio.
    Stdio {
        name: String,
        command: String,
        args: Vec<String>,
        env: Vec<(String, String)>,
    },
}

impl McpServer {
    /// The server's short name, used to prefix its tools.
    pub fn name(&self) -> &str {
        match self {
            Self::Gmail { .. } => "gmail",
            Self::Stdio { name, .. } => name,
        }
    }

    async fn connect(&self, db: &Connection) -> Result<McpClient> {
        match self {
            Self::Gmail {
                account,
                url,
                client_id,
                client_secret,
            } => {
                let refresh_token = find_refresh_token(db, account).await?;
                let token = refresh_access_token(client_id, client_secret, &refresh_token).await?;
                McpClient::connect(
                    self.name(),
                    McpTransport::StreamableHttp {
                        url: url.clone(),
                        auth_header: Some(format!("Bearer {}", token.access_token)),
                    },
                )
                .await
            }
            Self::Stdio {
                command, args, env, ..
            } => {
                McpClient::connect(
                    self.name(),
                    McpTransport::Stdio {
                        command: command.clone(),
                        args: args.clone(),
                        env: env.clone(),
                    },
                )
                .await
            }
        }
    }
}

/// A tool advertised by an MCP server.
#[derive(Clone, Debug)]
pub struct McpToolDefinition {
    pub name: String,
    pub description: String,
    /// The tool's JSON Schema, ready to send to the model as `parameters`.
    pub input_schema: Value,
}

/// A live connection to an MCP server.
#[derive(Clone)]
pub struct McpClient {
    server: String,
    service: Arc<RunningService<RoleClient, ClientConfig>>,
}

impl McpClient {
    /// Connect and initialize an MCP server.
    pub async fn connect(server: impl Into<String>, transport: McpTransport) -> Result<Self> {
        let server = server.into();
        let client_info = ClientConfig::new(
            ClientCapabilities::default(),
            Implementation::new("hq", env!("CARGO_PKG_VERSION")),
        );

        let service = match transport {
            McpTransport::Stdio { command, args, env } => {
                let mut child = Command::new(&command);
                child.args(&args);
                for (key, value) in &env {
                    child.env(key, value);
                }
                let child = TokioChildProcess::new(child)
                    .with_context(|| format!("failed to spawn MCP server command '{command}'"))?;
                client_info.serve(child).await.map_err(|error| {
                    anyhow!("MCP server '{server}' failed to initialize: {error}")
                })?
            }
            McpTransport::StreamableHttp { url, auth_header } => {
                let mut config = StreamableHttpClientTransportConfig::with_uri(url.clone());
                if let Some(header) = auth_header {
                    config = config.auth_header(header);
                }
                let transport =
                    StreamableHttpClientTransport::with_client(reqwest::Client::default(), config);
                client_info.serve(transport).await.map_err(|error| {
                    anyhow!("MCP server '{server}' at {url} failed to initialize: {error}")
                })?
            }
        };

        Ok(Self {
            server,
            service: Arc::new(service),
        })
    }

    /// The configured server name.
    pub fn server(&self) -> &str {
        &self.server
    }

    /// List every tool the server advertises, following pagination.
    pub async fn list_tools(&self) -> Result<Vec<McpToolDefinition>> {
        let tools = self
            .service
            .list_all_tools()
            .await
            .context("failed to list MCP tools")?;

        Ok(tools
            .into_iter()
            .map(|tool| McpToolDefinition {
                name: tool.name.into_owned(),
                description: tool
                    .description
                    .map(|description| description.into_owned())
                    .unwrap_or_default(),
                input_schema: Value::Object((*tool.input_schema).clone()),
            })
            .collect())
    }

    /// Call a tool and flatten its content into text for the model.
    pub async fn call_tool(&self, name: &str, arguments: Value) -> Result<String> {
        let arguments = match arguments {
            Value::Null => Map::new(),
            Value::Object(arguments) => arguments,
            _ => bail!("MCP tool arguments must be a JSON object"),
        };

        let response = self
            .service
            .call_tool_once(CallToolRequestParams::new(name.to_string()).with_arguments(arguments))
            .await
            .with_context(|| format!("failed to call MCP tool '{name}'"))?;

        match response {
            CallToolResponse::Complete(result) => Ok(format_tool_result(result)),
            // hq has no UI for MCP elicitation, and silently approving a
            // server-driven approval prompt would defeat its purpose.
            CallToolResponse::InputRequired(_) => Ok(
                "Error: this MCP tool requires interactive approval, which hq does not support"
                    .to_string(),
            ),
            CallToolResponse::Task(_) => Ok(
                "Error: this MCP tool started a long-running task, which hq does not support"
                    .to_string(),
            ),
            _ => Ok("Error: the MCP server returned an unsupported response".to_string()),
        }
    }
}

/// Render a tool result as text, keeping non-text content as JSON so images
/// and embedded resources are not silently dropped.
fn format_tool_result(result: CallToolResult) -> String {
    let mut parts: Vec<String> = result
        .content
        .iter()
        .filter_map(ContentBlock::as_text)
        .map(|text| text.text.clone())
        .collect();

    for block in &result.content {
        if block.as_text().is_none()
            && let Ok(json) = serde_json::to_string(block)
        {
            parts.push(json);
        }
    }

    if parts.is_empty()
        && let Some(structured) = &result.structured_content
    {
        parts.push(
            serde_json::to_string_pretty(structured).unwrap_or_else(|_| structured.to_string()),
        );
    }

    let text = parts.join("\n\n");
    match result.is_error {
        Some(true) if text.is_empty() => "Error: the MCP tool failed without a message".to_string(),
        Some(true) => format!("Error: {text}"),
        _ => text,
    }
}

/// Connects to the configured MCP servers on demand and caches each connection.
///
/// Connections are created lazily so server startup stays cheap, and are
/// refreshed periodically because the Gmail access token embedded in the
/// transport header expires.
pub struct McpManager {
    servers: Vec<McpServer>,
    db: Connection,
    cache: Mutex<HashMap<String, CachedClient>>,
}

struct CachedClient {
    client: McpClient,
    definitions: Vec<McpToolDefinition>,
    connected_at: Instant,
}

/// Refresh a connection before its one-hour Gmail access token expires.
const CLIENT_TTL: Duration = Duration::from_secs(45 * 60);

/// Bound the first connect so a down MCP server cannot stall a chat turn.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

impl McpManager {
    /// Build the manager from application configuration.
    ///
    /// MCP is opt-in: no servers are configured unless `HQ_GMAIL_MCP_ACCOUNT`
    /// names the Gmail account whose stored token should be used.
    pub fn from_config(db: Connection, config: &AppConfig) -> Self {
        let servers = config
            .gmail_mcp_account
            .as_ref()
            .map(|account| McpServer::Gmail {
                account: account.clone(),
                url: config.gmail_mcp_url.clone(),
                client_id: config.gmail_api_client_id.clone(),
                client_secret: config.gmail_api_client_secret.clone(),
            })
            .into_iter()
            .collect();

        Self {
            servers,
            db,
            cache: Mutex::new(HashMap::new()),
        }
    }

    /// Whether any MCP server is configured.
    pub fn is_enabled(&self) -> bool {
        !self.servers.is_empty()
    }

    /// Resolve the tools of every configured server.
    ///
    /// A server that is unreachable is logged and skipped so a transient MCP
    /// failure never breaks a chat turn.
    pub async fn tools(&self) -> Vec<BoxedToolCall> {
        let mut tools = Vec::new();

        for server in &self.servers {
            let (client, definitions) = match self.tools_for(server).await {
                Ok(tools) => tools,
                Err(error) => {
                    tracing::warn!("MCP server '{}' is unavailable: {error:#}", server.name());
                    continue;
                }
            };

            tools.extend(definitions.into_iter().map(|definition| {
                Box::new(McpTool::new(client.clone(), definition)) as BoxedToolCall
            }));
        }

        tools
    }

    /// The cached client and tool definitions for `server`, connecting and
    /// listing tools if the cache is empty or stale.
    async fn tools_for(&self, server: &McpServer) -> Result<(McpClient, Vec<McpToolDefinition>)> {
        let mut cache = self.cache.lock().await;

        if let Some(cached) = cache.get(server.name())
            && cached.connected_at.elapsed() < CLIENT_TTL
        {
            return Ok((cached.client.clone(), cached.definitions.clone()));
        }

        let client = tokio::time::timeout(CONNECT_TIMEOUT, server.connect(&self.db))
            .await
            .map_err(|_| anyhow!("timed out connecting to MCP server '{}'", server.name()))??;
        let definitions = tokio::time::timeout(CONNECT_TIMEOUT, client.list_tools())
            .await
            .map_err(|_| {
                anyhow!(
                    "timed out listing tools from MCP server '{}'",
                    server.name()
                )
            })??;
        cache.insert(
            server.name().to_string(),
            CachedClient {
                client: client.clone(),
                definitions: definitions.clone(),
                connected_at: Instant::now(),
            },
        );
        Ok((client, definitions))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rmcp::model::CallToolResult;

    #[test]
    fn formats_text_content() {
        let result = CallToolResult::success(vec![ContentBlock::text("hello")]);
        assert_eq!(format_tool_result(result), "hello");
    }

    #[test]
    fn joins_multiple_text_blocks() {
        let result = CallToolResult::success(vec![
            ContentBlock::text("first"),
            ContentBlock::text("second"),
        ]);
        assert_eq!(format_tool_result(result), "first\n\nsecond");
    }

    #[test]
    fn marks_tool_errors() {
        let result = CallToolResult::error(vec![ContentBlock::text("boom")]);
        assert_eq!(format_tool_result(result), "Error: boom");
    }

    #[test]
    fn falls_back_to_structured_content() {
        let mut result = CallToolResult::success(Vec::new());
        result.structured_content = Some(serde_json::json!({ "ok": true }));
        assert_eq!(format_tool_result(result), "{\n  \"ok\": true\n}");
    }

    #[test]
    fn keeps_non_text_content_as_json() {
        let result = CallToolResult::success(vec![ContentBlock::image("abc", "image/png")]);
        let output = format_tool_result(result);
        assert!(output.contains("\"type\":\"image\""));
        assert!(output.contains("\"data\":\"abc\""));
    }
}
