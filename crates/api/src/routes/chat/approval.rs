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
use serde_json::json;
use tokio::sync::{mpsc, oneshot};
use uuid::Uuid;

use super::public::ApprovalAnswer;
use super::stream::SessionStream;
use crate::public::ApiError;
use crate::state::AppState;
use hq::ai::chat::{
    ElicitationRequest, ElicitationResponse, ToolApproval, ToolApprovalHandler, ToolApprovalRequest,
};

type SharedState = Arc<RwLock<AppState>>;

/// Called when an approval prompt is raised for a session with no attached
/// client, so the user can be notified on another device.
pub type ApprovalNotifier = Box<dyn Fn(&str) + Send + Sync>;

/// How the waiting chat task should be resumed when the user answers.
enum PendingAnswer {
    ToolCalls(oneshot::Sender<ToolApproval>),
    Elicitation(oneshot::Sender<ElicitationResponse>),
}

/// An approval prompt waiting for the client's answer.
pub struct PendingApproval {
    session_id: String,
    responder: PendingAnswer,
}

/// Map the resolved decisions for `tool_calls` to the wire shape.
fn decision_map(request: &ToolApprovalRequest, decision: &ToolApproval) -> HashMap<String, bool> {
    request
        .tool_calls
        .iter()
        .map(|call| (call.id.clone(), decision.is_approved(&call.id)))
        .collect()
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

/// Deliver the client's answer to the waiting chat task. A dropped receiver
/// means the turn already ended; that's harmless.
fn deliver_answer(pending: PendingApproval, payload: ApprovalAnswer) {
    match pending.responder {
        PendingAnswer::ToolCalls(responder) => {
            let _ = responder.send(ToolApproval::new(payload.decisions));
        }
        PendingAnswer::Elicitation(responder) => {
            let answer = if payload.cancelled {
                ElicitationResponse::Cancelled
            } else {
                match payload.choice {
                    Some(choice) if !choice.is_empty() => ElicitationResponse::Choice(choice),
                    _ => ElicitationResponse::Cancelled,
                }
            };
            let _ = responder.send(answer);
        }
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

    fn insert_pending(&self, id: String, responder: PendingAnswer) {
        self.approvals
            .lock()
            .expect("approval registry poisoned")
            .insert(
                id,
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
}

#[async_trait]
impl ToolApprovalHandler for ApiApprovalHandler {
    async fn request_approval(&self, request: ToolApprovalRequest) -> ToolApproval {
        let id = Uuid::new_v4().to_string();
        let (responder, response) = oneshot::channel();

        self.insert_pending(id.clone(), PendingAnswer::ToolCalls(responder));

        // Goes through the model's chunk channel so the prompt is ordered
        // after the tool call it refers to, and is buffered for reconnects.
        let _ = self.tx.send(
            json!({
                "type": "approval_request",
                "id": id,
                "reason": &request.reason,
                "tool_calls": &request.tool_calls,
            })
            .to_string(),
        );

        // Nobody is watching the session, so they won't see the prompt until
        // they come back. Notify them on their other devices.
        self.notify_if_absent(&request.reason);

        let decision = response
            .await
            .unwrap_or_else(|_| ToolApproval::deny_all(&request.tool_calls));

        // Tell clients replaying the stream that the prompt is settled, so a
        // reload doesn't render a stale prompt.
        let _ = self.tx.send(
            json!({
                "type": "approval_resolved",
                "id": id,
                "decisions": decision_map(&request, &decision),
            })
            .to_string(),
        );

        decision
    }

    async fn request_elicitation(&self, request: ElicitationRequest) -> ElicitationResponse {
        let id = Uuid::new_v4().to_string();
        let (responder, response) = oneshot::channel();

        self.insert_pending(id.clone(), PendingAnswer::Elicitation(responder));

        let _ = self.tx.send(
            json!({
                "type": "approval_request",
                "id": id,
                "kind": "elicitation",
                "elicitation": &request,
            })
            .to_string(),
        );

        let notification = if request.title.trim().is_empty() {
            &request.message
        } else {
            &request.title
        };
        self.notify_if_absent(notification);

        let answer = response.await.unwrap_or(ElicitationResponse::Cancelled);

        let resolved = match &answer {
            ElicitationResponse::Choice(choice) => json!({
                "type": "approval_resolved",
                "id": id,
                "kind": "elicitation",
                "choice": choice,
            }),
            ElicitationResponse::Cancelled => json!({
                "type": "approval_resolved",
                "id": id,
                "kind": "elicitation",
                "cancelled": true,
            }),
        };
        let _ = self.tx.send(resolved.to_string());

        answer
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

    let Some(pending) = take_pending(&approvals, &session_id, &payload.approval_id) else {
        return Ok(StatusCode::NOT_FOUND);
    };

    deliver_answer(pending, payload);

    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes::chat::stream;
    use hq::ai::chat::ElicitationChoice;
    use hq::openai::{FunctionCall, FunctionCallFn};
    use std::collections::HashMap;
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
            tool: "send_message".to_string(),
            message: "**Architecture Review**".to_string(),
            title: "Allow hq to use send_message for these recipients?".to_string(),
            field: "approval_choice".to_string(),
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

    #[test]
    fn deserializes_elicitation_answer_without_decisions() {
        let answer: ApprovalAnswer = serde_json::from_value(serde_json::json!({
            "approval_id": "approval-1",
            "choice": "ALLOW_ONCE"
        }))
        .expect("valid elicitation answer");
        assert!(answer.decisions.is_empty());
        assert_eq!(answer.choice.as_deref(), Some("ALLOW_ONCE"));
        assert!(!answer.cancelled);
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
        assert_eq!(request["reason"], "needs approval");
        assert_eq!(request["tool_calls"].as_array().map(Vec::len), Some(2));

        let id = request["id"].as_str().expect("approval id").to_string();
        let pending = take_pending(&approvals, "session", &id).expect("pending approval");
        let decision = ToolApproval::new(HashMap::from([
            ("call_a".to_string(), true),
            ("call_b".to_string(), false),
        ]));
        match pending.responder {
            PendingAnswer::ToolCalls(responder) => {
                responder.send(decision.clone()).expect("answer approval")
            }
            PendingAnswer::Elicitation(_) => panic!("expected tool-call approval"),
        }

        assert_eq!(turn.await.expect("turn task"), decision);

        let resolved: serde_json::Value =
            serde_json::from_str(&rx.recv().await.expect("resolved event")).unwrap();
        assert_eq!(resolved["type"], "approval_resolved");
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
        assert_eq!(request["elicitation"]["tool"], "send_message");
        assert_eq!(request["elicitation"]["choices"][0]["value"], "ALLOW_ONCE");
        assert_eq!(request["elicitation"]["choices"][0]["label"], "Allow once");

        let id = request["id"].as_str().expect("approval id").to_string();
        let pending = take_pending(&approvals, "session", &id).expect("pending approval");
        deliver_answer(
            pending,
            ApprovalAnswer {
                approval_id: id,
                decisions: HashMap::new(),
                choice: Some("ALLOW_ONCE".to_string()),
                cancelled: false,
            },
        );

        assert_eq!(
            turn.await.expect("turn task"),
            ElicitationResponse::Choice("ALLOW_ONCE".to_string())
        );

        let resolved: serde_json::Value =
            serde_json::from_str(&rx.recv().await.expect("resolved event")).unwrap();
        assert_eq!(resolved["type"], "approval_resolved");
        assert_eq!(resolved["kind"], "elicitation");
        assert_eq!(resolved["choice"], "ALLOW_ONCE");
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
        deliver_answer(
            pending,
            ApprovalAnswer {
                approval_id: id,
                decisions: HashMap::new(),
                choice: None,
                cancelled: true,
            },
        );

        assert_eq!(
            turn.await.expect("turn task"),
            ElicitationResponse::Cancelled
        );

        let resolved: serde_json::Value =
            serde_json::from_str(&rx.recv().await.expect("resolved event")).unwrap();
        assert_eq!(resolved["type"], "approval_resolved");
        assert_eq!(resolved["cancelled"], true);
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
                    responder: PendingAnswer::ToolCalls(responder),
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
        match pending.responder {
            PendingAnswer::ToolCalls(responder) => responder
                .send(ToolApproval::deny_all(&[call("call_a")]))
                .expect("answer approval"),
            PendingAnswer::Elicitation(_) => panic!("expected tool-call approval"),
        }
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
        match pending.responder {
            PendingAnswer::ToolCalls(responder) => responder
                .send(ToolApproval::deny_all(&[call("call_a")]))
                .expect("answer approval"),
            PendingAnswer::Elicitation(_) => panic!("expected tool-call approval"),
        }
        let decision = turn.await.expect("turn task");
        assert!(!decision.is_approved("call_a"));
    }
}
