use sqlite_vec::sqlite3_vec_init;
use std::os::raw::c_char;
use std::sync::Once;
use std::time::Duration;
use tokio_rusqlite::{
    Connection,
    ffi::sqlite3_auto_extension,
    rusqlite::{self, TransactionBehavior},
};

pub mod migrations;

/// How long a connection waits for a write lock before returning SQLITE_BUSY.
///
/// The container migrates the database before starting the server while the
/// previous container may still be serving requests, so commands that write
/// should wait briefly instead of failing immediately.
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// Initialize the db by running all pending migrations.
///
/// This is safe to run multiple times: migrations already recorded in
/// `schema_migrations` are skipped. See [`migrations`] for the framework.
pub fn initialize_db(db: &rusqlite::Connection) -> Result<(), migrations::MigrationError> {
    migrations::migrate(db).map_err(migrations::db_error)?;
    Ok(())
}

/// Path to the SQLite file for a storage root's `db` directory.
pub fn db_file_path(path_to_db_dir: &str) -> String {
    format!("{path_to_db_dir}/vector.db")
}

/// Register sqlite-vec as an auto-extension for every connection opened in
/// this process.
///
/// `sqlite3_auto_extension` is process-global, so this only registers once.
fn register_sqlite_vec() {
    static REGISTER: Once = Once::new();
    REGISTER.call_once(|| unsafe {
        sqlite3_auto_extension(Some(std::mem::transmute::<
            *const (),
            unsafe extern "C" fn(
                *mut tokio_rusqlite::ffi::sqlite3,
                *mut *mut c_char,
                *const tokio_rusqlite::ffi::sqlite3_api_routines,
            ) -> i32,
        >(sqlite3_vec_init as *const ())));
    });
}

/// Apply the pragmas and defaults every connection to the hq database needs.
///
/// WAL lets readers proceed while another connection writes, so a long read
/// (search, metrics aggregation) never blocks a write and vice versa. It also
/// avoids fsyncing the main database file on every commit; `synchronous=NORMAL`
/// keeps the database consistent and only risks losing the last few committed
/// transactions on a power failure. `journal_mode` is stored in the database
/// file, so setting it is a no-op once the file is already in WAL mode.
///
/// Write transactions start with `BEGIN IMMEDIATE`. A deferred transaction
/// that reads and then writes can fail immediately with `SQLITE_BUSY` (the busy
/// timeout is not consulted) when another connection commits in between, which
/// is a common source of spurious "database is locked" errors.
fn configure_connection(conn: &mut rusqlite::Connection) -> rusqlite::Result<()> {
    conn.busy_timeout(BUSY_TIMEOUT)?;
    conn.execute_batch(
        "PRAGMA journal_mode=WAL;
         PRAGMA synchronous=NORMAL;",
    )?;
    conn.set_transaction_behavior(TransactionBehavior::Immediate);
    Ok(())
}

/// Open the hq database synchronously, with sqlite-vec loaded.
///
/// This gives callers the same file access and extensions as [`async_db`],
/// for code that needs a blocking connection (e.g. an interactive shell).
pub fn open_db(path_to_db_dir: &str) -> anyhow::Result<rusqlite::Connection> {
    register_sqlite_vec();
    let mut db = rusqlite::Connection::open(db_file_path(path_to_db_dir))?;
    configure_connection(&mut db)?;
    Ok(db)
}

