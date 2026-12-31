pub mod db;
pub mod models;
mod web_push;
pub use db::*;
pub use models::*;

use anyhow::Error;
pub use web_push::validate_endpoint;
use web_push::{CONTENT_ENCODING, VapidKey, encrypt_payload};

/// How long the push service should retain an undelivered message (4 weeks).
const PUSH_TTL_SECONDS: u32 = 2_419_200;

/// Result of sending a push notification
#[derive(Debug)]
pub enum PushSendResult {
    Success,
    InvalidSubscription,   // Subscription is no longer valid (410 Gone)
    RetryableError(Error), // Temporary error that could be retried
}

/// Send a single push notification and return whether it succeeded or failed
pub async fn send_push_notification(
    vapid_private_pem_path: String,
    endpoint: String,
    p256dh: String,
    auth: String,
    payload: PushNotificationPayload,
) -> PushSendResult {
    // Reject endpoints that aren't public HTTPS URLs before doing any crypto or
    // network work. The stored subscription can never become valid, so report
    // it as invalid rather than retrying forever.
    if let Err(e) = validate_endpoint(&endpoint) {
        tracing::warn!("Dropping push subscription with invalid endpoint {endpoint}: {e:#}");
        return PushSendResult::InvalidSubscription;
    }

    // Read the VAPID signing material from the PEM file
    let pem_bytes = match tokio::fs::read(&vapid_private_pem_path).await {
        Ok(b) => b,
        Err(e) => return PushSendResult::RetryableError(Error::new(e)),
    };
    let vapid_key = match VapidKey::from_pem(&pem_bytes) {
        Ok(key) => key,
        Err(e) => return PushSendResult::RetryableError(e),
    };

    let content = match serde_json::to_string(&payload) {
        Ok(c) => c,
        Err(e) => return PushSendResult::RetryableError(Error::new(e)),
    };
    let body = match encrypt_payload(&p256dh, &auth, content.as_bytes()) {
        Ok(body) => body,
        Err(e) => return PushSendResult::RetryableError(e),
    };
    let authorization = match vapid_key.authorization_header(&endpoint) {
        Ok(value) => value,
        Err(e) => return PushSendResult::RetryableError(e),
    };

    // Send with reqwest so the transport uses rustls/aws-lc-rs (post-quantum
    // key exchange) rather than native-tls or curl. Push services never
    // redirect, so refusing redirects stops a malicious endpoint from
    // bouncing the request to an internal URL.
    let client = match reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
    {
        Ok(client) => client,
        Err(e) => return PushSendResult::RetryableError(Error::new(e)),
    };
    let request = client
        .post(&endpoint)
        .header("TTL", PUSH_TTL_SECONDS.to_string())
        .header(reqwest::header::CONTENT_ENCODING, CONTENT_ENCODING)
        .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
        .header(reqwest::header::AUTHORIZATION, authorization)
        .body(body);

    let response = match request.send().await {
        Ok(response) => response,
        Err(e) => return PushSendResult::RetryableError(Error::new(e)),
    };

    let status = response.status();
    if status.is_success() {
        PushSendResult::Success
    } else if status == reqwest::StatusCode::GONE {
        tracing::info!(
            "Subscription no longer valid for {}: HTTP {}",
            endpoint,
            status
        );
        PushSendResult::InvalidSubscription
    } else {
        let body = response.text().await.unwrap_or_default();
        tracing::warn!(
            "Failed to send push notification to {}: HTTP {} {}",
            endpoint,
            status,
            body
        );
        PushSendResult::RetryableError(anyhow::anyhow!("web push failed: HTTP {status}"))
    }
}

/// Broadcast a push notification to all subscriptions.
/// Returns a list of subscriptions that failed with InvalidSubscription
/// so they can be marked as invalid in the database.
pub async fn broadcast_push_notification(
    subscriptions: Vec<PushSubscription>,
    vapid_key_path: String,
    payload: PushNotificationPayload,
) -> Vec<PushSubscription> {
    let mut tasks = tokio::task::JoinSet::new();
    let mut failed_subscriptions = Vec::new();

    for sub in subscriptions {
        let vapid = vapid_key_path.clone();
        // Clone the necessary fields to move into the async block
        let endpoint = sub.endpoint.clone();
        let p256dh = sub.p256dh.clone();
        let auth = sub.auth.clone();
        let payload_clone = payload.clone();
        tasks.spawn(async move {
            (
                sub,
                send_push_notification(vapid, endpoint, p256dh, auth, payload_clone).await,
            )
        });
    }

    while let Some(result) = tasks.join_next().await {
        if let Ok((sub, send_result)) = result
            && matches!(send_result, PushSendResult::InvalidSubscription)
        {
            failed_subscriptions.push(sub);
        }
    }

    failed_subscriptions
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An unsafe endpoint is permanent: report it as invalid so the caller
    /// drops the subscription instead of retrying, and never reach the network.
    #[tokio::test]
    async fn rejects_unsafe_endpoint_before_sending() {
        let result = send_push_notification(
            "unused-vapid-key".to_string(),
            "http://169.254.169.254/latest/meta-data/".to_string(),
            "p256dh".to_string(),
            "auth".to_string(),
            PushNotificationPayload::new(
                NotificationType::General,
                "title",
                "body",
                None,
                None,
                None,
            ),
        )
        .await;

        assert!(matches!(result, PushSendResult::InvalidSubscription));
    }
}
