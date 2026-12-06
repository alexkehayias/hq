pub mod db;
pub mod models;
pub use db::*;
pub use models::*;

use std::io::Cursor;

use anyhow::Error;
use web_push::{ContentEncoding, SubscriptionInfo, VapidSignatureBuilder, WebPushMessageBuilder};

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
    // Create subscription info
    let subscription_info = SubscriptionInfo::new(endpoint.clone(), p256dh, auth);

    // Read the VAPID signing material from the PEM file
    let pem_bytes = match tokio::fs::read(&vapid_private_pem_path).await {
        Ok(b) => b,
        Err(e) => return PushSendResult::RetryableError(Error::new(e)),
    };
    let cursor = Cursor::new(pem_bytes);

    let sig_builder = match VapidSignatureBuilder::from_pem(cursor, &subscription_info) {
        Ok(builder) => builder,
        Err(e) => return PushSendResult::RetryableError(Error::new(e)),
    };

    let vapid_signature = match sig_builder.build() {
        Ok(sig) => sig,
        Err(e) => return PushSendResult::RetryableError(Error::new(e)),
    };

    // Create the message with payload
    let mut builder = WebPushMessageBuilder::new(&subscription_info);
    let content = match serde_json::to_string(&payload) {
        Ok(c) => c,
        Err(e) => return PushSendResult::RetryableError(Error::new(e)),
    };
    builder.set_payload(ContentEncoding::Aes128Gcm, content.as_bytes());
    builder.set_vapid_signature(vapid_signature);
    let message = match builder.build() {
        Ok(m) => m,
        Err(e) => return PushSendResult::RetryableError(Error::new(e)),
    };

    // Send with reqwest so the transport uses rustls/aws-lc-rs (post-quantum
    // key exchange). web-push's own clients use native-tls or isahc/curl.
    let mut request = reqwest::Client::new()
        .post(message.endpoint.to_string())
        .header("TTL", message.ttl.to_string());

    if let Some(urgency) = message.urgency {
        request = request.header("Urgency", urgency.to_string());
    }
    if let Some(topic) = message.topic {
        request = request.header("Topic", topic);
    }
    if let Some(payload) = message.payload {
        request = request
            .header(
                reqwest::header::CONTENT_ENCODING,
                payload.content_encoding.to_str(),
            )
            .header(reqwest::header::CONTENT_TYPE, "application/octet-stream");
        for (name, value) in payload.crypto_headers {
            request = request.header(name, value);
        }
        request = request.body(payload.content);
    }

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
