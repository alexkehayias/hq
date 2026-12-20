//! Snapshot backups of the hq database, workspace, and skills to S3.

mod archive;
mod s3;

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

pub use s3::S3Config;

pub struct SnapshotResult {
    pub key: String,
    pub size_bytes: u64,
}

/// Bundle a consistent copy of the database plus `workspace/` and `skills/`
/// into a `.tar.gz` and upload it to S3.
///
/// The database is copied with SQLite's `VACUUM INTO` so the snapshot is
/// consistent even while the server is running.
pub async fn create_snapshot(
    storage_path: &str,
    vec_db_path: &str,
    s3: &S3Config,
) -> Result<SnapshotResult> {
    let db_path = crate::core::db::db_file_path(vec_db_path);
    if !Path::new(&db_path).exists() {
        bail!("Database not found at {db_path}. Run `hq init --db` or `hq migrate` first.");
    }

    let timestamp = format!("{}Z", jiff::Timestamp::now().strftime("%Y%m%dT%H%M%S"));
    let key = s3.object_key(&timestamp);

    let temp_dir = TempDir::new()?;
    let snapshot_db_path = temp_dir.path.join("vector.db");
    let archive_path = temp_dir.path.join("snapshot.tar.gz");

    let vec_db_dir = vec_db_path.to_string();
    let snapshot_db_for_vacuum = snapshot_db_path.clone();
    tokio::task::spawn_blocking(move || copy_database(&vec_db_dir, &snapshot_db_for_vacuum))
        .await
        .context("Database snapshot task panicked")??;

    let storage_root = PathBuf::from(storage_path);
    let archive_for_build = archive_path.clone();
    let snapshot_db_for_build = snapshot_db_path.clone();
    let (size_bytes, payload_sha256) = tokio::task::spawn_blocking(move || {
        archive::write_snapshot_archive(&archive_for_build, &storage_root, &snapshot_db_for_build)
    })
    .await
    .context("Archive task panicked")??;

    s3::upload_file(s3, &key, &archive_path, size_bytes, &payload_sha256).await?;

    Ok(SnapshotResult { key, size_bytes })
}

/// Write a consistent copy of the live database to `dest_path` using
/// `VACUUM INTO`.
fn copy_database(vec_db_path: &str, dest_path: &Path) -> Result<()> {
    let db_path = crate::core::db::db_file_path(vec_db_path);
    let conn = crate::core::db::open_db(vec_db_path)
        .with_context(|| format!("Failed to open database {db_path}"))?;
    conn.execute(
        "VACUUM INTO ?1",
        tokio_rusqlite::rusqlite::params![dest_path.to_string_lossy()],
    )
    .with_context(|| format!("Failed to copy database {db_path}"))?;
    Ok(())
}

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new() -> Result<Self> {
        let path = std::env::temp_dir().join(format!("hq-backup-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&path)
            .with_context(|| format!("Failed to create temp dir {}", path.display()))?;
        Ok(Self { path })
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        if let Err(err) = std::fs::remove_dir_all(&self.path)
            && err.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!("Failed to remove temp dir {}: {err}", self.path.display());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::db::{initialize_db, open_db};

    #[test]
    fn copy_database_preserves_rows_and_vec_items() {
        let dir = tempfile::tempdir().unwrap();
        let db_dir = dir.path().join("db");
        std::fs::create_dir_all(&db_dir).unwrap();

        let conn = open_db(db_dir.to_str().unwrap()).unwrap();
        initialize_db(&conn).unwrap();
        conn.execute(
            "INSERT INTO channel (id, source) VALUES (?1, ?2)",
            ("copied-channel", "socket"),
        )
        .unwrap();
        let embedding = vec![0u8; 384 * 4];
        conn.execute(
            "INSERT INTO vec_items(note_meta_id, embedding) VALUES (?1, ?2)",
            ("note-1", embedding),
        )
        .unwrap();
        drop(conn);

        let copy_dir = dir.path().join("copy");
        std::fs::create_dir_all(&copy_dir).unwrap();
        let copy_path = copy_dir.join("vector.db");
        copy_database(db_dir.to_str().unwrap(), &copy_path).unwrap();

        let copy = open_db(copy_dir.to_str().unwrap()).unwrap();
        let channel: String = copy
            .query_row("SELECT id FROM channel", [], |row| row.get(0))
            .unwrap();
        assert_eq!(channel, "copied-channel");
        let vec_count: i64 = copy
            .query_row("SELECT COUNT(*) FROM vec_items", [], |row| row.get(0))
            .unwrap();
        assert_eq!(vec_count, 1);
    }

    #[tokio::test]
    async fn create_snapshot_requires_existing_database() {
        let dir = tempfile::tempdir().unwrap();
        let db_dir = dir.path().join("db");
        let config = S3Config {
            bucket: "my-bucket".to_string(),
            region: "us-east-1".to_string(),
            access_key_id: "test-access".to_string(),
            secret_access_key: "test-secret".to_string(),
            session_token: None,
        };

        let result = create_snapshot(
            dir.path().to_str().unwrap(),
            db_dir.to_str().unwrap(),
            &config,
        )
        .await;
        let err = result.err().expect("missing database should fail");
        assert!(err.to_string().contains("Database not found"));
    }
}
