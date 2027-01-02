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
//! Google Workspace MCP servers use stateless form elicitation to ask the user
//! to approve sensitive calls. [`McpClient::connect`] advertises the form
//! elicitation capability, and rmcp drives the `input_required` retry loop
//! through `HqClientHandler::create_elicitation`, which routes each approval
//! form through the same [`ToolApprovalHandler`] used for middleware tool-call
//! approvals. See
//! <https://developers.google.com/workspace/guides/mcp-elicitation>.
//!
//! Each chat turn gets its own MCP connection (opened lazily on the first MCP
//! tool call) so the connection's handler carries that turn's approval
//! handler; the access token, tool list, and failure backoff are cached across
//! turns by [`McpManager`].
//!
//! Long-running MCP tasks are not implemented: tools that start one return an
//! explanatory error instead of performing the action.
//!
//! [Streamable HTTP]: https://modelcontextprotocol.io/specification/latest/basic/transports/streamable-http

mod tool;

pub use tool::McpTool;

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use rmcp::model::{
    CallToolRequestParams, CallToolResult, ClientCapabilities, ClientConfig, ContentBlock,
    ElicitRequestParams, ElicitResult, ElicitationAction, ElicitationCapability, ElicitationSchema,
    EnumSchema, ErrorData, FormElicitationCapability, Implementation, PrimitiveSchemaDefinition,
    ProtocolVersion, SingleSelectEnumSchema,
};
// Sampling and roots are deprecated by SEP-2577, but `ClientHandler` still
// exposes them and hq must answer them with an explicit error.
#[allow(deprecated)]
use rmcp::model::{CreateMessageRequestParams, CreateMessageResult, ListRootsResult};
use rmcp::service::{
    ClientLifecycleMode, ClientServiceExt, RequestContext, RunningService, ServiceError,
};
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use rmcp::{ClientHandler, RoleClient};
use serde_json::{Map, Value};
use tokio::sync::{Mutex, OnceCell};
use tokio_rusqlite::Connection;

use crate::ai::chat::{
    ElicitationChoice, ElicitationRequest, ElicitationResponse, ToolApprovalHandler,
};
use crate::core::AppConfig;
use crate::google::oauth::{find_gmail_mcp_refresh_token, refresh_access_token};
use crate::openai::BoxedToolCall;

tokio::task_local! {
    /// Name of the MCP tool being called. rmcp's `ClientHandler` does not pass
    /// the tool name to `create_elicitation`, and the handler runs inline in
    /// the caller's task, so a task-local carries it safely even when a turn
    /// runs several tool calls concurrently.
    static CURRENT_TOOL: String;
}

/// Guidance appended to the chat system prompt when the Gmail MCP server is
/// configured. It keeps the model from pre-emptively avoiding write tools and
/// from retrying with another write tool after the user denies an approval.
pub const SYSTEM_PROMPT_SECTION: &str = "\n\n## Google Workspace MCP approvals\n\n\
When calling Google Workspace MCP tools:\n\
1. Select the tool that directly matches the user's intent (for example, use \
`gmail_send_message` when asked to send an email). Sensitive tools automatically \
pause for user confirmation through MCP form elicitation before executing.\n\
2. If a tool call fails because the user denied, declined, or canceled the \
approval request, stop immediately and acknowledge the user's decision. Do not \
retry the same action or call an alternative write tool unless the user \
explicitly asks you to do so in a new message.";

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
}

/// A tool advertised by an MCP server.
#[derive(Clone, Debug)]
pub struct McpToolDefinition {
    pub name: String,
    pub description: String,
    /// The tool's JSON Schema, ready to send to the model as `parameters`.
    pub input_schema: Value,
}

/// A live connection to an MCP server, bound to the approval handler of the
/// chat turn that created it.
#[derive(Clone)]
pub struct McpClient {
    server: String,
    service: Arc<RunningService<RoleClient, HqClientHandler>>,
}

