//! Integration tests for the OAuth routes

mod test_utils;

#[cfg(test)]
mod tests {
    use axum::{
        body::Body,
        http::{Request, StatusCode, header},
    };
    use serial_test::serial;
    use tower::util::ServiceExt;

    use crate::test_utils::{body_to_string, test_app};

    #[tokio::test]
    #[serial]
    async fn gmail_oauth_start_redirects_to_google() {
        let app = test_app().await;

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/oauth/gmail")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::TEMPORARY_REDIRECT);
        let location = response
            .headers()
            .get(header::LOCATION)
            .expect("missing Location header")
            .to_str()
            .unwrap();
        assert!(
            location.starts_with("https://accounts.google.com/o/oauth2/v2/auth?"),
            "unexpected location: {location}"
        );
        assert!(location.contains("client_id=test_mcp_client_id"));
        assert!(
            location.contains("redirect_uri=https%3A%2F%2Fexample.com%2Foauth%2Fgmail%2Fcallback")
        );
        assert!(location.contains("response_type=code"));
        assert!(location.contains("access_type=offline"));
        assert!(location.contains("prompt=consent"));
        assert!(location.contains("openid"));
        assert!(location.contains("email"));
    }

    #[tokio::test]
    #[serial]
    async fn gmail_oauth_callback_requires_code() {
        let app = test_app().await;

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/oauth/gmail/callback")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(
            body_to_string(response.into_body())
                .await
                .contains("Missing authorization code")
        );
    }

    #[tokio::test]
    #[serial]
    async fn gmail_oauth_callback_reports_google_error() {
        let app = test_app().await;

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/oauth/gmail/callback?error=access_denied&error_description=User+denied")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body = body_to_string(response.into_body()).await;
        assert!(body.contains("access_denied"), "unexpected body: {body}");
    }
}
