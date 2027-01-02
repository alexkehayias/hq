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
//! to approve sensitive calls. [`McpClient::call_tool`] declares the form
//! elicitation capability, drives the `input_required` retry loop, and routes
//! each approval form through the same [`ToolApprovalHandler`] used for
//! middleware tool-call approvals. See
//! <https://developers.google.com/workspace/guides/mcp-elicitation>.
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
use rmcp::RoleClient;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ClientCapabilities, ClientConfig,
    ContentBlock, ElicitRequestParams, ElicitResult, ElicitationAction, ElicitationCapability,
    ElicitationSchema, EnumSchema, FormElicitationCapability, Implementation, InputRequest,
    InputRequiredResult, InputResponses, PrimitiveSchemaDefinition, ProtocolVersion,
    SingleSelectEnumSchema,
};
use rmcp::service::{ClientLifecycleMode, ClientServiceExt, RunningService};
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use serde_json::{Map, Value};
use tokio::sync::Mutex;
use tokio_rusqlite::Connection;

use crate::ai::chat::{
    ElicitationChoice, ElicitationRequest, ElicitationResponse, ToolApprovalHandler,
};
use crate::core::AppConfig;
use crate::google::oauth::{find_gmail_mcp_refresh_token, refresh_access_token};
use crate::openai::BoxedToolCall;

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
    title: String,
    service: Arc<RunningService<RoleClient, ClientConfig>>,
}

