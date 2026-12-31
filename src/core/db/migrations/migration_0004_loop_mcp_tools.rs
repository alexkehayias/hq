//! Migration 4: loop_mcp_tools
//!
//! Loops migrated to the Gmail MCP server, which replaces the old
//! `search_emails` and `get_unread_emails` tools with `gmail_search_threads`
//! (unread mail is a `is:unread` query). Rewrite persisted loop tool lists so
//! they resolve against the MCP tools. The old names collapse into one, so the
//! down migration restores `search_emails` and cannot recover which loops had
//! the unread tool.

use super::MigrationFn;
use anyhow::Result;
use tokio_rusqlite::rusqlite::Connection;

pub const DOWN: Option<MigrationFn> = Some(down);

pub fn up(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        r#"
UPDATE loop
SET tools = (
    SELECT json_group_array(name)
    FROM (
        SELECT mapped AS name
        FROM (
            SELECT
                CASE json_each.value
                    WHEN 'search_emails' THEN 'gmail_search_threads'
                    WHEN 'get_unread_emails' THEN 'gmail_search_threads'
                    ELSE json_each.value
                END AS mapped,
                MIN(json_each.key) AS first_key
            FROM json_each(loop.tools)
            GROUP BY mapped
            ORDER BY first_key
        )
    )
)
WHERE EXISTS (
    SELECT 1 FROM json_each(loop.tools)
    WHERE value IN ('search_emails', 'get_unread_emails')
);
"#,
    )?;
    Ok(())
}

pub fn down(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        r#"
UPDATE loop
SET tools = (
    SELECT json_group_array(name)
    FROM (
        SELECT mapped AS name
        FROM (
            SELECT
                CASE json_each.value
                    WHEN 'gmail_search_threads' THEN 'search_emails'
                    ELSE json_each.value
                END AS mapped,
                MIN(json_each.key) AS first_key
            FROM json_each(loop.tools)
            GROUP BY mapped
            ORDER BY first_key
        )
    )
)
WHERE EXISTS (
    SELECT 1 FROM json_each(loop.tools)
    WHERE value = 'gmail_search_threads'
);
"#,
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tools(conn: &Connection, id: &str) -> String {
        conn.query_row("SELECT tools FROM loop WHERE id = ?1", [id], |row| {
            row.get(0)
        })
        .unwrap()
    }

    #[test]
    fn maps_old_email_tools_and_dedupes() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE loop (id TEXT PRIMARY KEY, tools TEXT NOT NULL);")
            .unwrap();
        conn.execute_batch(
            r#"
INSERT INTO loop VALUES
    ('a', '["bash","search_emails","notify"]'),
    ('b', '["get_unread_emails","bash"]'),
    ('c', '["bash","gmail_search_threads"]'),
    ('d', '["bash","search_emails","get_unread_emails","notify"]'),
    ('e', '["python","notify"]');
"#,
        )
        .unwrap();

        up(&conn).unwrap();

        assert_eq!(tools(&conn, "a"), r#"["bash","gmail_search_threads","notify"]"#);
        assert_eq!(tools(&conn, "b"), r#"["gmail_search_threads","bash"]"#);
        assert_eq!(tools(&conn, "c"), r#"["bash","gmail_search_threads"]"#);
        assert_eq!(tools(&conn, "d"), r#"["bash","gmail_search_threads","notify"]"#);
        assert_eq!(tools(&conn, "e"), r#"["python","notify"]"#);

        down(&conn).unwrap();

        assert_eq!(tools(&conn, "a"), r#"["bash","search_emails","notify"]"#);
        assert_eq!(tools(&conn, "b"), r#"["search_emails","bash"]"#);
        assert_eq!(tools(&conn, "c"), r#"["bash","search_emails"]"#);
        assert_eq!(tools(&conn, "d"), r#"["bash","search_emails","notify"]"#);
        assert_eq!(tools(&conn, "e"), r#"["python","notify"]"#);
    }
}
