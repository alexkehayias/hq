//! Model Context Protocol (MCP) client integration.
//!
//! Connects to MCP servers with [`rmcp`] and exposes their tools to the chat
//! agent as ordinary [`ToolCall`](crate::openai::ToolCall) functions.
//!
//! The Google Workspace Gmail MCP server is a first-class preset. It is a
//! remote [Streamable HTTP] server that authenticates with a Google OAuth
//! access token. The server uses its own Google Cloud OAuth app; the refresh
//! token obtained from `/oauth/gmail` is stored separately from the Gmail API
//! token and exchanged for a short-lived access token on connect.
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

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use rmcp::RoleClient;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ClientCapabilities, ClientConfig,
    ContentBlock, Implementation, ProtocolVersion,
};
use rmcp::service::{RunningService, ServiceExt};
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use serde_json::{Map, Value};
use tokio::sync::Mutex;
use tokio_rusqlite::Connection;

use crate::core::AppConfig;
use crate::google::oauth::{find_gmail_mcp_refresh_token, refresh_access_token};
use crate::openai::BoxedToolCall;

/// How to reach an MCP server.
pub enum McpTransport {
    /// Connect to a remote Streamable HTTP MCP server.
    StreamableHttp {
        url: String,
        /// Bearer token for the `Authorization` header, without the `Bearer `
        /// prefix (rmcp adds it).
        auth_token: Option<String>,
    },
}

/// The Google Workspace Gmail MCP server.
struct GmailMcpServer {
    url: String,
    client_id: String,
    client_secret: String,
}

impl GmailMcpServer {
    /// The server's short name, used to prefix its tools.
    const NAME: &'static str = "gmail";

