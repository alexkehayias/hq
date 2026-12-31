//! Integration tests for the push API endpoints

mod test_utils;

#[cfg(test)]
mod tests {
    use axum::{
        body::Body,
        http::{Request, StatusCode},
    };
    use serial_test::serial;
    use tokio_rusqlite::rusqlite;
    use tower::util::ServiceExt;

    use crate::test_utils::{body_to_string, test_app, test_app_with_state};

    fn subscribe_request(endpoint: &str, keys: serde_json::Value) -> Request<Body> {
        Request::builder()
            .uri("/api/push/subscribe")
            .method("POST")
            .header("content-type", "application/json")
            .body(Body::from(
                serde_json::json!({ "endpoint": endpoint, "keys": keys }).to_string(),
            ))
            .unwrap()
    }

    /// Tests push subscription with valid request
    #[tokio::test]
    #[serial]
    async fn it_subscribes_to_push_notifications() {
        let app = test_app().await;

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/push/subscribe")
                    .method("POST")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::json!({
                            "endpoint": "https://example.com/push",
                            "keys": {
                                "p256dh": "test-p256dh-key",
                                "auth": "test-auth-key"
                            }
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);

        let body = body_to_string(response.into_body()).await;
        assert!(body.contains("\"success\":true"));
    }

    /// Tests push subscription returns 400 for missing endpoint
    #[tokio::test]
    #[serial]
    async fn it_returns_400_for_missing_endpoint() {
        let app = test_app().await;

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/push/subscribe")
                    .method("POST")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::json!({
                            "keys": {
                                "p256dh": "test-p256dh-key",
                                "auth": "test-auth-key"
                            }
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();

        // Missing required field should return 422 (validation error)
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    }

    /// Tests push subscription returns 400 for missing keys
    #[tokio::test]
    #[serial]
    async fn it_returns_400_for_missing_keys() {
        let app = test_app().await;

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/push/subscribe")
                    .method("POST")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::json!({
                            "endpoint": "https://example.com/push"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();

        // Missing required field should return 422 (validation error)
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    }

    /// Tests push subscription returns 400 for a missing p256dh key
    #[tokio::test]
    #[serial]
    async fn it_returns_400_for_missing_p256dh() {
        let app = test_app().await;

        let response = app
            .oneshot(subscribe_request(
                "https://example.com/push",
                serde_json::json!({ "auth": "test-auth-key" }),
            ))
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    /// Tests push subscription returns 400 for a missing auth key
    #[tokio::test]
    #[serial]
    async fn it_returns_400_for_missing_auth() {
        let app = test_app().await;

        let response = app
            .oneshot(subscribe_request(
                "https://example.com/push",
                serde_json::json!({ "p256dh": "test-p256dh-key" }),
            ))
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    /// Tests push subscription rejects endpoints that could be used for SSRF
    #[tokio::test]
    #[serial]
    async fn it_rejects_unsafe_endpoints() {
        let app = test_app().await;
        let keys = serde_json::json!({
            "p256dh": "test-p256dh-key",
            "auth": "test-auth-key"
        });

        for endpoint in [
            "http://example.com/push",
            "https://169.254.169.254/latest/meta-data/",
            "https://[::1]/push",
            "https://localhost/push",
            "https://metadata.google.internal/push",
            "not a url",
        ] {
            let response = app
                .clone()
                .oneshot(subscribe_request(endpoint, keys.clone()))
                .await
                .unwrap();

            assert_eq!(
                response.status(),
                StatusCode::BAD_REQUEST,
                "expected {endpoint} to be rejected"
            );
        }
    }

    /// Subscribing must not touch the vector index. This regressed once when
    /// the handler ran `DELETE FROM vec_items` on every subscription.
    #[tokio::test]
    #[serial]
    async fn it_does_not_clear_the_vector_index() {
        let (app, state) = test_app_with_state().await;

        let mut embedding = vec![0f32; 384];
        embedding[0] = 1.0;
        let embedding_bytes: Vec<u8> = embedding.iter().flat_map(|f| f.to_ne_bytes()).collect();
        let db = state.db.clone();
        db.call(move |conn| {
            conn.execute(
                "INSERT INTO note_meta(id, type, title, category, file_name, body) \
                 VALUES (?, ?, ?, ?, ?, ?)",
                rusqlite::params![
                    "push-test-note",
                    "task",
                    "A task",
                    "inbox",
                    "notes/first.org",
                    "body"
                ],
            )?;
            conn.execute(
                "INSERT INTO vec_items(note_meta_id, embedding) VALUES (?, ?)",
                rusqlite::params!["push-test-note", embedding_bytes],
            )?;
            Ok::<_, rusqlite::Error>(())
        })
        .await
        .unwrap();

        let response = app
            .oneshot(subscribe_request(
                "https://example.com/push",
                serde_json::json!({
                    "p256dh": "test-p256dh-key",
                    "auth": "test-auth-key"
                }),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        let db = state.db.clone();
        let count = db
            .call(|conn| {
                let count: i64 =
                    conn.query_row("SELECT count(*) FROM vec_items", [], |row| row.get(0))?;
                Ok::<_, rusqlite::Error>(count)
            })
            .await
            .unwrap();
        assert_eq!(count, 1, "push subscription must not clear vec_items");
    }

    /// Tests send notification with valid request
    #[tokio::test]
    #[serial]
    async fn it_sends_notification() {
        let app = test_app().await;

        // First subscribe
        let _response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/push/subscribe")
                    .method("POST")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::json!({
                            "endpoint": "https://example.com/push",
                            "keys": {
                                "p256dh": "test-p256dh-key",
                                "auth": "test-auth-key"
                            }
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();

        // Then send notification (will fail due to invalid vapid keys but should return 200)
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/push/notification")
                    .method("POST")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::json!({
                            "message": "Test notification message"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();

        // Returns 200 even if notification sending fails (invalid vapid keys)
        assert_eq!(response.status(), StatusCode::OK);
    }

    /// Tests send notification returns 400 for missing message
    #[tokio::test]
    #[serial]
    async fn it_returns_400_for_missing_message() {
        let app = test_app().await;

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/push/notification")
                    .method("POST")
                    .header("content-type", "application/json")
                    .body(Body::from(serde_json::json!({}).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();

        // Missing required field should return 422 (validation error)
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    }

    /// Tests push endpoints return 405 for GET requests
    #[tokio::test]
    #[serial]
    async fn it_returns_405_for_get_on_subscribe() {
        let app = test_app().await;

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/push/subscribe")
                    .method("GET")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        // Method not allowed for GET on POST endpoint
        assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
    }

    /// Tests push endpoints return 405 for GET requests on notification
    #[tokio::test]
    #[serial]
    async fn it_returns_405_for_get_on_notification() {
        let app = test_app().await;

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/push/notification")
                    .method("GET")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        // Method not allowed for GET on POST endpoint
        assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
    }
}
