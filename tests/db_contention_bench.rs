//! Small before/after benchmark for the SQLite contention fix.
//!
//! Run with:
//!
//! ```text
//! cargo test --test db_contention_bench -- --ignored --nocapture
//! ```
//!
//! "Before" is the old configuration: rollback journal (`DELETE`),
//! `synchronous=FULL`, and a fresh connection per `hq` CLI invocation.
//! "After" is WAL, `synchronous=NORMAL`, and a shared connection.

use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, Instant};

use tempfile::TempDir;
use tokio_rusqlite::Connection;
use tokio_rusqlite::rusqlite::{self, params};

#[derive(Clone, Copy)]
struct Config {
    name: &'static str,
    journal_mode: &'static str,
    synchronous: &'static str,
}

const BEFORE: Config = Config {
    name: "before (DELETE + FULL)",
    journal_mode: "DELETE",
    synchronous: "FULL",
};

const AFTER: Config = Config {
    name: "after  (WAL + NORMAL)",
    journal_mode: "WAL",
    synchronous: "NORMAL",
};

const CREATE_TABLE: &str = "
    CREATE TABLE IF NOT EXISTS metric_event (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        input INTEGER NOT NULL DEFAULT 0,
        output INTEGER NOT NULL DEFAULT 0,
        cache_read INTEGER NOT NULL DEFAULT 0,
        cache_write INTEGER NOT NULL DEFAULT 0,
        reasoning INTEGER
    );
";

fn configure(conn: &rusqlite::Connection, cfg: &Config) {
    conn.busy_timeout(Duration::from_secs(5)).unwrap();
    conn.execute_batch(&format!(
        "PRAGMA journal_mode={}; PRAGMA synchronous={};",
        cfg.journal_mode, cfg.synchronous
    ))
    .unwrap();
}

fn open(path: &str, cfg: &Config) -> rusqlite::Connection {
    let conn = rusqlite::Connection::open(path).unwrap();
    configure(&conn, cfg);
    conn.execute_batch(CREATE_TABLE).unwrap();
    conn
}

fn insert_metric(conn: &rusqlite::Connection, value: i64) {
    conn.execute(
        "INSERT INTO metric_event (input, output, cache_read, cache_write) \
         VALUES (?1, ?2, ?3, ?4)",
        params![value, value, value, value],
    )
    .unwrap();
}

/// 500 lm-proxy metric webhooks, each its own commit.
fn bench_sequential_inserts(cfg: &Config) -> Duration {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("bench.db");
    let conn = open(path.to_str().unwrap(), cfg);

    let start = Instant::now();
    for i in 0..500 {
        insert_metric(&conn, i);
    }
    start.elapsed()
}

/// One writer inserts while another connection holds a read transaction open
/// for 150ms (simulating a slow search or metrics query).
fn bench_reader_blocks_writer(cfg: &Config) -> Duration {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("bench.db");
    let writer = open(path.to_str().unwrap(), cfg);
    let reader = open(path.to_str().unwrap(), cfg);
    insert_metric(&writer, 0);

    let reader_ready = Arc::new(Barrier::new(2));
    let reader_done = Arc::new(Barrier::new(2));
    let hold = Duration::from_millis(150);

    let reader_thread = {
        let ready = Arc::clone(&reader_ready);
        let done = Arc::clone(&reader_done);
        thread::spawn(move || {
            reader.execute_batch("BEGIN DEFERRED").unwrap();
            let _: i64 = reader
                .query_row("SELECT COUNT(*) FROM metric_event", [], |row| row.get(0))
                .unwrap();
            ready.wait();
            thread::sleep(hold);
            reader.execute_batch("COMMIT").unwrap();
            done.wait();
        })
    };

    reader_ready.wait();
    let start = Instant::now();
    insert_metric(&writer, 1);
    let elapsed = start.elapsed();
    reader_done.wait();
    reader_thread.join().unwrap();
    elapsed
}

