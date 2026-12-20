use anyhow::Result;
use clap::Subcommand;
use hq::backup::{self, S3Config};

#[derive(Subcommand)]
pub enum BackupCommand {
    /// Bundle the database, workspace, and skills into a tar.gz and upload it to S3
    Snapshot,
}

/// Backup configuration assembled from env vars in `run_dispatch`.
pub struct BackupConfig {
    pub storage_path: String,
    pub vec_db_path: String,
    pub bucket: String,
    pub region: String,
    pub access_key_id: String,
    pub secret_access_key: String,
    pub session_token: Option<String>,
}

pub async fn run(config: BackupConfig, command: BackupCommand) -> Result<()> {
    match command {
        BackupCommand::Snapshot => snapshot(config).await,
    }
}

async fn snapshot(config: BackupConfig) -> Result<()> {
    let BackupConfig {
        storage_path,
        vec_db_path,
        bucket,
        region,
        access_key_id,
        secret_access_key,
        session_token,
    } = config;

    let s3 = S3Config {
        bucket,
        region,
        access_key_id,
        secret_access_key,
        session_token,
    };

    println!("Creating snapshot...");
    let result = backup::create_snapshot(&s3, &storage_path, &vec_db_path).await?;
    println!(
        "Uploaded snapshot to s3://{}/{} ({} bytes)",
        s3.bucket, result.key, result.size_bytes
    );
    Ok(())
}
