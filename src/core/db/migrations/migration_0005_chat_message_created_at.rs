//! Migration 5: chat_message_created_at
//!
//! Chat messages had no timestamp of their own, so a resumed session's later
//! messages could only be dated by the session's creation time. Add a
//! per-message `created_at` so tool-call metrics can bucket calls by the day
//! they actually happened. Existing rows are backfilled from their session's
//! `created_at`, the best timestamp available.

use super::MigrationFn;
use anyhow::Result;
use tokio_rusqlite::rusqlite::Connection;

pub const DOWN: Option<MigrationFn> = Some(down);

pub fn up(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        r#"
DROP TABLE IF EXISTS chat_message_new;

CREATE TABLE chat_message_new (
    id TEXT DEFAULT (lower(
       hex(randomblob(4)) || '-' ||
       hex(randomblob(2)) || '-4' ||
       substr(hex(randomblob(2)),2) || '-' ||
       substr('89ab', abs(random()) % 4 + 1, 1) ||
       substr(hex(randomblob(2)),2) || '-' ||
       hex(randomblob(6))
      )),
    session_id TEXT NOT NULL REFERENCES session(id),
    data TEXT NOT NULL,
    created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    PRIMARY KEY (id)
);

INSERT INTO chat_message_new (id, session_id, data, created_at)
SELECT cm.id, cm.session_id, cm.data,
       COALESCE(s.created_at, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
FROM chat_message cm
LEFT JOIN session s ON s.id = cm.session_id
ORDER BY cm.rowid;

DROP TABLE chat_message;

ALTER TABLE chat_message_new RENAME TO chat_message;

CREATE INDEX IF NOT EXISTS chat_message_created_at_idx ON chat_message(created_at);
"#,
    )?;
    Ok(())
}

pub fn down(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        r#"
DROP INDEX IF EXISTS chat_message_created_at_idx;
ALTER TABLE chat_message DROP COLUMN created_at;
"#,
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup(conn: &Connection) {
        conn.execute_batch(
            r#"
CREATE TABLE session (
    id TEXT PRIMARY KEY,
    created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
);
CREATE TABLE chat_message (
    id TEXT PRIMARY KEY,
    session_id TEXT NOT NULL REFERENCES session(id),
    data TEXT NOT NULL
);
INSERT INTO session (id, created_at) VALUES ('s1', '2026-01-02T03:04:05.000Z');
INSERT INTO chat_message (id, session_id, data) VALUES
    ('m1', 's1', '{"role":"user","content":"hi"}'),
    ('m2', 's1', '{"role":"assistant","content":"hello"}');
"#,
        )
        .unwrap();
    }

    fn created_at(conn: &Connection, id: &str) -> String {
        conn.query_row(
            "SELECT created_at FROM chat_message WHERE id = ?1",
            [id],
            |row| row.get(0),
        )
        .unwrap()
    }

    #[test]
    fn backfills_from_session_and_preserves_order() {
        let conn = Connection::open_in_memory().unwrap();
        setup(&conn);

        up(&conn).unwrap();

        assert_eq!(created_at(&conn, "m1"), "2026-01-02T03:04:05.000Z");
        assert_eq!(created_at(&conn, "m2"), "2026-01-02T03:04:05.000Z");

        // Rowid order is used to reconstruct a session's transcript, so the
        // rebuild must preserve it.
        let ids: Vec<String> = conn
            .prepare("SELECT id FROM chat_message ORDER BY rowid")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(ids, vec!["m1", "m2"]);

        // New messages get a timestamp from the column default.
        conn.execute(
            "INSERT INTO chat_message (id, session_id, data) VALUES ('m3', 's1', '{}')",
            [],
        )
        .unwrap();
        let new_created_at = created_at(&conn, "m3");
        assert!(new_created_at.ends_with('Z'), "{new_created_at}");
    }

    #[test]
    fn down_removes_column() {
        let conn = Connection::open_in_memory().unwrap();
        setup(&conn);

        up(&conn).unwrap();
        down(&conn).unwrap();

        let has_column: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('chat_message') WHERE name = 'created_at'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(has_column, 0);
    }
}
