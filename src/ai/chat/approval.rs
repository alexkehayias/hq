//! User approval for tool calls that middleware flags as risky, and for
//! server-driven MCP form elicitations.
//!
//! Middleware can return [`MiddlewareAction::RequestApproval`] instead of
//! hard-rejecting a batch of tool calls. When an approval handler is
//! configured, the chat loop pauses inside the handler until the user
//! answers; without one (background loops, evals) the request falls back to
//! the middleware's rejection messages.
//!
//! MCP servers can pause a tool call with an `input_required` result and ask
//! the user to confirm an action. MCP tools route that form through the same
//! handler via [`ToolApprovalHandler::request_elicitation`], so both kinds of
//! prompt share the same pause/resume plumbing and UI surface.
//!
//! [`MiddlewareAction::RequestApproval`]: super::middleware::MiddlewareAction::RequestApproval

use std::collections::HashMap;

use async_trait::async_trait;
use serde::Serialize;

use crate::openai::FunctionCall;

/// A batch of tool calls that middleware wants the user to approve before
/// they run.
#[derive(Debug, Clone)]
pub struct ToolApprovalRequest {
    /// The pending tool calls. Each call is approved or denied individually.
    pub tool_calls: Vec<FunctionCall>,
    /// Human-readable explanation of why approval is required.
    pub reason: String,
}

/// The user's answers for a batch of pending tool calls.
///
/// Decisions are keyed by tool call id. A missing decision defaults to deny.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ToolApproval {
    decisions: HashMap<String, bool>,
}

impl ToolApproval {
    pub fn new(decisions: HashMap<String, bool>) -> Self {
        Self { decisions }
    }

    /// Approve every call in `tool_calls`.
    pub fn approve_all(tool_calls: &[FunctionCall]) -> Self {
        Self::new(
            tool_calls
                .iter()
                .map(|call| (call.id.clone(), true))
                .collect(),
        )
    }

    /// Deny every call in `tool_calls`.
    pub fn deny_all(tool_calls: &[FunctionCall]) -> Self {
        Self::new(
            tool_calls
                .iter()
                .map(|call| (call.id.clone(), false))
                .collect(),
        )
    }

    /// Whether `tool_call_id` may run. Missing ids default to deny.
    pub fn is_approved(&self, tool_call_id: &str) -> bool {
        self.decisions.get(tool_call_id).copied().unwrap_or(false)
    }

    /// Raw per-call decisions, keyed by tool call id.
    pub fn decisions(&self) -> &HashMap<String, bool> {
        &self.decisions
    }
}

/// A server-driven form elicitation that must be answered before an MCP tool
/// call can proceed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ElicitationRequest {
    /// Product or server name shown to the user, e.g. `Gmail`.
    pub server: String,
    /// The tool the server wants to run, e.g. `send_message`.
    pub tool: String,
    /// Markdown preview or question supplied by the server.
    pub message: String,
    /// Localized question to display above the choices.
    pub title: String,
    /// Form field the chosen value belongs to, e.g. `approval_choice`.
    pub field: String,
    /// Choices in the order the server returned them.
    pub choices: Vec<ElicitationChoice>,
}

/// One selectable answer in a form elicitation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ElicitationChoice {
    /// Identifier submitted back to the server, e.g. `ALLOW_ONCE`.
    pub value: String,
    /// Human-readable label, e.g. `Allow once`.
    pub label: String,
}

/// The user's answer to a form elicitation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ElicitationResponse {
    /// The user selected one of the offered choice values.
    Choice(String),
    /// The user dismissed the prompt, or no user could be reached.
    Cancelled,
}

/// Asks the user whether pending tool calls may run, and answers server-driven
/// MCP form elicitations.
///
/// The chat loop awaits this call, so it stays paused until the handler
/// returns. Implementations that cannot reach a user should return
/// [`ToolApproval::deny_all`] / [`ElicitationResponse::Cancelled`]; leaving
/// the handler unset is equivalent and keeps the middleware's original
/// hard-rejection behavior.
#[async_trait]
pub trait ToolApprovalHandler: Send + Sync {
    async fn request_approval(&self, request: ToolApprovalRequest) -> ToolApproval;

    /// Ask the user to answer an MCP form elicitation.
    ///
    /// The default declines the prompt so handlers that only support tool-call
    /// approvals don't accidentally approve a server-driven action.
    async fn request_elicitation(&self, request: ElicitationRequest) -> ElicitationResponse {
        let _ = request;
        ElicitationResponse::Cancelled
    }
}