impl McpClient {
    /// Connect and initialize an MCP server.
    pub async fn connect(server: impl Into<String>, transport: McpTransport) -> Result<Self> {
        let server = server.into();
        let McpTransport::StreamableHttp { url, auth_token } = transport;
        let title = server_title(&server, &url);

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
        let transport =
            StreamableHttpClientTransport::with_client(reqwest::Client::default(), config);
        // Google Workspace MCP servers are stateless: they advertise protocol
        // 2026-07-28 through `server/discover`, and per-request `_meta`
        // carries the client capabilities. Fall back to the newest `initialize`
        // handshake for servers that predate discovery.
        let service = client_info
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
            title,
            service: Arc::new(service),
        })
    }

    /// The configured server name.
    pub fn server(&self) -> &str {
        &self.server
    }

    /// The human-readable product name shown in approval prompts.
    pub fn title(&self) -> &str {
        &self.title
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
    /// When the server pauses for form elicitation, the form is shown to the
    /// user through `approval` and the call is retried with the chosen value
    /// and the server's opaque `requestState`.
    pub async fn call_tool(
        &self,
        name: &str,
        arguments: Value,
        approval: Option<&dyn ToolApprovalHandler>,
    ) -> Result<String> {
        let arguments = match arguments {
            Value::Null => Map::new(),
            Value::Object(arguments) => arguments,
            _ => bail!("MCP tool arguments must be a JSON object"),
        };

        let mut params = CallToolRequestParams::new(name.to_string()).with_arguments(arguments);

        for round in 0..=MAX_ELICITATION_ROUNDS {
            let response =
                tokio::time::timeout(CALL_TIMEOUT, self.service.call_tool_once(params.clone()))
                    .await
                    .map_err(|_| anyhow!("timed out calling MCP tool '{name}'"))?
                    .with_context(|| format!("failed to call MCP tool '{name}'"))?;

            match response {
                CallToolResponse::Complete(result) => return Ok(format_tool_result(result)),
                CallToolResponse::InputRequired(result) => {
                    // The loop runs one extra time so the last answered
                    // challenge gets its retry; don't prompt for another round
                    // once the cap is reached.
                    if round == MAX_ELICITATION_ROUNDS {
                        break;
                    }
                    let (responses, request_state) =
                        resolve_input_required(&self.title, name, result, approval).await?;
                    let state_only = responses.is_none();
                    params.input_responses = responses;
                    params.request_state = request_state;
                    // A state-only round has no user prompt; back off briefly
                    // so a misbehaving server can't spin the loop.
                    if state_only {
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                }
                CallToolResponse::Task(_) => {
                    return Ok(
                        "Error: this MCP tool started a long-running task, which hq does not support"
                            .to_string(),
                    );
                }
                _ => {
                    return Ok("Error: the MCP server returned an unsupported response".to_string());
                }
            }
        }

        Ok(format!(
            "Error: this MCP tool did not complete after {MAX_ELICITATION_ROUNDS} approval rounds"
        ))
    }
}

/// Maximum number of `input_required` rounds for a single tool call.
const MAX_ELICITATION_ROUNDS: usize = 3;

/// Build the client capabilities sent on every request.
fn client_capabilities() -> ClientCapabilities {
    let mut capabilities = ClientCapabilities::default();
    capabilities.elicitation =
        Some(ElicitationCapability::new().with_form(FormElicitationCapability::new()));
    capabilities
}

/// Resolve the product name from the server hostname or short name.
fn server_title(server: &str, url: &str) -> String {
    let host = url
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(url)
        .split('/')
        .next()
        .unwrap_or_default();
    match host {
        "gmailmcp.googleapis.com" => "Gmail",
        "calendarmcp.googleapis.com" => "Google Calendar",
        "drivemcp.googleapis.com" => "Google Drive",
        "docsmcp.googleapis.com" => "Google Docs",
        "sheetsmcp.googleapis.com" => "Google Sheets",
        "slidesmcp.googleapis.com" => "Google Slides",
        "chatmcp.googleapis.com" => "Google Chat",
        "people.googleapis.com" => "Google Contacts",
        "tasksmcp.googleapis.com" => "Google Tasks",
        "workspacemcp.googleapis.com" => "Google Workspace",
        _ => match server {
            "gmail" => "Gmail",
            other => other,
        },
    }
    .to_string()
}

/// Turn an `input_required` result into the responses and state for the retry
/// request, asking the user to answer any form elicitations.
async fn resolve_input_required(
    server_title: &str,
    tool: &str,
    result: InputRequiredResult,
    approval: Option<&dyn ToolApprovalHandler>,
) -> Result<(Option<InputResponses>, Option<String>)> {
    let request_state = result.request_state;
    let Some(requests) = result.input_requests else {
        return Ok((None, request_state));
    };
    if requests.is_empty() {
        return Ok((None, request_state));
    }

    let mut responses = InputResponses::new();
    for (key, request) in requests {
        let response = match request {
            InputRequest::Elicitation(elicitation) => {
                elicit_response(server_title, tool, elicitation.params, approval).await?
            }
            InputRequest::CreateMessage(_) => {
                bail!("MCP tool '{tool}' requested sampling input, which hq does not support");
            }
            InputRequest::ListRoots(_) => {
                bail!("MCP tool '{tool}' requested roots input, which hq does not support");
            }
            _ => bail!("MCP tool '{tool}' requested an unsupported input request"),
        };
        responses.insert(key, response);
    }

    Ok((Some(responses), request_state))
}

/// Answer one `elicitation/create` request, returning the serialized
/// [`ElicitResult`] to send back in `inputResponses`.
async fn elicit_response(
    server_title: &str,
    tool: &str,
    params: ElicitRequestParams,
    approval: Option<&dyn ToolApprovalHandler>,
) -> Result<Value> {
    let ElicitRequestParams::FormElicitationParams {
        message,
        requested_schema,
        ..
    } = params
    else {
        // URL-mode elicitation needs a browser flow hq does not implement.
        return Ok(serde_json::to_value(ElicitResult::new(
            ElicitationAction::Decline,
        ))?);
    };

    let Some(form) = form_elicitation(&message, &requested_schema) else {
        tracing::warn!(
            "MCP tool '{tool}' requested a form elicitation without a selectable choice; declining"
        );
        return Ok(serde_json::to_value(ElicitResult::new(
            ElicitationAction::Decline,
        ))?);
    };

    let response = match approval {
        Some(handler) => {
            handler
                .request_elicitation(ElicitationRequest {
                    server: server_title.to_string(),
                    tool: tool.to_string(),
                    message: message.clone(),
                    title: form.title.clone(),
                    field: form.field.clone(),
                    choices: form.choices.clone(),
                })
                .await
        }
        None => {
            tracing::warn!(
                "MCP tool '{tool}' requested user approval, but no approval handler is available"
            );
            ElicitationResponse::Cancelled
        }
    };

    let result = match response {
        ElicitationResponse::Choice(choice) if form.choices.iter().any(|c| c.value == choice) => {
            let mut content = Map::new();
            content.insert(form.field, Value::String(choice));
            ElicitResult::new(ElicitationAction::Accept).with_content(Value::Object(content))
        }
        ElicitationResponse::Choice(_) => {
            tracing::warn!(
                "MCP tool '{tool}' elicitation returned a choice the server did not offer; declining"
            );
            ElicitResult::new(ElicitationAction::Decline)
        }
        ElicitationResponse::Cancelled => ElicitResult::new(ElicitationAction::Cancel),
    };
    Ok(serde_json::to_value(result)?)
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
    let (field, definition) = schema
        .properties
        .get_key_value("approval_choice")
        .or_else(|| {
            schema
                .properties
                .iter()
                .find(|(_, definition)| enum_choices(definition).is_some())
        })?;
    let (title, choices) = enum_choices(definition)?;
    if choices.is_empty() {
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
    ///
    /// `approval` receives server-driven form elicitations. When it is `None`
    /// (background loops, evals), elicitation prompts are cancelled and the
    /// server denies the action.
    pub async fn tools(
        &self,
        approval: Option<Arc<dyn ToolApprovalHandler>>,
    ) -> Vec<BoxedToolCall> {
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
            .map(|definition| {
                Box::new(McpTool::new(client.clone(), definition, approval.clone()))
                    as BoxedToolCall
            })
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
    fn falls_back_to_structured_content() {
        let mut result = CallToolResult::success(Vec::new());
        result.structured_content = Some(json!({ "ok": true }));
        assert_eq!(format_tool_result(result), "{\n  \"ok\": true\n}");
    }

    #[test]
    fn keeps_non_text_content_as_json() {
        let result = CallToolResult::success(vec![ContentBlock::image("abc", "image/png")]);
        let output = format_tool_result(result);
        assert!(output.contains("\"type\":\"image\""));
        assert!(output.contains("\"data\":\"abc\""));
    }

    #[test]
    fn maps_google_hosts_to_product_names() {
        assert_eq!(
            server_title("gmail", "https://gmailmcp.googleapis.com/mcp/v1"),
            "Gmail"
        );
        assert_eq!(
            server_title("calendar", "https://calendarmcp.googleapis.com/mcp/v1"),
            "Google Calendar"
        );
        assert_eq!(server_title("custom", "https://example.com/mcp"), "custom");
    }

    #[test]
    fn advertises_form_elicitation_capability() {
        let capabilities = client_capabilities();
        let value = serde_json::to_value(&capabilities).unwrap();
        assert_eq!(value["elicitation"], json!({ "form": {} }));
    }

    fn google_elicitation_result() -> InputRequiredResult {
        let value = json!({
            "resultType": "input_required",
            "inputRequests": {
                "approval_choice": {
                    "method": "elicitation/create",
                    "params": {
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
                    }
                }
            },
            "requestState": "{\"elicitationId\":\"abc\",\"requestBinding\":\"def\"}"
        });
        serde_json::from_value(value).expect("valid input_required result")
    }

    #[test]
    fn extracts_google_form_elicitation() {
        let result = google_elicitation_result();
        let requests = result.input_requests.expect("input requests");
        let InputRequest::Elicitation(request) = requests
            .get("approval_choice")
            .expect("approval_choice request")
        else {
            panic!("expected an elicitation request");
        };
        let ElicitRequestParams::FormElicitationParams {
            message,
            requested_schema,
            ..
        } = &request.params
        else {
            panic!("expected a form elicitation");
        };

        let form = form_elicitation(message, requested_schema).expect("renderable form");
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
            assert_eq!(request.tool, "send_message");
            assert_eq!(request.field, "approval_choice");
            assert_eq!(request.choices.len(), 4);
            self.0.clone()
        }
    }

    #[tokio::test]
    async fn accepts_the_selected_choice_on_retry() {
        let result = google_elicitation_result();
        let handler = ChoiceHandler(ElicitationResponse::Choice("ALLOW_ONCE".to_string()));
        let (responses, state) =
            resolve_input_required("Gmail", "send_message", result, Some(&handler))
                .await
                .expect("resolve input required");

        assert_eq!(
            state.as_deref(),
            Some("{\"elicitationId\":\"abc\",\"requestBinding\":\"def\"}")
        );
        let responses = responses.expect("input responses");
        assert_eq!(
            responses.get("approval_choice").unwrap()["action"],
            json!("accept")
        );
        assert_eq!(
            responses.get("approval_choice").unwrap()["content"]["approval_choice"],
            json!("ALLOW_ONCE")
        );
    }

    #[tokio::test]
    async fn sends_cancel_when_the_prompt_is_cancelled() {
        let result = google_elicitation_result();
        let handler = ChoiceHandler(ElicitationResponse::Cancelled);
        let (responses, _) =
            resolve_input_required("Gmail", "send_message", result, Some(&handler))
                .await
                .expect("resolve input required");
        let responses = responses.expect("input responses");
        assert_eq!(
            responses.get("approval_choice").unwrap()["action"],
            json!("cancel")
        );
    }

    #[tokio::test]
    async fn cancels_when_no_approval_handler_is_available() {
        let result = google_elicitation_result();
        let (responses, _) = resolve_input_required("Gmail", "send_message", result, None)
            .await
            .expect("resolve input required");
        let responses = responses.expect("input responses");
        assert_eq!(
            responses.get("approval_choice").unwrap()["action"],
            json!("cancel")
        );
    }
}