impl McpClient {
    /// Connect and initialize an MCP server.
    pub async fn connect(
        server: impl Into<String>,
        transport: McpTransport,
        approval: Option<Arc<dyn ToolApprovalHandler>>,
    ) -> Result<Self> {
        let server = server.into();
        let McpTransport::StreamableHttp { url, auth_token } = transport;
        let (title, product) = server_identity(&server, &url);

        // Advertise form elicitation so Google Workspace MCP servers can ask
        // the user to approve sensitive calls instead of blocking them with
        // `MissingRequiredClientCapability`.
        let client_info = ClientConfig::new(
            client_capabilities(),
            Implementation::new("hq", env!("CARGO_PKG_VERSION")),
        )
        .with_protocol_version(ProtocolVersion::LATEST);

        let mut config = StreamableHttpClientTransportConfig::with_uri(url.clone());
        if let Some(token) = auth_token {
            config = config.auth_header(token);
        }
        // Bound each HTTP request (one MRTR round) so a stuck server cannot
        // hang a chat turn. The user's approval wait between rounds is not
        // bounded because it happens between requests.
        let http = reqwest::Client::builder()
            .timeout(CALL_TIMEOUT)
            .build()
            .context("failed to build MCP HTTP client")?;
        let transport = StreamableHttpClientTransport::with_client(http, config);
        let handler = HqClientHandler {
            config: client_info,
            title,
            product,
            approval,
        };
        // Google Workspace MCP servers are stateless: they advertise protocol
        // 2026-07-28 through `server/discover`, and per-request `_meta`
        // carries the client capabilities. Fall back to the newest `initialize`
        // handshake for servers that predate discovery.
        let service = handler
            .serve_with_lifecycle(
                transport,
                ClientLifecycleMode::Auto {
                    preferred_versions: vec![ProtocolVersion::V_2026_07_28],
                    legacy_version: Some(ProtocolVersion::LATEST_WITH_INITIALIZE),
                },
            )
            .await
            .map_err(|error| {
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
    ///
    /// rmcp drives the `input_required` retry loop; each approval form is
    /// answered by the turn's [`ToolApprovalHandler`] through the client's
    /// `HqClientHandler`.
    pub async fn call_tool(&self, name: &str, arguments: Value) -> Result<String> {
        let arguments = match arguments {
            Value::Null => Map::new(),
            Value::Object(arguments) => arguments,
            _ => bail!("MCP tool arguments must be a JSON object"),
        };
        let params = CallToolRequestParams::new(name.to_string()).with_arguments(arguments);

        // rmcp's loop makes `max_rounds` calls, so allow one more call than
        // the number of approval prompts we are willing to show.
        let response = CURRENT_TOOL
            .scope(
                name.to_string(),
                self.service
                    .call_tool_with_mrtr_max_rounds(params, MAX_ELICITATION_ROUNDS + 1),
            )
            .await;

        match response {
            Ok(result) => Ok(format_tool_result(result)),
            Err(ServiceError::InputRequiredRoundsExceeded { .. }) => Ok(format!(
                "Error: this MCP tool did not complete after {MAX_ELICITATION_ROUNDS} approval rounds"
            )),
            Err(ServiceError::UnexpectedResponse) => Ok(
                "Error: the MCP server returned an unsupported response (hq does not support long-running MCP tasks)"
                    .to_string(),
            ),
            Err(error) => Err(anyhow!(error))
                .with_context(|| format!("failed to call MCP tool '{name}'")),
        }
    }
}

/// Maximum number of `input_required` approval rounds for a single tool call.
const MAX_ELICITATION_ROUNDS: usize = 3;

/// Build the client capabilities sent on every request.
fn client_capabilities() -> ClientCapabilities {
    let mut capabilities = ClientCapabilities::default();
    capabilities.elicitation =
        Some(ElicitationCapability::new().with_form(FormElicitationCapability::new()));
    capabilities
}

/// Resolve the display name and icon key for the server from its hostname or
/// short name.
fn server_identity(server: &str, url: &str) -> (String, String) {
    let host = url
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(url)
        .split('/')
        .next()
        .unwrap_or_default();
    let (title, product) = match host {
        "gmailmcp.googleapis.com" => ("Gmail", "gmail"),
        "calendarmcp.googleapis.com" => ("Google Calendar", "calendar"),
        "drivemcp.googleapis.com" => ("Google Drive", "drive"),
        "docsmcp.googleapis.com" => ("Google Docs", "docs"),
        "sheetsmcp.googleapis.com" => ("Google Sheets", "sheets"),
        "slidesmcp.googleapis.com" => ("Google Slides", "slides"),
        "chatmcp.googleapis.com" => ("Google Chat", "chat"),
        "people.googleapis.com" => ("Google Contacts", "contacts"),
        "tasksmcp.googleapis.com" => ("Google Tasks", "tasks"),
        "workspacemcp.googleapis.com" => ("Google Workspace", "workspace"),
        _ => match server {
            "gmail" => ("Gmail", "gmail"),
            other => (other, other),
        },
    };
    (title.to_string(), product.to_string())
}

/// rmcp client handler bound to one chat turn's approval handler.
///
/// rmcp invokes [`ClientHandler::create_elicitation`] from the `tools/call`
/// future, so it runs inline in the caller's task and sees the `CURRENT_TOOL`
/// task-local set by [`McpClient::call_tool`].
struct HqClientHandler {
    config: ClientConfig,
    title: String,
    product: String,
    approval: Option<Arc<dyn ToolApprovalHandler>>,
}

impl HqClientHandler {
    /// Answer one `elicitation/create` request through the turn's approval
    /// handler.
    async fn answer_elicitation(&self, params: ElicitRequestParams) -> ElicitResult {
        let ElicitRequestParams::FormElicitationParams {
            message,
            requested_schema,
            ..
        } = params
        else {
            // URL-mode elicitation needs a browser flow hq does not implement.
            return ElicitResult::new(ElicitationAction::Decline);
        };

        let Some(form) = form_elicitation(&message, &requested_schema) else {
            tracing::warn!(
                "MCP server '{}' requested a form elicitation without a selectable choice; declining",
                self.title
            );
            return ElicitResult::new(ElicitationAction::Decline);
        };

        let tool = CURRENT_TOOL.try_with(Clone::clone).unwrap_or_default();
        let response = match &self.approval {
            Some(handler) => {
                handler
                    .request_elicitation(ElicitationRequest {
                        server: self.title.clone(),
                        product: self.product.clone(),
                        tool,
                        message: message.clone(),
                        title: form.title.clone(),
                        choices: form.choices.clone(),
                    })
                    .await
            }
            None => {
                tracing::warn!(
                    "MCP server '{}' requested user approval, but no approval handler is available",
                    self.title
                );
                ElicitationResponse::Cancelled
            }
        };

        match response {
            ElicitationResponse::Choice(choice)
                if form.choices.iter().any(|c| c.value == choice) =>
            {
                let mut content = Map::new();
                content.insert(form.field, Value::String(choice));
                ElicitResult::new(ElicitationAction::Accept).with_content(Value::Object(content))
            }
            ElicitationResponse::Choice(_) => {
                tracing::warn!(
                    "MCP server '{}' elicitation returned a choice the server did not offer; declining",
                    self.title
                );
                ElicitResult::new(ElicitationAction::Decline)
            }
            ElicitationResponse::Cancelled => ElicitResult::new(ElicitationAction::Cancel),
        }
    }
}

#[allow(deprecated)]
impl ClientHandler for HqClientHandler {
    fn get_info(&self) -> ClientConfig {
        self.config.clone()
    }

    async fn create_elicitation(
        &self,
        request: ElicitRequestParams,
        _context: RequestContext<RoleClient>,
    ) -> Result<ElicitResult, ErrorData> {
        Ok(self.answer_elicitation(request).await)
    }

    async fn create_message(
        &self,
        _params: CreateMessageRequestParams,
        _context: RequestContext<RoleClient>,
    ) -> Result<CreateMessageResult, ErrorData> {
        Err(ErrorData::invalid_request(
            "MCP sampling is not supported by hq",
            None,
        ))
    }

    async fn list_roots(
        &self,
        _context: RequestContext<RoleClient>,
    ) -> Result<ListRootsResult, ErrorData> {
        Err(ErrorData::invalid_request(
            "MCP roots are not supported by hq",
            None,
        ))
    }
}

/// The parts of a form elicitation that the approval UI renders.
struct FormElicitation {
    field: String,
    title: String,
    choices: Vec<ElicitationChoice>,
}

/// Extract the decision field, question, and choices from an elicitation
/// schema. Google Workspace servers put them on `approval_choice`.
fn form_elicitation(message: &str, schema: &ElicitationSchema) -> Option<FormElicitation> {
    // Prefer `approval_choice` when it is selectable, otherwise fall back to
    // the first selectable enum property.
    let (field, title, choices) = schema
        .properties
        .get_key_value("approval_choice")
        .and_then(|(name, definition)| {
            enum_choices(definition).map(|(title, choices)| (name, title, choices))
        })
        .or_else(|| {
            schema.properties.iter().find_map(|(name, definition)| {
                enum_choices(definition).map(|(title, choices)| (name, title, choices))
            })
        })?;
    if choices.is_empty() {
        return None;
    }
    // hq only renders the single decision field. If the schema requires any
    // other field, accepting would send an incomplete response.
    if let Some(required) = &schema.required
        && required
            .iter()
            .any(|required_field| required_field != field)
    {
        return None;
    }
    let title = if title.trim().is_empty() {
        schema
            .title
            .as_deref()
            .map(str::trim)
            .filter(|title| !title.is_empty())
            .unwrap_or(message)
            .to_string()
    } else {
        title
    };
    Some(FormElicitation {
        field: field.clone(),
        title,
        choices,
    })
}

/// Extract selectable choices from an enum property. Supports the legacy
/// `enum`/`enumNames` shape Google uses and the `oneOf` titled shape used by
/// other MCP servers.
fn enum_choices(
    definition: &PrimitiveSchemaDefinition,
) -> Option<(String, Vec<ElicitationChoice>)> {
    let PrimitiveSchemaDefinition::Enum(schema) = definition else {
        return None;
    };
    match schema {
        EnumSchema::Legacy(legacy) => Some((
            legacy.title.as_deref().unwrap_or("").to_string(),
            choices_with_labels(&legacy.enum_, legacy.enum_names.as_deref()),
        )),
        EnumSchema::Single(SingleSelectEnumSchema::Untitled(untitled)) => Some((
            untitled.title.as_deref().unwrap_or("").to_string(),
            choices_with_labels(&untitled.enum_, None),
        )),
        EnumSchema::Single(SingleSelectEnumSchema::Titled(titled)) => Some((
            titled.title.as_deref().unwrap_or("").to_string(),
            titled
                .one_of
                .iter()
                .map(|item| ElicitationChoice {
                    value: item.const_.clone(),
                    label: item.title.clone(),
                })
                .collect(),
        )),
        _ => None,
    }
}

fn choices_with_labels(values: &[String], labels: Option<&[String]>) -> Vec<ElicitationChoice> {
    values
        .iter()
        .enumerate()
        .map(|(index, value)| ElicitationChoice {
            value: value.clone(),
            label: labels
                .and_then(|labels| labels.get(index))
                .cloned()
                .unwrap_or_else(|| value.clone()),
        })
        .collect()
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

/// Connects to the Gmail MCP server and caches the pieces that outlive a
/// single chat turn: the OAuth access token, the advertised tool list, and the
/// last connection failure.
///
/// Each chat turn gets its own lazily opened [`McpClient`] so the connection's
/// client handler carries that turn's approval handler.
pub struct McpManager {
    /// `None` when the Gmail MCP env vars are not all configured.
    server: Option<GmailMcpServer>,
    db: Connection,
    cache: Mutex<CacheState>,
}

#[derive(Default)]
struct CacheState {
    token: Option<CachedToken>,
    definitions: Option<CachedDefinitions>,
    last_failure: Option<(Instant, String)>,
}

struct CachedToken {
    access_token: String,
    expires_at: Instant,
}

struct CachedDefinitions {
    definitions: Vec<McpToolDefinition>,
    fetched_at: Instant,
}

/// Refresh the Gmail access token this long before it expires.
const TOKEN_REFRESH_MARGIN: Duration = Duration::from_secs(10 * 60);

/// How long a listed tool set is reused before re-listing.
const DEFINITIONS_TTL: Duration = Duration::from_secs(45 * 60);

/// Bound connecting and listing tools so a down MCP server cannot stall a chat
/// turn. Covers rmcp's 10-second `server/discover` probe plus a legacy
/// `initialize` handshake.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

/// Don't hammer a down MCP server on every chat turn.
const FAILURE_BACKOFF: Duration = Duration::from_secs(60);

/// Bound each MCP HTTP request (one MRTR round) so a stuck server cannot hang
/// a chat turn. The user's approval wait between rounds is not bounded.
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

    /// Resolve the Gmail MCP tools for one chat turn.
    ///
    /// Returns no tools when the MCP server is not configured. A failed
    /// connection is logged and yields no tools so a transient MCP failure
    /// never breaks a chat turn.
    ///
    /// `approval` receives server-driven form elicitations. When it is `None`
    /// (background loops, evals), elicitation prompts are cancelled and the
    /// server denies the action.
    pub async fn tools(
        self: &Arc<Self>,
        approval: Option<Arc<dyn ToolApprovalHandler>>,
    ) -> Vec<BoxedToolCall> {
        if self.server.is_none() {
            return Vec::new();
        }

        let session = Arc::new(McpSession {
            manager: Arc::clone(self),
            approval,
            client: OnceCell::new(),
        });

        let definitions = match self.definitions(&session).await {
            Ok(definitions) => definitions,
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
            .map(|definition| Box::new(McpTool::new(session.clone(), definition)) as BoxedToolCall)
            .collect()
    }

    /// The cached tool definitions, listing them through the turn's session
    /// when the cache is cold or stale.
    async fn definitions(&self, session: &McpSession) -> Result<Vec<McpToolDefinition>> {
        {
            let cache = self.cache.lock().await;
            if let Some(cached) = &cache.definitions
                && cached.fetched_at.elapsed() < DEFINITIONS_TTL
            {
                return Ok(cached.definitions.clone());
            }
        }

        let client = session.client().await?;
        let definitions = match tokio::time::timeout(CONNECT_TIMEOUT, client.list_tools()).await {
            Ok(result) => result?,
            Err(_) => bail!(
                "timed out listing tools from MCP server '{}'",
                GmailMcpServer::NAME
            ),
        };
        let mut cache = self.cache.lock().await;
        cache.definitions = Some(CachedDefinitions {
            definitions: definitions.clone(),
            fetched_at: Instant::now(),
        });
        Ok(definitions)
    }

    /// Open a connection for `approval`'s chat turn.
    async fn connect(&self, approval: Option<Arc<dyn ToolApprovalHandler>>) -> Result<McpClient> {
        let Some(server) = self.server.as_ref() else {
            bail!("Gmail MCP is not configured");
        };
        if let Some(error) = self.backoff_error().await {
            bail!("{error}");
        }

        let result = tokio::time::timeout(CONNECT_TIMEOUT, async {
            let token = self.access_token().await?;
            McpClient::connect(
                GmailMcpServer::NAME,
                McpTransport::StreamableHttp {
                    url: server.url.clone(),
                    auth_token: Some(token),
                },
                approval,
            )
            .await
        })
        .await;

        match result {
            Ok(Ok(client)) => {
                self.cache.lock().await.last_failure = None;
                Ok(client)
            }
            Ok(Err(error)) => {
                self.record_failure(&error).await;
                Err(error)
            }
            Err(_) => {
                let error = anyhow!(
                    "timed out connecting to MCP server '{}'",
                    GmailMcpServer::NAME
                );
                self.record_failure(&error).await;
                Err(error)
            }
        }
    }

    /// The cached OAuth access token, refreshing it when it is missing or
    /// close to expiry.
    async fn access_token(&self) -> Result<String> {
        {
            let cache = self.cache.lock().await;
            if let Some(token) = &cache.token
                && Instant::now() < token.expires_at
            {
                return Ok(token.access_token.clone());
            }
        }

        let Some(server) = self.server.as_ref() else {
            bail!("Gmail MCP is not configured");
        };
        let refresh_token = find_gmail_mcp_refresh_token(&self.db).await?;
        let token =
            refresh_access_token(&server.client_id, &server.client_secret, &refresh_token).await?;
        let expires_at = Instant::now()
            + Duration::from_secs(token.expires_in).saturating_sub(TOKEN_REFRESH_MARGIN);
        let access_token = token.access_token;
        self.cache.lock().await.token = Some(CachedToken {
            access_token: access_token.clone(),
            expires_at,
        });
        Ok(access_token)
    }

    /// The error to report while a recent connection failure is still within
    /// [`FAILURE_BACKOFF`].
    async fn backoff_error(&self) -> Option<String> {
        let cache = self.cache.lock().await;
        cache.last_failure.as_ref().and_then(|(failed_at, error)| {
            (failed_at.elapsed() < FAILURE_BACKOFF).then(|| {
                format!(
                    "MCP server '{}' is unavailable (last attempt failed: {error})",
                    GmailMcpServer::NAME
                )
            })
        })
    }

    async fn record_failure(&self, error: &anyhow::Error) {
        self.cache.lock().await.last_failure = Some((Instant::now(), format!("{error:#}")));
    }
}

/// One chat turn's lazily connected MCP client.
///
/// Every MCP tool offered in the turn shares this session so they reuse a
/// single connection, and the connection is bound to the turn's approval
/// handler. The connection opens on the first MCP tool call, so a turn that
/// never calls an MCP tool pays nothing.
pub(crate) struct McpSession {
    manager: Arc<McpManager>,
    approval: Option<Arc<dyn ToolApprovalHandler>>,
    client: OnceCell<McpClient>,
}

impl McpSession {
    fn server_name(&self) -> &'static str {
        GmailMcpServer::NAME
    }

    async fn client(&self) -> Result<&McpClient> {
        self.client
            .get_or_try_init(|| self.manager.connect(self.approval.clone()))
            .await
    }

    async fn call_tool(&self, name: &str, arguments: Value) -> Result<String> {
        let client = self.client().await?;
        client.call_tool(name, arguments).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rmcp::model::CallToolResult;
    use serde_json::json;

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
    fn keeps_non_text_content_as_json() {
        let image = ContentBlock::image("abc", "image/png");
        let result = CallToolResult::success(vec![image]);
        let output = format_tool_result(result);
        assert!(output.contains("\"type\":\"image\""));
        assert!(output.contains("\"data\":\"abc\""));
    }

    #[test]
    fn falls_back_to_structured_content() {
        let mut result = CallToolResult::success(Vec::new());
        result.structured_content = Some(json!({ "ok": true }));
        assert_eq!(format_tool_result(result), "{\n  \"ok\": true\n}");
    }

    #[test]
    fn maps_google_hosts_to_product_identities() {
        assert_eq!(
            server_identity("gmail", "https://gmailmcp.googleapis.com/mcp/v1"),
            ("Gmail".to_string(), "gmail".to_string())
        );
        assert_eq!(
            server_identity("calendar", "https://calendarmcp.googleapis.com/mcp/v1"),
            ("Google Calendar".to_string(), "calendar".to_string())
        );
        assert_eq!(
            server_identity("custom", "https://example.com/mcp"),
            ("custom".to_string(), "custom".to_string())
        );
    }

    #[test]
    fn advertises_form_elicitation_capability() {
        let capabilities = client_capabilities();
        let value = serde_json::to_value(&capabilities).unwrap();
        assert_eq!(value["elicitation"], json!({ "form": {} }));
    }

    fn google_elicitation_params() -> ElicitRequestParams {
        serde_json::from_value(json!({
            "mode": "form",
            "message": "**Architecture Review**  \nTue, Oct 20 · 10:00 - 10:30 AM PDT",
            "requestedSchema": {
                "type": "object",
                "required": ["approval_choice"],
                "properties": {
                    "approval_choice": {
                        "type": "string",
                        "title": "Allow hq to use send_message for these recipients?",
                        "enum": [
                            "ALLOW_ONCE",
                            "ALLOW_AUDIENCE_ALWAYS",
                            "ALLOW_TOOL_ALWAYS",
                            "DENY_ONCE"
                        ],
                        "enumNames": [
                            "Allow once",
                            "Always allow for these recipients",
                            "Always allow this tool",
                            "Don't allow"
                        ]
                    }
                }
            }
        }))
        .expect("valid form elicitation params")
    }

    #[test]
    fn extracts_google_form_elicitation() {
        let ElicitRequestParams::FormElicitationParams {
            message,
            requested_schema,
            ..
        } = google_elicitation_params()
        else {
            panic!("expected a form elicitation");
        };

        let form = form_elicitation(&message, &requested_schema).expect("renderable form");
        assert_eq!(form.field, "approval_choice");
        assert_eq!(
            form.title,
            "Allow hq to use send_message for these recipients?"
        );
        assert_eq!(form.choices.len(), 4);
        assert_eq!(form.choices[0].value, "ALLOW_ONCE");
        assert_eq!(form.choices[0].label, "Allow once");
        assert_eq!(form.choices[3].value, "DENY_ONCE");
        assert_eq!(form.choices[3].label, "Don't allow");
    }

    #[test]
    fn extracts_one_of_titled_elicitation_choices() {
        let schema: ElicitationSchema = serde_json::from_value(json!({
            "type": "object",
            "properties": {
                "decision": {
                    "type": "string",
                    "title": "Proceed?",
                    "oneOf": [
                        { "const": "ALLOW_ONCE", "title": "Allow once" },
                        { "const": "DENY_ONCE", "title": "Don't allow" }
                    ]
                }
            }
        }))
        .expect("valid elicitation schema");

        let form = form_elicitation("message", &schema).expect("renderable form");
        assert_eq!(form.field, "decision");
        assert_eq!(form.title, "Proceed?");
        assert_eq!(form.choices[0].value, "ALLOW_ONCE");
        assert_eq!(form.choices[0].label, "Allow once");
        assert_eq!(form.choices[1].value, "DENY_ONCE");
        assert_eq!(form.choices[1].label, "Don't allow");
    }

    #[test]
    fn falls_back_when_approval_choice_is_not_an_enum() {
        let schema: ElicitationSchema = serde_json::from_value(json!({
            "type": "object",
            "properties": {
                "approval_choice": { "type": "boolean" },
                "decision": {
                    "type": "string",
                    "oneOf": [
                        { "const": "ALLOW_ONCE", "title": "Allow once" },
                        { "const": "DENY_ONCE", "title": "Don't allow" }
                    ]
                }
            }
        }))
        .expect("valid elicitation schema");

        let form = form_elicitation("message", &schema).expect("renderable form");
        assert_eq!(form.field, "decision");
        assert_eq!(form.choices.len(), 2);
    }

    #[test]
    fn declines_a_form_with_other_required_fields() {
        let schema: ElicitationSchema = serde_json::from_value(json!({
            "type": "object",
            "required": ["approval_choice", "reason"],
            "properties": {
                "approval_choice": {
                    "type": "string",
                    "enum": ["ALLOW_ONCE", "DENY_ONCE"],
                    "enumNames": ["Allow once", "Don't allow"]
                },
                "reason": { "type": "string" }
            }
        }))
        .expect("valid elicitation schema");

        assert!(form_elicitation("message", &schema).is_none());
    }

    struct ChoiceHandler(ElicitationResponse);

    #[async_trait::async_trait]
    impl ToolApprovalHandler for ChoiceHandler {
        async fn request_approval(
            &self,
            request: crate::ai::chat::ToolApprovalRequest,
        ) -> crate::ai::chat::ToolApproval {
            crate::ai::chat::ToolApproval::deny_all(&request.tool_calls)
        }

        async fn request_elicitation(&self, request: ElicitationRequest) -> ElicitationResponse {
            assert_eq!(request.server, "Gmail");
            assert_eq!(request.product, "gmail");
            assert_eq!(request.tool, "send_message");
            assert_eq!(request.choices.len(), 4);
            self.0.clone()
        }
    }

    fn client_handler(approval: Option<Arc<dyn ToolApprovalHandler>>) -> HqClientHandler {
        HqClientHandler {
            config: ClientConfig::default(),
            title: "Gmail".to_string(),
            product: "gmail".to_string(),
            approval,
        }
    }

    #[tokio::test]
    async fn accepts_the_selected_choice() {
        let handler = client_handler(Some(Arc::new(ChoiceHandler(ElicitationResponse::Choice(
            "ALLOW_ONCE".to_string(),
        )))));
        let result = CURRENT_TOOL
            .scope(
                "send_message".to_string(),
                handler.answer_elicitation(google_elicitation_params()),
            )
            .await;

        assert_eq!(
            serde_json::to_value(&result).unwrap(),
            json!({
                "action": "accept",
                "content": { "approval_choice": "ALLOW_ONCE" }
            })
        );
    }

    #[tokio::test]
    async fn sends_cancel_when_the_prompt_is_cancelled() {
        let handler = client_handler(Some(Arc::new(ChoiceHandler(
            ElicitationResponse::Cancelled,
        ))));
        let result = CURRENT_TOOL
            .scope(
                "send_message".to_string(),
                handler.answer_elicitation(google_elicitation_params()),
            )
            .await;

        assert_eq!(
            serde_json::to_value(&result).unwrap(),
            json!({ "action": "cancel" })
        );
    }

    #[tokio::test]
    async fn cancels_when_no_approval_handler_is_available() {
        let handler = client_handler(None);
        let result = CURRENT_TOOL
            .scope(
                "send_message".to_string(),
                handler.answer_elicitation(google_elicitation_params()),
            )
            .await;

        assert_eq!(
            serde_json::to_value(&result).unwrap(),
            json!({ "action": "cancel" })
        );
    }
}
