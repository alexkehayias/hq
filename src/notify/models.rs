use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

/// What a push notification is about. The service worker shows the type's
/// icon, so the user can tell a chat reply from a task result at a glance.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotificationType {
    #[default]
    General,
    Chat,
    Task,
    Alert,
    Loop,
}

impl NotificationType {
    pub const ALL: [NotificationType; 5] = [
        Self::General,
        Self::Chat,
        Self::Task,
        Self::Alert,
        Self::Loop,
    ];

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::General => "general",
            Self::Chat => "chat",
            Self::Task => "task",
            Self::Alert => "alert",
            Self::Loop => "loop",
        }
    }

    /// Absolute path to the icon served by the web UI. The service worker
    /// resolves it against the app's origin when showing the notification.
    pub fn icon_path(&self) -> &'static str {
        match self {
            Self::General => "/icons/notification-general.png",
            Self::Chat => "/icons/notification-chat.png",
            Self::Task => "/icons/notification-task.png",
            Self::Alert => "/icons/notification-alert.png",
            Self::Loop => "/icons/notification-loop.png",
        }
    }
}

impl fmt::Display for NotificationType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for NotificationType {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "general" => Ok(Self::General),
            "chat" => Ok(Self::Chat),
            "task" => Ok(Self::Task),
            "alert" => Ok(Self::Alert),
            "loop" => Ok(Self::Loop),
            other => Err(format!("unknown notification type: {other}")),
        }
    }
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct PushSubscription {
    pub endpoint: String,
    pub p256dh: String,
    pub auth: String,
}

#[derive(Serialize, Clone)]
/// If you need to add more application specific notification data, it
/// should go in here and then the service-worker.js can access the
/// data in the notification event.
struct PushNotificationData {
    // The URL to open when the notification is clicked
    url: String,
}

#[derive(Serialize, Clone)]
pub struct PushNotificationAction {
    action: String,
    title: String,
    icon: String,
}

#[derive(Serialize, Clone)]
pub struct PushNotificationPayload {
    pub title: String,
    pub body: String,
    #[serde(rename = "type")]
    pub notification_type: NotificationType,
    /// Icon the service worker displays with the notification.
    pub icon: String,
    pub actions: Vec<PushNotificationAction>,
    #[serde(skip_serializing_if = "Option::is_none")]
    // When a tag is set, sending new notifications with the same tag
    // will update the user's notification if they have not interacted
    // with it yet.
    pub tag: Option<String>,
    data: PushNotificationData,
}

impl PushNotificationPayload {
    pub fn new(
        notification_type: NotificationType,
        title: &str,
        body: &str,
        url: Option<&str>,
        actions: Option<Vec<PushNotificationAction>>,
        tag: Option<&str>,
    ) -> Self {
        Self {
            title: title.to_string(),
            body: body.to_string(),
            notification_type,
            icon: notification_type.icon_path().to_string(),
            actions: actions.unwrap_or_default(),
            tag: tag.map(|s| s.to_string()),
            data: PushNotificationData {
                url: url.map(|u| u.to_string()).unwrap_or("/".to_string()),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notification_type_round_trips_through_strings() {
        for notification_type in NotificationType::ALL {
            assert_eq!(
                NotificationType::from_str(notification_type.as_str()).unwrap(),
                notification_type
            );
        }
    }

    #[test]
    fn unknown_notification_type_is_an_error() {
        assert!(NotificationType::from_str("nope").is_err());
    }

    #[test]
    fn payload_carries_type_and_icon() {
        let payload =
            PushNotificationPayload::new(NotificationType::Chat, "Title", "Body", None, None, None);
        let json = serde_json::to_value(&payload).unwrap();
        assert_eq!(json["type"], "chat");
        assert_eq!(json["icon"], "/icons/notification-chat.png");
    }

    #[test]
    fn payload_defaults_to_general() {
        let payload = PushNotificationPayload::new(
            NotificationType::default(),
            "Title",
            "Body",
            None,
            None,
            None,
        );
        assert_eq!(payload.notification_type, NotificationType::General);
        assert_eq!(payload.icon, "/icons/notification-general.png");
    }
}
