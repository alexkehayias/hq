//! Pauses a chat turn for user approval of tool calls flagged by middleware,
//! and for server-driven MCP form elicitations.
//!
//! The chat loop awaits [`ApiApprovalHandler::request_approval`] (or an MCP
//! tool awaits [`ApiApprovalHandler::request_elicitation`]), which publishes an
//! `approval_request` event on the session stream and waits for the client to
//! POST an answer. Pending prompts live only in memory, so a server restart
//! drops any unanswered prompt.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock};

use async_trait::async_trait;
use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use serde::Serialize;
use tokio::sync::{mpsc, oneshot};
use uuid::Uuid;

use super::public::ApprovalAnswer;
use super::stream::SessionStream;
use crate::public::ApiError;
use crate::state::AppState;
use hq::ai::chat::{
    ElicitationRequest, ElicitationResponse, ToolApproval, ToolApprovalHandler, ToolApprovalRequest,
};
use hq::openai::FunctionCall;

type SharedState = Arc<RwLock<AppState>>;

/// Called when an approval prompt is raised for a session with no attached
/// client, so the user can be notified on another device.
pub type ApprovalNotifier = Box<dyn Fn(&str) + Send + Sync>;

/// An approval prompt waiting for the client's answer.
pub struct PendingApproval {
    session_id: String,
    responder: oneshot::Sender<ApprovalAnswer>,
}

/// The settled state of an approval prompt, shown to clients replaying the
/// stream.
#[derive(Serialize, Clone, Copy)]
#[serde(rename_all = "snake_case")]
enum ResolvedState {
    Approved,
    Denied,
    Mixed,
    Cancelled,
}

/// The kind-specific body of an `approval_request` stream event.
#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum ApprovalPromptEvent<'a> {
    ToolCalls {
        reason: &'a str,
        tool_calls: &'a [FunctionCall],
    },
    Elicitation {
        elicitation: &'a ElicitationRequest,
    },
}

/// The kind-specific body of an `approval_resolved` stream event.
#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum ApprovalResolvedOutcome<'a> {
    ToolCalls {
        resolved: ResolvedState,
        decisions: HashMap<String, bool>,
    },
    Elicitation {
        resolved: ResolvedState,
        #[serde(skip_serializing_if = "Option::is_none")]
        choice: Option<&'a str>,
        cancelled: bool,
    },
}

#[derive(Serialize)]
struct ApprovalRequestEvent<'a> {
    #[serde(rename = "type")]
    event_type: &'static str,
    id: &'a str,
    #[serde(flatten)]
    prompt: ApprovalPromptEvent<'a>,
}

#[derive(Serialize)]
struct ApprovalResolvedEvent<'a> {
    #[serde(rename = "type")]
    event_type: &'static str,
    id: &'a str,
    #[serde(flatten)]
    outcome: ApprovalResolvedOutcome<'a>,
}

/// Map the resolved decisions for `tool_calls` to the wire shape.
fn decision_map(request: &ToolApprovalRequest, decision: &ToolApproval) -> HashMap<String, bool> {
    request
        .tool_calls
        .iter()
        .map(|call| (call.id.clone(), decision.is_approved(&call.id)))
        .collect()
}

/// Summarize per-call decisions the same way clients display them.
fn decisions_resolution(decisions: &HashMap<String, bool>) -> ResolvedState {
    if !decisions.is_empty() && decisions.values().all(|approved| *approved) {
        ResolvedState::Approved
    } else if decisions.values().all(|approved| !*approved) {
        ResolvedState::Denied
    } else {
        ResolvedState::Mixed
    }
}

/// Classify an elicitation choice by its value prefix. Google Workspace
/// servers use `ALLOW_*` / `DENY_*` values.
fn choice_resolution(choice: &str) -> ResolvedState {
    if choice.starts_with("ALLOW") {
        ResolvedState::Approved
    } else if choice.starts_with("DENY") {
        ResolvedState::Denied
    } else {
        ResolvedState::Cancelled
    }
}

/// In-memory map of approval id -> pending prompt.
pub type ApprovalRegistry = Arc<Mutex<HashMap<String, PendingApproval>>>;

/// Whether `session_id` has an approval or elicitation prompt awaiting an
/// answer.
pub fn has_pending_approval(approvals: &ApprovalRegistry, session_id: &str) -> bool {
    approvals
        .lock()
        .expect("approval registry poisoned")
        .values()
        .any(|pending| pending.session_id == session_id)
}

