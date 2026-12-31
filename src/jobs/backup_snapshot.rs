use async_trait::async_trait;
use std::time::Duration;
use tokio_rusqlite::Connection;

use super::PeriodicJob;
use crate::backup;
use crate::core::AppConfig;

/// Periodic job that bundles the database, workspace, and skills into a
/// snapshot and uploads it to S3.
///
/// Runs every 24 hours. Skips when S3 backup is not configured.
#[derive(Debug)]
pub struct BackupSnapshot;

#[async_trait]
impl PeriodicJob for BackupSnapshot {
    fn interval(&self) -> Duration {
        // Every 24 hours
        Duration::from_secs(24 * 60 * 60)
    }

    async fn run_job(&self, config: &AppConfig, _db_conn: &Connection) {
        let Some(s3) = &config.backup_s3 else {
            tracing::warn!("Skipping backup snapshot: S3 backup is not configured");
            return;
        };

        tracing::info!("Starting backup snapshot job");
        match backup::create_snapshot(s3, &config.storage_path, &config.vec_db_path).await {
            Ok(result) => tracing::info!(
                "Uploaded snapshot to s3://{}/{} ({} bytes)",
                s3.bucket,
                result.key,
                result.size_bytes
            ),
            Err(e) => tracing::error!("Backup snapshot failed: {e:#}"),
        }
        tracing::info!("Completed backup snapshot job");
    }
}
