//! Integration tests for the metrics API endpoints

mod test_utils;

#[cfg(test)]
mod tests {
    use axum::{
        body::Body,
        http::{Request, StatusCode},
    };
    use serial_test::serial;
    use tower::util::ServiceExt;

    use crate::test_utils::{body_to_string, test_app, test_app_with_state};

    /// Tests getting metrics returns empty array initially
    #[tokio::test]
    #[serial]
    async fn it_gets_empty_metrics() {
        let app = test_app().await;

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/metrics")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);

        let body = body_to_string(response.into_body()).await;
        assert!(body.contains("\"events\""));
    }

    /// Tests getting metrics after recording one
    #[tokio::test]
    #[serial]
    async fn it_gets_recorded_metrics() {
        let app = test_app().await;

        // First record a metric via the lm-proxy webhook
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/webhook/lm-proxy")
                    .method("POST")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::json!({
                            "input": 100,
                            "output": 50,
                            "cache_read": 200,
                            "cache_write": 80
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);

        // Then get metrics
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/metrics")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);

        let body = body_to_string(response.into_body()).await;
        assert!(body.contains("\"events\""));
        // The recorded buckets should appear in the aggregated events
        assert!(body.contains("\"input\""));
        assert!(body.contains("\"output\""));
        assert!(body.contains("\"cache_read\""));
        assert!(body.contains("\"cache_write\""));
    }

    /// Tests getting metrics with limit_days parameter
    #[tokio::test]
    #[serial]
    async fn it_gets_metrics_with_limit_days() {
        let app = test_app().await;

        // First record a metric via the lm-proxy webhook
        let _response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/webhook/lm-proxy")
                    .method("POST")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::json!({
                            "input": 100,
                            "output": 50,
                            "cache_read": 200,
                            "cache_write": 80
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();

        // Get metrics with limit_days=7
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/metrics?limit_days=7")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);

        let body = body_to_string(response.into_body()).await;
        assert!(body.contains("\"events\""));
    }

    /// Tests getting the sessions metric counts sessions created per day
    #[tokio::test]
    #[serial]
    async fn it_gets_session_metrics() {
        let app = test_app().await;

        // Create two distinct chat sessions
        for session_id in ["sess-one", "sess-two"] {
            let _response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri("/api/chat")
                        .method("POST")
                        .header("content-type", "application/json")
                        .body(Body::from(
                            serde_json::json!({
                                "session_id": session_id,
                                "message": "Hello"
                            })
                            .to_string(),
                        ))
                        .unwrap(),
                )
                .await
                .unwrap();
        }

        // Get the sessions metric
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/metrics?metric=sessions")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);

        let body = body_to_string(response.into_body()).await;
        assert!(body.contains("\"events\""));
        // Session counts are returned in the generic `value` field
        assert!(body.contains("\"value\""));
    }

    /// Tests getting tool call counts per tool per day
    #[tokio::test]
    #[serial]
    async fn it_gets_tool_call_metrics() {
        use hq::ai::chat::db::{get_or_create_session, insert_chat_message};
        use hq::ai::chat::models::SessionMode;
        use hq::openai::{FunctionCall, FunctionCallFn, Message};

        let (app, state) = test_app_with_state().await;
        let db = state.db.clone();

        get_or_create_session(&db, "tools-session", &[], SessionMode::Chat)
            .await
            .unwrap();
        let msg = Message::new_tool_call_request(vec![
            FunctionCall {
                function: FunctionCallFn {
                    arguments: "{}".to_string(),
                    name: "bash".to_string(),
                },
                id: "call_1".to_string(),
                r#type: "function".to_string(),
            },
            FunctionCall {
                function: FunctionCallFn {
                    arguments: "{}".to_string(),
                    name: "search_notes".to_string(),
                },
                id: "call_2".to_string(),
                r#type: "function".to_string(),
            },
        ]);
        insert_chat_message(&db, "tools-session", &msg)
            .await
            .unwrap();

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/metrics?metric=tool_calls")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);

        let body = body_to_string(response.into_body()).await;
        assert!(body.contains("\"tool\":\"bash\""), "{body}");
        assert!(body.contains("\"tool\":\"search_notes\""), "{body}");
        assert!(body.contains("\"value\":1"), "{body}");
    }

    /// Tests that the metrics route rejects POST (ingestion lives on the webhook)
    #[tokio::test]
    #[serial]
    async fn it_returns_405_for_post() {
        let app = test_app().await;

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/metrics")
                    .method("POST")
                    .header("content-type", "application/json")
                    .body(Body::from(serde_json::json!({}).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();

        // Ingestion moved to the lm-proxy webhook; the metrics route is read-only
        assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
    }
}
