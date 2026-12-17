//! Public types for the push API
use std::collections::HashMap;

use hq::notify::NotificationType;
use serde::Deserialize;

#[derive(Deserialize)]
pub struct PushSubscriptionRequest {
    pub endpoint: String,
    pub keys: HashMap<String, String>,
}

#[derive(Deserialize)]
pub struct NotificationRequest {
    pub message: String,
    /// Selects the icon shown with the notification. Defaults to `general`.
    #[serde(default, rename = "type")]
    pub notification_type: NotificationType,
}
