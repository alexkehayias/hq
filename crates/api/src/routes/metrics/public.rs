//! Public types for the metrics API
use serde::{Deserialize, Serialize};

/// Query parameters for getting metric events
#[derive(Deserialize)]
pub struct MetricsQuery {
    pub limit_days: Option<i64>,
    /// Which metric to return: "tokens" (default), "sessions", or
    /// "tool_calls".
    pub metric: Option<String>,
}

/// A single metric event (daily aggregate).
///
/// `timestamp` is a calendar day (e.g. "2026-07-09") produced by
/// `DATE(timestamp)` grouping in the GET query — not an ISO timestamp.
///
/// For the "tokens" metric the token buckets are populated (input/output/
/// cache_read/cache_write/reasoning) and `value` is absent. For other
/// metrics (e.g. "sessions", "tool_calls") `value` holds the aggregate and
/// the token buckets are zero. For "tool_calls" `tool` names the tool the
/// count belongs to.
#[derive(Serialize)]
pub struct MetricEvent {
    pub timestamp: String,
    pub input: u32,
    pub output: u32,
    pub cache_read: u32,
    pub cache_write: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
}

/// Response containing metric events
#[derive(Serialize)]
pub struct MetricsResponse {
    pub events: Vec<MetricEvent>,
}