pub async fn async_db(path_to_db_dir: &str) -> anyhow::Result<Connection, anyhow::Error> {
    register_sqlite_vec();
    let db = Connection::open(db_file_path(path_to_db_dir)).await?;
    db.call(configure_connection).await?;

    Ok(db)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A pre-migration `loop` table has a nullable `system_prompt`. The
    /// baseline migration must tighten it to NOT NULL and drop the loops (and
    /// their channel links) that never had a prompt.
    #[tokio::test]
    async fn migration_makes_loop_system_prompt_required() {
        let dir = tempfile::tempdir().unwrap();
        let db = async_db(dir.path().to_str().unwrap()).await.unwrap();

        db.call(|conn| {
            initialize_db(conn)?;

            // Revert just the loop table to its old nullable form to simulate
            // an upgrade, then forget that the baseline migration ran so it
            // runs again.
            conn.execute_batch(
                "DROP TABLE loop_channel;
                 DROP TABLE loop;
                 CREATE TABLE loop (
                     id TEXT PRIMARY KEY,
                     system_prompt TEXT,
                     tools TEXT NOT NULL,
                     created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
                 );
                 CREATE TABLE loop_channel (
                     loop_id TEXT NOT NULL REFERENCES loop(id),
                     channel_id TEXT NOT NULL REFERENCES channel(id),
                     position INTEGER NOT NULL,
                     PRIMARY KEY (loop_id, channel_id)
                 );
                 INSERT INTO channel (id, source) VALUES ('alpha', 'socket');
                 INSERT INTO loop (id, system_prompt, tools)
                     VALUES ('kept', 'Do the thing.', '[\"bash\"]');
                 INSERT INTO loop (id, system_prompt, tools)
                     VALUES ('dropped', NULL, '[\"bash\"]');
                 INSERT INTO loop_channel (loop_id, channel_id, position)
                     VALUES ('kept', 'alpha', 0), ('dropped', 'alpha', 0);
                 DELETE FROM schema_migrations;",
            )?;

            initialize_db(conn)?;

            let not_null: bool = conn
                .query_row(
                    "SELECT \"notnull\" = 1 FROM pragma_table_info('loop') WHERE name = 'system_prompt'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert!(not_null, "system_prompt should be NOT NULL after migrating");

            let ids: Vec<String> = conn
                .prepare("SELECT id FROM loop ORDER BY id")
                .unwrap()
                .query_map([], |row| row.get(0))
                .unwrap()
                .filter_map(|row| row.ok())
                .collect();
            assert_eq!(ids, vec!["kept"]);

            // The title migration backfills pre-existing loops with a
            // placeholder so the required column can be added.
            let title: String = conn
                .query_row("SELECT title FROM loop WHERE id = 'kept'", [], |row| {
                    row.get(0)
                })
                .unwrap();
            assert_eq!(title, "Untitled loop");

            let links: i64 = conn
                .query_row("SELECT COUNT(*) FROM loop_channel", [], |row| row.get(0))
                .unwrap();
            assert_eq!(
                links, 1,
                "the dropped loop's channel link should be removed"
            );

            Ok::<_, migrations::MigrationError>(())
        })
        .await
        .unwrap();
    }

    /// `migrate` is idempotent and records what it applied, and `rollback`
    /// undoes the most recent migration.
    #[tokio::test]
    async fn migrate_records_and_rolls_back_migrations() {
        let dir = tempfile::tempdir().unwrap();
        let db = async_db(dir.path().to_str().unwrap()).await.unwrap();

        db.call(|conn| {
            let applied = migrations::migrate(conn).map_err(migrations::db_error)?;
            assert_eq!(applied.len(), migrations::all().len());

            // A second run has nothing to do.
            let again = migrations::migrate(conn).map_err(migrations::db_error)?;
            assert!(again.is_empty());

            let status = migrations::status(conn).map_err(migrations::db_error)?;
            assert!(status.pending.is_empty());
            assert_eq!(status.applied.len(), migrations::all().len());

            let rolled_back = migrations::rollback(conn, 1).map_err(migrations::db_error)?;
            assert_eq!(rolled_back.len(), 1);

            let status = migrations::status(conn).map_err(migrations::db_error)?;
            assert_eq!(status.pending.len(), 1);

            Ok::<_, migrations::MigrationError>(())
        })
        .await
        .unwrap();
    }

    /// Connections are configured for concurrent access: WAL journal mode and
    /// NORMAL synchronous.
    #[tokio::test]
    async fn async_db_enables_wal() {
        let dir = tempfile::tempdir().unwrap();
        let db = async_db(dir.path().to_str().unwrap()).await.unwrap();

        let (journal_mode, synchronous): (String, i64) = db
            .call(|conn| {
                let journal_mode: String =
                    conn.query_row("PRAGMA journal_mode", [], |row| row.get(0))?;
                let synchronous: i64 =
                    conn.query_row("PRAGMA synchronous", [], |row| row.get(0))?;
                Ok::<_, rusqlite::Error>((journal_mode, synchronous))
            })
            .await
            .unwrap();

        assert_eq!(journal_mode.to_lowercase(), "wal");
        assert_eq!(synchronous, 1, "synchronous should be NORMAL");
    }

    /// A read transaction on one connection must not block a write on another.
    #[test]
    fn wal_reader_does_not_block_writer() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_str().unwrap();
        let setup = open_db(path).unwrap();
        initialize_db(&setup).unwrap();
        drop(setup);

        let reader = open_db(path).unwrap();
        let writer = open_db(path).unwrap();

        reader.execute_batch("BEGIN DEFERRED").unwrap();
        let _: i64 = reader
            .query_row("SELECT COUNT(*) FROM metric_event", [], |row| row.get(0))
            .unwrap();

        writer
            .execute(
                "INSERT INTO metric_event (input, output, cache_read, cache_write) \
                 VALUES (1, 2, 3, 4)",
                [],
            )
            .unwrap();

        reader.execute_batch("COMMIT").unwrap();

        let count: i64 = reader
            .query_row("SELECT COUNT(*) FROM metric_event", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 1);
    }
}
