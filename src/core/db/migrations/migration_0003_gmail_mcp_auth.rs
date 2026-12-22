//! Migration 3: add_gmail_mcp_auth
//!
//! The Gmail MCP server uses its own Google Cloud OAuth app, so its refresh
//! token is issued by a different client than the Gmail API token in `auth`.
//! Store it separately so both apps can stay connected for the same account.

use super::MigrationFn;
use anyhow::Result;
use tokio_rusqlite::rusqlite::Connection;

pub const DOWN: Option<MigrationFn> = Some(down);

pub fn up(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        r#"
CREATE TABLE IF NOT EXISTS gmail_mcp_auth (
    account TEXT PRIMARY KEY,
    refresh_token TEXT NOT NULL
);
"#,
    )?;
    Ok(())
}

pub fn down(conn: &Connection) -> Result<()> {
    conn.execute_batch("DROP TABLE IF EXISTS gmail_mcp_auth;")?;
    Ok(())
}
