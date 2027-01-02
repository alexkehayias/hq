//! End-to-end test for the MCP form elicitation retry flow.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{Value, json};

use hq::ai::chat::{
    ElicitationRequest, ElicitationResponse, ToolApproval, ToolApprovalHandler, ToolApprovalRequest,
};
use hq::mcp::{McpClient, McpTransport};

#[derive(Clone, Default)]
struct MockState {
    requests: Arc<Mutex<Vec<Value>>>,
}

fn input_required_result() -> Value {
    json!({
        "resultType": "input_required",
        "inputRequests": {
            "approval_choice": {
                "method": "elicitation/create",
                "params": {
                    "mode": "form",
                    "message": "**Architecture Review**",
                    "requestedSchema": {
                        "type": "object",
                        "required": ["approval_choice"],
                        "properties": {
                            "approval_choice": {
                                "type": "string",
                                "title": "Allow hq to use send_message?",
                                "enum": ["ALLOW_ONCE", "DENY_ONCE"],
                                "enumNames": ["Allow once", "Don't allow"]
                            }
                        }
                    }
                }
            }
        },
        "requestState": "opaque-state"
    })
}

async fn mcp_handler(State(state): State<MockState>, headers: HeaderMap, body: String) -> Response {
    let request: Value = serde_json::from_str(&body).expect("valid JSON-RPC request");
    let method = request["method"].as_str().unwrap_or_default().to_string();
    let id = request["id"].clone();

    state.requests.lock().unwrap().push(json!({
        "method": method,
        "params": request["params"].clone(),
        "protocol_version": headers
            .get("mcp-protocol-version")
            .and_then(|value| value.to_str().ok()),
        "authorization": headers
            .get("authorization")
            .and_then(|value| value.to_str().ok()),
    }));

    match method.as_str() {
        "server/discover" => Json(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "resultType": "complete",
                "supportedVersions": ["2026-07-28"],
                "capabilities": { "tools": {} },
                "ttlMs": 0,
                "cacheScope": "private",
                "_meta": {
                    "io.modelcontextprotocol/serverInfo": {
                        "name": "Gmail MCP",
                        "version": "1.0"
                    }
                }
            }
        }))
        .into_response(),
        "tools/list" => Json(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "resultType": "complete",
                "tools": []
            }
        }))
        .into_response(),
        "tools/call" => {
            if let Some(responses) = request["params"].get("inputResponses") {
                let action = responses["approval_choice"]["action"]
                    .as_str()
                    .unwrap_or_default();
                if action == "accept" {
                    Json(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "resultType": "complete",
                            "content": [{ "type": "text", "text": "sent" }],
                            "isError": false
                        }
                    }))
                    .into_response()
                } else {
                    Json(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "resultType": "complete",
                            "content": [{
                                "type": "text",
                                "text": "Action canceled. The user declined the confirmation request."
                            }],
                            "isError": true
                        }
                    }))
                    .into_response()
                }
            } else {
                Json(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": input_required_result()
                }))
                .into_response()
            }
        }
        _ => StatusCode::ACCEPTED.into_response(),
    }
}

struct AllowOnceHandler;

#[async_trait]
impl ToolApprovalHandler for AllowOnceHandler {
    async fn request_approval(&self, request: ToolApprovalRequest) -> ToolApproval {
        ToolApproval::deny_all(&request.tool_calls)
    }

    async fn request_elicitation(&self, request: ElicitationRequest) -> ElicitationResponse {
        assert_eq!(request.server, "Gmail");
        assert_eq!(request.tool, "send_message");
        assert_eq!(request.title, "Allow hq to use send_message?");
        assert_eq!(request.choices.len(), 2);
        assert_eq!(request.choices[0].value, "ALLOW_ONCE");
        assert_eq!(request.choices[1].label, "Don't allow");
        ElicitationResponse::Choice("ALLOW_ONCE".to_string())
    }
}

struct CancelHandler;

#[async_trait]
impl ToolApprovalHandler for CancelHandler {
    async fn request_approval(&self, request: ToolApprovalRequest) -> ToolApproval {
        ToolApproval::deny_all(&request.tool_calls)
    }