/// Two connections (server + in-process `hq` CLI) writing concurrently, 100
/// commits each.
fn bench_concurrent_writers(cfg: &Config) -> (Duration, usize) {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("bench.db");
    let a = open(path.to_str().unwrap(), cfg);
    let b = open(path.to_str().unwrap(), cfg);
    let barrier = Arc::new(Barrier::new(2));

    let start = Instant::now();
    let handles: Vec<_> = [a, b]
        .into_iter()
        .map(|conn| {
            let barrier = Arc::clone(&barrier);
            thread::spawn(move || {
                barrier.wait();
                let mut errors = 0;
                for i in 0..100 {
                    if conn
                        .execute(
                            "INSERT INTO metric_event (input, output, cache_read, cache_write) \
                             VALUES (?1, ?2, ?3, ?4)",
                            params![i, i, i, i],
                        )
                        .is_err()
                    {
                        errors += 1;
                    }
                }
                errors
            })
        })
        .collect();
    let errors: usize = handles.into_iter().map(|h| h.join().unwrap()).sum();
    (start.elapsed(), errors)
}

/// A `hq` CLI invocation opening a fresh connection each time vs reusing one
/// shared connection, 30 inserts.
async fn bench_cli_invocations(cfg: &Config, shared: bool) -> Duration {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("bench.db").to_str().unwrap().to_string();

    let setup = Connection::open(&path).await.unwrap();
    setup
        .call(move |conn| {
            conn.busy_timeout(Duration::from_secs(5))?;
            conn.execute_batch(CREATE_TABLE)?;
            Ok::<_, rusqlite::Error>(())
        })
        .await
        .unwrap();
    drop(setup);

    let start = Instant::now();
    if shared {
        let conn = Connection::open(&path).await.unwrap();
        let cfg = *cfg;
        conn.call(move |conn| {
            configure(conn, &cfg);
            Ok::<_, rusqlite::Error>(())
        })
        .await
        .unwrap();
        for i in 0..30 {
            conn.call(move |conn| {
                insert_metric(conn, i);
                Ok::<_, rusqlite::Error>(())
            })
            .await
            .unwrap();
        }
    } else {
        for i in 0..30 {
            let conn = Connection::open(&path).await.unwrap();
            let cfg = *cfg;
            conn.call(move |conn| {
                configure(conn, &cfg);
                Ok::<_, rusqlite::Error>(())
            })
            .await
            .unwrap();
            conn.call(move |conn| {
                insert_metric(conn, i);
                Ok::<_, rusqlite::Error>(())
            })
            .await
            .unwrap();
        }
    }
    start.elapsed()
}

fn report(label: &str, before: Duration, after: Duration, before_note: &str, after_note: &str) {
    let speedup = before.as_secs_f64() / after.as_secs_f64().max(f64::EPSILON);
    println!(
        "{label}\n  {:<26} {:>9.2} ms{before_note}\n  {:<26} {:>9.2} ms{after_note}\n  speedup: {:.1}x\n",
        BEFORE.name,
        before.as_secs_f64() * 1000.0,
        AFTER.name,
        after.as_secs_f64() * 1000.0,
        speedup,
    );
}

#[test]
#[ignore = "timing benchmark; run explicitly with --ignored --nocapture"]
fn db_contention_before_after() {
    println!("\n=== DB contention benchmark ===");

    let before = bench_sequential_inserts(&BEFORE);
    let after = bench_sequential_inserts(&AFTER);
    let before_note = format!("  ({} rows/s)", (500.0 / before.as_secs_f64()).round());
    let after_note = format!("  ({} rows/s)", (500.0 / after.as_secs_f64()).round());
    report(
        "1. 500 sequential metric inserts (one commit per row)",
        before,
        after,
        &before_note,
        &after_note,
    );

    let before = bench_reader_blocks_writer(&BEFORE);
    let after = bench_reader_blocks_writer(&AFTER);
    report(
        "2. Insert while another connection holds a 150ms read transaction",
        before,
        after,
        "",
        "",
    );

    let (before, before_errors) = bench_concurrent_writers(&BEFORE);
    let (after, after_errors) = bench_concurrent_writers(&AFTER);
    let before_note = format!("  (errors: {before_errors})");
    let after_note = format!("  (errors: {after_errors})");
    report(
        "3. Two connections writing concurrently (100 commits each)",
        before,
        after,
        &before_note,
        &after_note,
    );

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let before = rt.block_on(bench_cli_invocations(&BEFORE, false));
    let after = rt.block_on(bench_cli_invocations(&AFTER, true));
    report(
        "4. 30 hq CLI-style inserts: new connection per call vs shared",
        before,
        after,
        "",
        "",
    );
}
