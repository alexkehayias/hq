//! User approval for tool calls that middleware flags as risky.
//!
//! Middleware can return [`MiddlewareAction::RequestApproval`] instead of
//! hard-rejecting a batch of tool calls. When an approval handler is
//! configured, the chat loop pauses inside the handler until the user
//! answers; without one (background loops, evals) the request falls back to
//! the middleware's rejection messages.
//!
//! [`MiddlewareAction::RequestApproval`]: super::middleware::MiddlewareAction::RequestApproval

use async_trait::async_trait;

use crate::openai::FunctionCall;

/// A batch of tool calls that middleware wants the user to approve before
/// they run.
#[derive(Debug, Clone)]
pub struct ToolApprovalRequest {
    /// The pending tool calls. The whole batch runs if approved.
    pub tool_calls: Vec<FunctionCall>,
    /// Human-readable explanation of why approval is required.
    pub reason: String,
}

/// The user's answer to a [`ToolApprovalRequest`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolApproval {
    /// Run the pending tool calls.
    Approve,
    /// Return the middleware's rejection messages to the model instead.
    Deny,
}

/// Asks the user whether flagged tool calls may run.
///
/// The chat loop awaits this call, so it stays paused until the handler
/// returns. Implementations that cannot reach a user should return
/// [`ToolApproval::Deny`]; leaving the handler unset is equivalent and keeps
/// the middleware's original hard-rejection behavior.
#[async_trait]
pub trait ToolApprovalHandler: Send + Sync {
    async fn request_approval(&self, request: ToolApprovalRequest) -> ToolApproval;
}
