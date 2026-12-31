//! Router for the metrics API

use std::sync::{Arc, RwLock};
use tokio_rusqlite::rusqlite;

use axum::{Router, extract::State, response::Json};
use axum_extra::extract::Query;

use super::public;
use crate::state::AppState;

type SharedState = Arc<RwLock<AppState>>;

/// Get metric events for visualization
async fn get_metrics(
    State(state): State<SharedState>,
    Query(params): Query<public::MetricsQuery>,
) -> Result<Json<public::MetricsResponse>, crate::public::ApiError> {
    let db = state.read().unwrap().db.clone();

    // Default to last 30 days if not specified
    let limit_days = params.limit_days.unwrap_or(30);

    // Select which metric to aggregate. "sessions" counts chat sessions
    // created per day, "tool_calls" counts tool invocations per tool per day,
    // and anything else defaults to token buckets.
    let metric = params.metric.unwrap_or_else(|| "tokens".to_string());

    let results = match metric.as_str() {
        "sessions" => {
            db.call(move |conn| {
                let mut stmt = conn.prepare(
                    r#"
                    SELECT DATE(created_at) AS day, COUNT(*)
                    FROM session
                    WHERE created_at >= datetime('now', '-' || ? || ' days')
                    GROUP BY day
                    ORDER BY day DESC
                    "#,
                )?;

                let events = stmt
                    .query_map([limit_days], |row| {
                        Ok(public::MetricEvent {
                            timestamp: row.get(0)?,
                            input: 0,
                            output: 0,
                            cache_read: 0,
                            cache_write: 0,
                            reasoning: None,
                            value: Some(row.get(1)?),
                            tool: None,
                        })
                    })?
                    .filter_map(Result::ok)
                    .collect::<Vec<public::MetricEvent>>();

                Ok::<_, rusqlite::Error>(events)
            })
            .await?
        }
        "tool_calls" => {
            // Count tool calls per tool per day directly from the stored
            // message JSON. There is no rollup table: the scan takes a few
            // hundred milliseconds over the full production history and the
            // created_at index keeps the default 30-day window fast, while
            // staying correct when sessions are deleted.
            db.call(move |conn| {
                let mut stmt = conn.prepare(
                    r#"
                    SELECT DATE(cm.created_at) AS day,
                           json_extract(tc.value, '$.function.name') AS tool,
                           COUNT(*)
                    FROM chat_message cm, json_each(cm.data, '$.tool_calls') tc
                    WHERE cm.created_at >= strftime('%Y-%m-%dT%H:%M:%fZ', 'now', '-' || ? || ' days')
                      AND json_extract(tc.value, '$.function.name') IS NOT NULL
                    GROUP BY day, tool
                    ORDER BY day DESC, tool ASC
                    "#,
                )?;

                let events = stmt
                    .query_map([limit_days], |row| {
                        Ok(public::MetricEvent {
                            timestamp: row.get(0)?,
                            input: 0,
                            output: 0,
                            cache_read: 0,
                            cache_write: 0,
                            reasoning: None,
                            value: Some(row.get(2)?),
                            tool: Some(row.get(1)?),
                        })
                    })?
                    .filter_map(Result::ok)
                    .collect::<Vec<public::MetricEvent>>();

                Ok::<_, rusqlite::Error>(events)
            })
            .await?
        }
        _ => {
            // Aggregate token buckets by calendar day. Legacy rows (migrated
            // from the pre-bucket schema) have 0 in all bucket columns so they
            // don't contribute to the new aggregations; their name/value stay
            // readable via direct queries for historical purposes.
            db.call(move |conn| {
                let mut stmt = conn.prepare(
                    r#"
                    SELECT DATE(timestamp) AS day,
                           SUM(input),
                           SUM(output),
                           SUM(cache_read),
                           SUM(cache_write),
                           SUM(reasoning)
                    FROM metric_event
                    WHERE timestamp >= datetime('now', '-' || ? || ' days')
                    GROUP BY day
                    ORDER BY day DESC
                    "#,
                )?;

                let events = stmt
                    .query_map([limit_days], |row| {
                        Ok(public::MetricEvent {
                            timestamp: row.get(0)?,
                            input: row.get(1)?,
                            output: row.get(2)?,
                            cache_read: row.get(3)?,
                            cache_write: row.get(4)?,
                            reasoning: row.get(5)?,
                            value: None,
                            tool: None,
                        })
                    })?
                    .filter_map(Result::ok)
                    .collect::<Vec<public::MetricEvent>>();

                Ok::<_, rusqlite::Error>(events)
            })
            .await?
        }
    };

    Ok(Json(public::MetricsResponse { events: results }))
}

/// Create the metrics router
pub fn router() -> Router<SharedState> {
    Router::new().route("/", axum::routing::get(get_metrics))
}