    async fn connect(&self, db: &Connection) -> Result<McpClient> {
        let refresh_token = find_gmail_mcp_refresh_token(db).await?;
        let token =
            refresh_access_token(&self.client_id, &self.client_secret, &refresh_token).await?;
        McpClient::connect(
            Self::NAME,
            McpTransport::StreamableHttp {
                url: self.url.clone(),
                auth_token: Some(token.access_token),
            },
        )
        .await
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
        // `ClientConfig::new` defaults to `ProtocolVersion::LATEST`, which is
        // past `NO_INITIALIZE` and has no `initialize` handshake. `serve`
        // uses the legacy `initialize` handshake, so pin the newest version
        // that still has one; servers such as Google's Gmail MCP reject
        // `initialize` naming a newer version with -32601 Method not supported.
        let client_info = ClientConfig::new(
            ClientCapabilities::default(),
            Implementation::new("hq", env!("CARGO_PKG_VERSION")),
        )
        .with_protocol_version(ProtocolVersion::LATEST_WITH_INITIALIZE);

        let McpTransport::StreamableHttp { url, auth_token } = transport;
        let mut config = StreamableHttpClientTransportConfig::with_uri(url.clone());
        if let Some(token) = auth_token {
            config = config.auth_header(token);
        }
        let transport =
            StreamableHttpClientTransport::with_client(reqwest::Client::default(), config);
        let service = client_info.serve(transport).await.map_err(|error| {
            anyhow!("MCP server '{server}' at {url} failed to initialize: {error}")
        })?;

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

        let response = tokio::time::timeout(
            CALL_TIMEOUT,
            self.service.call_tool_once(
                CallToolRequestParams::new(name.to_string()).with_arguments(arguments),
            ),
        )
        .await
        .map_err(|_| anyhow!("timed out calling MCP tool '{name}'"))?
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

/// Connects to the Gmail MCP server on demand and caches the connection.
///
/// Connections are created lazily so server startup stays cheap, and are
/// refreshed periodically because the Gmail access token embedded in the
/// transport header expires.
pub struct McpManager {
    /// `None` when the Gmail MCP env vars are not all configured.
    server: Option<GmailMcpServer>,
    db: Connection,
    cache: Mutex<CacheState>,
}

#[derive(Default)]
struct CacheState {
    client: Option<CachedClient>,
    last_failure: Option<(Instant, String)>,
}

struct CachedClient {
    client: McpClient,
    definitions: Vec<McpToolDefinition>,
    connected_at: Instant,
}

/// Refresh a connection before its one-hour Gmail access token expires.
const CLIENT_TTL: Duration = Duration::from_secs(45 * 60);

/// Bound connecting and listing tools so a down MCP server cannot stall a chat
/// turn.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

/// Don't hammer a down MCP server on every chat turn.
const FAILURE_BACKOFF: Duration = Duration::from_secs(60);

/// Bound a single MCP tool call so a stuck server cannot hang a chat turn.
const CALL_TIMEOUT: Duration = Duration::from_secs(60);

impl McpManager {
    /// Build the manager from application configuration.
    pub fn from_config(db: Connection, config: &AppConfig) -> Self {
        let server = config.gmail_mcp.as_ref().map(|mcp| GmailMcpServer {
            url: mcp.url.clone(),
            client_id: mcp.client_id.clone(),
            client_secret: mcp.client_secret.clone(),
        });

        Self {
            server,
            db,
            cache: Mutex::new(CacheState::default()),
        }
    }

    /// Resolve the Gmail MCP tools.
    ///
    /// Returns no tools when the MCP server is not configured. A failed
    /// connection is logged and yields no tools so a transient MCP failure
    /// never breaks a chat turn.
    pub async fn tools(&self) -> Vec<BoxedToolCall> {
        if self.server.is_none() {
            return Vec::new();
        }

        let (client, definitions) = match self.tools_for().await {
            Ok(tools) => tools,
            Err(error) => {
                tracing::error!(
                    "MCP server '{}' is unavailable: {error:#}",
                    GmailMcpServer::NAME
                );
                return Vec::new();
            }
        };

        definitions
            .into_iter()
            .map(|definition| Box::new(McpTool::new(client.clone(), definition)) as BoxedToolCall)
            .collect()
    }

    /// The cached client and tool definitions, connecting and listing tools if
    /// the cache is empty or stale.
    async fn tools_for(&self) -> Result<(McpClient, Vec<McpToolDefinition>)> {
        let Some(server) = self.server.as_ref() else {
            bail!("Gmail MCP is not configured");
        };

        {
            let cache = self.cache.lock().await;
            if let Some(cached) = cache.client.as_ref()
                && cached.connected_at.elapsed() < CLIENT_TTL
            {
                return Ok((cached.client.clone(), cached.definitions.clone()));
            }
            if let Some((failed_at, error)) = &cache.last_failure
                && failed_at.elapsed() < FAILURE_BACKOFF
            {
                bail!(
                    "MCP server '{}' is unavailable (last attempt failed: {error})",
                    GmailMcpServer::NAME
                );
            }
        }

        let result = match tokio::time::timeout(CONNECT_TIMEOUT, async {
            let client = server.connect(&self.db).await?;
            let definitions = client.list_tools().await?;
            Ok::<_, anyhow::Error>((client, definitions))
        })
        .await
        {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(error)) => Err(error),
            Err(_) => Err(anyhow!(
                "timed out connecting to MCP server '{}'",
                GmailMcpServer::NAME
            )),
        };

        match result {
            Ok((client, definitions)) => {
                let mut cache = self.cache.lock().await;
                cache.last_failure = None;
                cache.client = Some(CachedClient {
                    client: client.clone(),
                    definitions: definitions.clone(),
                    connected_at: Instant::now(),
                });
                Ok((client, definitions))
            }
            Err(error) => {
                let mut cache = self.cache.lock().await;
                let has_fresh_client = cache
                    .client
                    .as_ref()
                    .is_some_and(|cached| cached.connected_at.elapsed() < CLIENT_TTL);
                if !has_fresh_client {
                    cache.client = None;
                    cache.last_failure = Some((Instant::now(), format!("{error:#}")));
                }
                Err(error)
            }
        }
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
