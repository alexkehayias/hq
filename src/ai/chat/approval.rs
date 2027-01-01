//! User approval for tool calls that middleware flags as risky.
//!
//! Middleware can return [`MiddlewareAction::RequestApproval`] instead of
//! hard-rejecting a batch of tool calls. When an approval handler is
//! configured, the chat loop pauses inside the handler until the user
//! answers; without one (background loops, evals) the request falls back to
//! the middleware's rejection messages.
//!
//! [`MiddlewareAction::RequestApproval`]: super::middleware::MiddlewareAction::RequestApproval

use std::collections::HashMap;

use async_trait::async_trait;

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

/// Asks the user whether pending tool calls may run.
///
/// The chat loop awaits this call, so it stays paused until the handler
/// returns. Implementations that cannot reach a user should return
/// [`ToolApproval::deny_all`]; leaving the handler unset is equivalent and
/// keeps the middleware's original hard-rejection behavior.
#[async_trait]
pub trait ToolApprovalHandler: Send + Sync {
    async fn request_approval(&self, request: ToolApprovalRequest) -> ToolApproval;
}