/// Remove the pending approval for `approval_id` if it belongs to
/// `session_id`.
fn take_pending(
    approvals: &ApprovalRegistry,
    session_id: &str,
    approval_id: &str,
) -> Option<PendingApproval> {
    let mut map = approvals.lock().expect("approval registry poisoned");
    match map.get(approval_id) {
        Some(pending) if pending.session_id == session_id => map.remove(approval_id),
        _ => None,
    }
}

/// Publishes approval prompts to a chat session's stream and waits for the
/// answer.
pub struct ApiApprovalHandler {
    approvals: ApprovalRegistry,
    stream: Arc<SessionStream>,
    notifier: Option<ApprovalNotifier>,
    session_id: String,
    tx: mpsc::UnboundedSender<String>,
}

impl ApiApprovalHandler {
    pub fn new(
        approvals: ApprovalRegistry,
        stream: Arc<SessionStream>,
        notifier: Option<ApprovalNotifier>,
        session_id: String,
        tx: mpsc::UnboundedSender<String>,
    ) -> Self {
        Self {
            approvals,
            stream,
            notifier,
            session_id,
            tx,
        }
    }

    fn insert_pending(&self, id: &str, responder: oneshot::Sender<ApprovalAnswer>) {
        self.approvals
            .lock()
            .expect("approval registry poisoned")
            .insert(
                id.to_string(),
                PendingApproval {
                    session_id: self.session_id.clone(),
                    responder,
                },
            );
    }

    /// Notify the user on their other devices when nobody is watching the
    /// session stream.
    fn notify_if_absent(&self, text: &str) {
        if self.stream.subscriber_count() == 0
            && let Some(notifier) = &self.notifier
        {
            notifier(text);
        }
    }

    /// Publish a prompt event and wait for the client's answer. Returns `None`
    /// when the pending entry was dropped, as a restart or a cancelled turn
    /// would.
    async fn request_answer(
        &self,
        id: &str,
        event: &impl Serialize,
        notification: &str,
    ) -> Option<ApprovalAnswer> {
        let (responder, response) = oneshot::channel();
        self.insert_pending(id, responder);

        // Goes through the model's chunk channel so the prompt is ordered
        // after the tool call it refers to, and is buffered for reconnects.
        self.publish(event);

        // Nobody is watching the session, so they won't see the prompt until
        // they come back. Notify them on their other devices.
        self.notify_if_absent(notification);

        response.await.ok()
    }

    fn publish(&self, event: &impl Serialize) {
        let payload = serde_json::to_string(event).expect("serialize approval event");
        let _ = self.tx.send(payload);
    }
}

#[async_trait]
impl ToolApprovalHandler for ApiApprovalHandler {
    async fn request_approval(&self, request: ToolApprovalRequest) -> ToolApproval {
        let id = Uuid::new_v4().to_string();
        let event = ApprovalRequestEvent {
            event_type: "approval_request",
            id: &id,
            prompt: ApprovalPromptEvent::ToolCalls {
                reason: &request.reason,
                tool_calls: &request.tool_calls,
            },
        };
        let answer = self.request_answer(&id, &event, &request.reason).await;

        let decision = match answer {
            Some(ApprovalAnswer::ToolCalls { decisions, .. }) => ToolApproval::new(decisions),
            _ => ToolApproval::deny_all(&request.tool_calls),
        };

        // Tell clients replaying the stream that the prompt is settled, so a
        // reload doesn't render a stale prompt.
        let decisions = decision_map(&request, &decision);
        let resolved = ApprovalResolvedEvent {
            event_type: "approval_resolved",
            id: &id,
            outcome: ApprovalResolvedOutcome::ToolCalls {
                resolved: decisions_resolution(&decisions),
                decisions,
            },
        };
        self.publish(&resolved);

        decision
    }