    async fn request_elicitation(&self, _request: ElicitationRequest) -> ElicitationResponse {
        ElicitationResponse::Cancelled
    }
}

async fn spawn_mock_server() -> (MockState, String, tokio::task::JoinHandle<()>) {
    let state = MockState::default();
    let app = Router::new()
        .route("/mcp", post(mcp_handler))
        .with_state(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock server");
    let address = listener.local_addr().expect("local addr");
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve mock server");
    });
    (state, format!("http://{address}/mcp"), server)
}

#[tokio::test]
async fn discovers_and_retries_after_form_elicitation() {
    let (state, url, server) = spawn_mock_server().await;

    let client = McpClient::connect(
        "gmail",
        McpTransport::StreamableHttp {
            url,
            auth_token: Some("test-token".to_string()),
        },
    )
    .await
    .expect("connect to mock MCP server");

    let tools = client.list_tools().await.expect("list tools");
    assert!(tools.is_empty());

    let arguments = json!({
        "to": "dana@example.com",
        "body": "hello"
    });
    let output = client
        .call_tool("send_message", arguments.clone(), Some(&AllowOnceHandler))
        .await
        .expect("call tool");
    assert_eq!(output, "sent");

    let requests = state.requests.lock().unwrap().clone();

    let discover = requests
        .iter()
        .find(|request| request["method"] == "server/discover")
        .expect("discover request");
    assert_eq!(discover["protocol_version"], "2026-07-28");
    assert_eq!(discover["authorization"], "Bearer test-token");
    assert_eq!(
        discover["params"]["_meta"]["io.modelcontextprotocol/protocolVersion"],
        "2026-07-28"
    );
    assert_eq!(
        discover["params"]["_meta"]["io.modelcontextprotocol/clientInfo"]["name"],
        "hq"
    );
    assert_eq!(
        discover["params"]["_meta"]["io.modelcontextprotocol/clientCapabilities"]["elicitation"]["form"],
        json!({})
    );

    let list_tools = requests
        .iter()
        .find(|request| request["method"] == "tools/list")
        .expect("tools/list request");
    assert_eq!(
        list_tools["params"]["_meta"]["io.modelcontextprotocol/clientCapabilities"]["elicitation"]
            ["form"],
        json!({})
    );

    let calls: Vec<&Value> = requests
        .iter()
        .filter(|request| request["method"] == "tools/call")
        .collect();
    assert_eq!(calls.len(), 2, "expected initial call and one retry");

    let initial = calls[0];
    assert_eq!(initial["params"]["name"], "send_message");
    assert_eq!(initial["params"]["arguments"], arguments);
    assert!(initial["params"].get("requestState").is_none());
    assert_eq!(
        initial["params"]["_meta"]["io.modelcontextprotocol/clientCapabilities"]["elicitation"]["form"],
        json!({})
    );

    let retry = calls[1];
    assert_eq!(retry["params"]["name"], "send_message");
    assert_eq!(retry["params"]["arguments"], arguments);
    assert_eq!(retry["params"]["requestState"], "opaque-state");
    assert_eq!(
        retry["params"]["inputResponses"]["approval_choice"],
        json!({
            "action": "accept",
            "content": { "approval_choice": "ALLOW_ONCE" }
        })
    );

    server.abort();
}

#[tokio::test]
async fn cancelling_the_prompt_returns_the_denial_to_the_model() {
    let (state, url, server) = spawn_mock_server().await;

    let client = McpClient::connect(
        "gmail",
        McpTransport::StreamableHttp {
            url,
            auth_token: Some("test-token".to_string()),
        },
    )
    .await
    .expect("connect to mock MCP server");

    let output = client
        .call_tool("send_message", json!({}), Some(&CancelHandler))
        .await
        .expect("call tool");
    assert_eq!(
        output,
        "Error: Action canceled. The user declined the confirmation request."
    );

    let requests = state.requests.lock().unwrap().clone();
    let retry = requests
        .iter()
        .filter(|request| request["method"] == "tools/call")
        .nth(1)
        .expect("retry request");
    assert_eq!(
        retry["params"]["inputResponses"]["approval_choice"],
        json!({ "action": "cancel" })
    );

    server.abort();
}