    async fn request_elicitation(&self, request: ElicitationRequest) -> ElicitationResponse {
        let id = Uuid::new_v4().to_string();
        let event = ApprovalRequestEvent {
            event_type: "approval_request",
            id: &id,
            prompt: ApprovalPromptEvent::Elicitation {
                elicitation: &request,
            },
        };
        let notification = if request.title.trim().is_empty() {
            &request.message
        } else {
            &request.title
        };
        let answer = self.request_answer(&id, &event, notification).await;

        let response = match answer {
            Some(ApprovalAnswer::Elicitation {
                choice, cancelled, ..
            }) if !cancelled => match choice {
                Some(choice) if !choice.is_empty() => ElicitationResponse::Choice(choice),
                _ => ElicitationResponse::Cancelled,
            },
            _ => ElicitationResponse::Cancelled,
        };

        let resolved = ApprovalResolvedEvent {
            event_type: "approval_resolved",
            id: &id,
            outcome: ApprovalResolvedOutcome::Elicitation {
                resolved: match &response {
                    ElicitationResponse::Choice(choice) => choice_resolution(choice),
                    ElicitationResponse::Cancelled => ResolvedState::Cancelled,
                },
                choice: match &response {
                    ElicitationResponse::Choice(choice) => Some(choice.as_str()),
                    ElicitationResponse::Cancelled => None,
                },
                cancelled: matches!(response, ElicitationResponse::Cancelled),
            },
        };
        self.publish(&resolved);

        response
    }
}

/// Answer a pending approval prompt.
pub async fn answer_approval(
    State(state): State<SharedState>,
    Path(session_id): Path<String>,
    Json(payload): Json<ApprovalAnswer>,
) -> Result<StatusCode, ApiError> {
    let approvals = state
        .read()
        .expect("Unable to read share state")
        .approvals
        .clone();

    let Some(pending) = take_pending(&approvals, &session_id, payload.approval_id()) else {
        return Ok(StatusCode::NOT_FOUND);
    };

    // The receiver is gone if the turn already ended; that's harmless.
    let _ = pending.responder.send(payload);

    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes::chat::stream;
    use hq::ai::chat::ElicitationChoice;
    use hq::openai::{FunctionCall, FunctionCallFn};
    use std::time::Duration;
    use tokio_stream::StreamExt;

    fn test_stream() -> Arc<SessionStream> {
        let registry = stream::ChatStreamRegistry::default();
        stream::register(&registry, "session")
    }

    fn call(id: &str) -> FunctionCall {
        FunctionCall {
            function: FunctionCallFn {
                name: "tool".into(),
                arguments: "{}".into(),
            },
            id: id.into(),
            r#type: "function".into(),
        }
    }

    fn elicitation_request() -> ElicitationRequest {
        ElicitationRequest {
            server: "Gmail".to_string(),
            product: "gmail".to_string(),
            tool: "send_message".to_string(),
            message: "**Architecture Review**".to_string(),
            title: "Allow hq to use send_message for these recipients?".to_string(),
            choices: vec![
                ElicitationChoice {
                    value: "ALLOW_ONCE".to_string(),
                    label: "Allow once".to_string(),
                },
                ElicitationChoice {
                    value: "DENY_ONCE".to_string(),
                    label: "Don't allow".to_string(),
                },
            ],
        }
    }

    fn tool_calls_answer(approval_id: &str, decisions: &[(&str, bool)]) -> ApprovalAnswer {
        ApprovalAnswer::ToolCalls {
            approval_id: approval_id.to_string(),
            decisions: decisions
                .iter()
                .map(|(id, approved)| (id.to_string(), *approved))
                .collect(),
        }
    }

    fn elicitation_answer(
        approval_id: &str,
        choice: Option<&str>,
        cancelled: bool,
    ) -> ApprovalAnswer {
        ApprovalAnswer::Elicitation {
            approval_id: approval_id.to_string(),
            choice: choice.map(str::to_string),
            cancelled,
        }
    }

    #[test]
    fn deserializes_tagged_answers() {
        let tool_calls: ApprovalAnswer = serde_json::from_value(serde_json::json!({
            "kind": "tool_calls",
            "approval_id": "approval-1",
            "decisions": { "call_a": true }
        }))
        .expect("valid tool-call answer");
        assert_eq!(tool_calls.approval_id(), "approval-1");
        assert!(matches!(tool_calls, ApprovalAnswer::ToolCalls { .. }));

        let elicitation: ApprovalAnswer = serde_json::from_value(serde_json::json!({
            "kind": "elicitation",
            "approval_id": "approval-2",
            "choice": "ALLOW_ONCE"
        }))
        .expect("valid elicitation answer");
        assert_eq!(elicitation.approval_id(), "approval-2");
        assert!(matches!(elicitation, ApprovalAnswer::Elicitation { .. }));
    }

    #[test]
    fn serializes_approval_events() {
        let request = ApprovalRequestEvent {
            event_type: "approval_request",
            id: "approval-1",
            prompt: ApprovalPromptEvent::ToolCalls {
                reason: "needs approval",
                tool_calls: &[call("call_a")],
            },
        };
        let value = serde_json::to_value(&request).unwrap();
        assert_eq!(value["type"], "approval_request");
        assert_eq!(value["id"], "approval-1");
        assert_eq!(value["kind"], "tool_calls");
        assert_eq!(value["reason"], "needs approval");
        assert_eq!(value["tool_calls"].as_array().map(Vec::len), Some(1));

        let resolved = ApprovalResolvedEvent {
            event_type: "approval_resolved",
            id: "approval-1",
            outcome: ApprovalResolvedOutcome::Elicitation {
                resolved: ResolvedState::Approved,
                choice: Some("ALLOW_ONCE"),
                cancelled: false,
            },
        };
        let value = serde_json::to_value(&resolved).unwrap();
        assert_eq!(value["type"], "approval_resolved");
        assert_eq!(value["kind"], "elicitation");
        assert_eq!(value["resolved"], "approved");
        assert_eq!(value["choice"], "ALLOW_ONCE");
        assert_eq!(value["cancelled"], false);
    }

    #[tokio::test]
    async fn publishes_request_and_returns_the_answer() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let approvals = ApprovalRegistry::default();
        let handler = ApiApprovalHandler::new(
            approvals.clone(),
            test_stream(),
            None,
            "session".to_string(),
            tx,
        );

        let turn = tokio::spawn(async move {
            handler
                .request_approval(ToolApprovalRequest {
                    tool_calls: vec![call("call_a"), call("call_b")],
                    reason: "needs approval".to_string(),
                })
                .await
        });

        let request: serde_json::Value =
            serde_json::from_str(&rx.recv().await.expect("request event")).unwrap();
        assert_eq!(request["type"], "approval_request");
        assert_eq!(request["kind"], "tool_calls");
        assert_eq!(request["reason"], "needs approval");
        assert_eq!(request["tool_calls"].as_array().map(Vec::len), Some(2));

        let id = request["id"].as_str().expect("approval id").to_string();
        let pending = take_pending(&approvals, "session", &id).expect("pending approval");
        pending
            .responder
            .send(tool_calls_answer(
                &id,
                &[("call_a", true), ("call_b", false)],
            ))
            .expect("answer approval");

        let decision = turn.await.expect("turn task");
        assert!(decision.is_approved("call_a"));
        assert!(!decision.is_approved("call_b"));

        let resolved: serde_json::Value =
            serde_json::from_str(&rx.recv().await.expect("resolved event")).unwrap();
        assert_eq!(resolved["type"], "approval_resolved");
        assert_eq!(resolved["kind"], "tool_calls");
        assert_eq!(resolved["resolved"], "mixed");
        assert_eq!(resolved["decisions"]["call_a"], true);
        assert_eq!(resolved["decisions"]["call_b"], false);
    }

    #[tokio::test]
    async fn publishes_elicitation_and_returns_the_choice() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let approvals = ApprovalRegistry::default();
        let handler = ApiApprovalHandler::new(
            approvals.clone(),
            test_stream(),
            None,
            "session".to_string(),
            tx,
        );

        let turn =
            tokio::spawn(async move { handler.request_elicitation(elicitation_request()).await });

        let request: serde_json::Value =
            serde_json::from_str(&rx.recv().await.expect("request event")).unwrap();
        assert_eq!(request["type"], "approval_request");
        assert_eq!(request["kind"], "elicitation");
        assert_eq!(request["elicitation"]["server"], "Gmail");
        assert_eq!(request["elicitation"]["product"], "gmail");
        assert_eq!(request["elicitation"]["tool"], "send_message");
        assert_eq!(request["elicitation"]["choices"][0]["value"], "ALLOW_ONCE");
        assert_eq!(request["elicitation"]["choices"][0]["label"], "Allow once");

        let id = request["id"].as_str().expect("approval id").to_string();
        let pending = take_pending(&approvals, "session", &id).expect("pending approval");
        pending
            .responder
            .send(elicitation_answer(&id, Some("ALLOW_ONCE"), false))
            .expect("answer elicitation");

        assert_eq!(
            turn.await.expect("turn task"),
            ElicitationResponse::Choice("ALLOW_ONCE".to_string())
        );

        let resolved: serde_json::Value =
            serde_json::from_str(&rx.recv().await.expect("resolved event")).unwrap();
        assert_eq!(resolved["type"], "approval_resolved");
        assert_eq!(resolved["kind"], "elicitation");
        assert_eq!(resolved["resolved"], "approved");
        assert_eq!(resolved["choice"], "ALLOW_ONCE");
        assert_eq!(resolved["cancelled"], false);
    }

    #[tokio::test]
    async fn cancelled_elicitation_returns_cancelled() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let approvals = ApprovalRegistry::default();
        let handler = ApiApprovalHandler::new(
            approvals.clone(),
            test_stream(),
            None,
            "session".to_string(),
            tx,
        );

        let turn =
            tokio::spawn(async move { handler.request_elicitation(elicitation_request()).await });

        let request: serde_json::Value =
            serde_json::from_str(&rx.recv().await.expect("request event")).unwrap();
        let id = request["id"].as_str().expect("approval id").to_string();
        let pending = take_pending(&approvals, "session", &id).expect("pending approval");
        pending
            .responder
            .send(elicitation_answer(&id, None, true))
            .expect("answer elicitation");

        assert_eq!(
            turn.await.expect("turn task"),
            ElicitationResponse::Cancelled
        );

        let resolved: serde_json::Value =
            serde_json::from_str(&rx.recv().await.expect("resolved event")).unwrap();
        assert_eq!(resolved["type"], "approval_resolved");
        assert_eq!(resolved["kind"], "elicitation");
        assert_eq!(resolved["resolved"], "cancelled");
        assert_eq!(resolved["cancelled"], true);
    }

    #[tokio::test]
    async fn mismatched_answer_kind_denies_or_cancels() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let approvals = ApprovalRegistry::default();
        let handler = ApiApprovalHandler::new(
            approvals.clone(),
            test_stream(),
            None,
            "session".to_string(),
            tx,
        );

        let turn = tokio::spawn(async move {
            handler
                .request_approval(ToolApprovalRequest {
                    tool_calls: vec![call("call_a")],
                    reason: "needs approval".to_string(),
                })
                .await
        });

        let request: serde_json::Value =
            serde_json::from_str(&rx.recv().await.expect("request event")).unwrap();
        let id = request["id"].as_str().expect("approval id").to_string();
        let pending = take_pending(&approvals, "session", &id).expect("pending approval");
        pending
            .responder
            .send(elicitation_answer(&id, Some("ALLOW_ONCE"), false))
            .expect("send mismatched answer");

        let decision = turn.await.expect("turn task");
        assert!(!decision.is_approved("call_a"));
    }

    #[test]
    fn take_pending_requires_the_matching_session() {
        let approvals = ApprovalRegistry::default();
        let (responder, _response) = oneshot::channel();
        approvals
            .lock()
            .expect("approval registry poisoned")
            .insert(
                "approval".to_string(),
                PendingApproval {
                    session_id: "session-a".to_string(),
                    responder,
                },
            );

        assert!(has_pending_approval(&approvals, "session-a"));
        assert!(!has_pending_approval(&approvals, "session-b"));
        // A different session cannot consume the prompt.
        assert!(take_pending(&approvals, "session-b", "approval").is_none());
        assert!(has_pending_approval(&approvals, "session-a"));
        // The owning session consumes it once; a second answer finds nothing.
        assert!(take_pending(&approvals, "session-a", "approval").is_some());
        assert!(!has_pending_approval(&approvals, "session-a"));
        assert!(take_pending(&approvals, "session-a", "approval").is_none());
    }

    #[tokio::test]
    async fn dropped_responder_denies() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let approvals = ApprovalRegistry::default();
        let handler = ApiApprovalHandler::new(
            approvals.clone(),
            test_stream(),
            None,
            "session".to_string(),
            tx,
        );

        let turn = tokio::spawn(async move {
            handler
                .request_approval(ToolApprovalRequest {
                    tool_calls: vec![call("call_a")],
                    reason: "needs approval".to_string(),
                })
                .await
        });

        // Drop the pending entry without answering, as a restart or a
        // cancelled turn would.
        let _ = rx.recv().await.expect("request event");
        approvals
            .lock()
            .expect("approval registry poisoned")
            .clear();

        let decision = turn.await.expect("turn task");
        assert!(!decision.is_approved("call_a"));

        let resolved: serde_json::Value =
            serde_json::from_str(&rx.recv().await.expect("resolved event")).unwrap();
        assert_eq!(resolved["type"], "approval_resolved");
        assert_eq!(resolved["resolved"], "denied");
        assert_eq!(resolved["decisions"]["call_a"], false);
    }

    #[tokio::test]
    async fn dropped_elicitation_responder_cancels() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let approvals = ApprovalRegistry::default();
        let handler = ApiApprovalHandler::new(
            approvals.clone(),
            test_stream(),
            None,
            "session".to_string(),
            tx,
        );

        let turn =
            tokio::spawn(async move { handler.request_elicitation(elicitation_request()).await });

        let _ = rx.recv().await.expect("request event");
        approvals
            .lock()
            .expect("approval registry poisoned")
            .clear();

        assert_eq!(
            turn.await.expect("turn task"),
            ElicitationResponse::Cancelled
        );

        let resolved: serde_json::Value =
            serde_json::from_str(&rx.recv().await.expect("resolved event")).unwrap();
        assert_eq!(resolved["resolved"], "cancelled");
        assert_eq!(resolved["cancelled"], true);
    }

    #[tokio::test]
    async fn notifies_when_no_client_is_connected() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let approvals = ApprovalRegistry::default();
        let (notify_tx, mut notify_rx) = mpsc::unbounded_channel();
        let notifier = Box::new(move |reason: &str| {
            let _ = notify_tx.send(reason.to_string());
        });
        let handler = ApiApprovalHandler::new(
            approvals.clone(),
            test_stream(),
            Some(notifier),
            "session".to_string(),
            tx,
        );

        let turn = tokio::spawn(async move {
            handler
                .request_approval(ToolApprovalRequest {
                    tool_calls: vec![call("call_a")],
                    reason: "needs approval".to_string(),
                })
                .await
        });

        let request: serde_json::Value =
            serde_json::from_str(&rx.recv().await.expect("request event")).unwrap();
        assert_eq!(
            notify_rx.recv().await.expect("notification"),
            "needs approval"
        );

        let id = request["id"].as_str().expect("approval id").to_string();
        let pending = take_pending(&approvals, "session", &id).expect("pending approval");
        pending
            .responder
            .send(tool_calls_answer(&id, &[("call_a", false)]))
            .expect("answer approval");
        let decision = turn.await.expect("turn task");
        assert!(!decision.is_approved("call_a"));
    }

    #[tokio::test]
    async fn does_not_notify_while_a_client_is_connected() {
        let stream = test_stream();
        let subscriber = stream.subscribe(0);
        tokio::pin!(subscriber);
        let _ = tokio::time::timeout(Duration::from_millis(10), subscriber.next()).await;
        assert_eq!(stream.subscriber_count(), 1);

        let (tx, mut rx) = mpsc::unbounded_channel();
        let approvals = ApprovalRegistry::default();
        let (notify_tx, mut notify_rx) = mpsc::unbounded_channel();
        let notifier = Box::new(move |reason: &str| {
            let _ = notify_tx.send(reason.to_string());
        });
        let handler = ApiApprovalHandler::new(
            approvals.clone(),
            Arc::clone(&stream),
            Some(notifier),
            "session".to_string(),
            tx,
        );

        let turn = tokio::spawn(async move {
            handler
                .request_approval(ToolApprovalRequest {
                    tool_calls: vec![call("call_a")],
                    reason: "needs approval".to_string(),
                })
                .await
        });

        let request: serde_json::Value =
            serde_json::from_str(&rx.recv().await.expect("request event")).unwrap();
        assert!(notify_rx.try_recv().is_err());

        let id = request["id"].as_str().expect("approval id").to_string();
        let pending = take_pending(&approvals, "session", &id).expect("pending approval");
        pending
            .responder
            .send(tool_calls_answer(&id, &[("call_a", false)]))
            .expect("answer approval");
        let decision = turn.await.expect("turn task");
        assert!(!decision.is_approved("call_a"));
    }
}
