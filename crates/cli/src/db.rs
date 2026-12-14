use std::ffi::CString;
use std::io::{self, IsTerminal, Read};
use std::path::Path;

use anyhow::{Context, Result, bail};
use clap::Subcommand;
use rustyline::DefaultEditor;
use rustyline::error::ReadlineError;
use tokio_rusqlite::ffi;
use tokio_rusqlite::rusqlite::types::ValueRef;
use tokio_rusqlite::rusqlite::{self, Connection};

use hq::core::db::{db_file_path, open_db};

#[derive(Subcommand)]
pub enum DbCommand {
    /// Open an interactive SQL shell on the hq database
    ///
    /// The shell opens the same SQLite file as the rest of the CLI, with the
    /// sqlite-vec extension loaded, so it runs with the CLI's own file access
    /// and can query vector tables too.
    Shell {
        /// Execute the given SQL and exit
        #[arg(short = 'c', long)]
        command: Option<String>,
    },
}

pub fn run(vec_db_path: &str, command: DbCommand) -> Result<()> {
    match command {
        DbCommand::Shell { command } => shell(vec_db_path, command),
    }
}

fn shell(vec_db_path: &str, command: Option<String>) -> Result<()> {
    let db_path = db_file_path(vec_db_path);
    if !Path::new(&db_path).exists() {
        bail!("Database not found at {db_path}. Run `hq init --db` or `hq migrate` first.");
    }

    let conn = open_db(vec_db_path).with_context(|| format!("Failed to open {db_path}"))?;

    if let Some(sql) = command {
        return execute_input(&conn, &sql);
    }

    if io::stdin().is_terminal() {
        interactive(&conn, &db_path)
    } else {
        let mut input = String::new();
        io::stdin().read_to_string(&mut input)?;
        execute_input(&conn, &input)
    }
}

fn interactive(conn: &Connection, db_path: &str) -> Result<()> {
    let mut editor = DefaultEditor::new().context("Failed to start the line editor")?;
    println!("SQLite {} (hq database: {db_path})", rusqlite::version());
    println!("Type \".help\" for usage hints.");

    let mut buffer = String::new();
    loop {
        let prompt = if buffer.trim().is_empty() {
            "hq db> "
        } else {
            "   ...> "
        };

        match editor.readline(prompt) {
            Ok(line) => {
                let _ = editor.add_history_entry(line.as_str());
                let trimmed = line.trim();

                if buffer.trim().is_empty() {
                    if trimmed.is_empty() {
                        buffer.clear();
                        continue;
                    }
                    if trimmed.starts_with('.') {
                        buffer.clear();
                        match meta_command(conn, trimmed) {
                            Ok(MetaResult::Exit) => break,
                            Ok(MetaResult::Continue) => {}
                            Err(e) => eprintln!("Error: {e}"),
                        }
                        continue;
                    }
                }

                if !buffer.is_empty() {
                    buffer.push('\n');
                }
                buffer.push_str(&line);

                while let Some(end) = statement_end(&buffer) {
                    let statement: String = buffer.drain(..=end).collect();
                    if let Err(e) = execute_statement(conn, &statement) {
                        eprintln!("Error: {e}");
                    }
                }
            }
            Err(ReadlineError::Interrupted) => buffer.clear(),
            Err(ReadlineError::Eof) => {
                if has_sql(&buffer)
                    && let Err(e) = execute_statement(conn, &buffer)
                {
                    eprintln!("Error: {e}");
                }
                break;
            }
            Err(e) => {
                eprintln!("Error: {e}");
                break;
            }
        }
    }

    Ok(())
}

/// Execute a script, one statement (or dot command) at a time.
fn execute_input(conn: &Connection, input: &str) -> Result<()> {
    let mut buffer = String::new();
    for line in input.lines() {
        let trimmed = line.trim();
        if buffer.trim().is_empty() && trimmed.starts_with('.') {
            buffer.clear();
            if matches!(meta_command(conn, trimmed)?, MetaResult::Exit) {
                break;
            }
            continue;
        }

        if !buffer.is_empty() {
            buffer.push('\n');
        }
        buffer.push_str(line);

        while let Some(end) = statement_end(&buffer) {
            let statement: String = buffer.drain(..=end).collect();
            execute_statement(conn, &statement)?;
        }
    }

    if has_sql(&buffer) {
        execute_statement(conn, &buffer)?;
    }

    Ok(())
}

/// Run one SQL statement, printing any rows it returns.
fn execute_statement(conn: &Connection, sql: &str) -> Result<()> {
    if !has_sql(sql) {
        return Ok(());
    }

    let mut stmt = conn.prepare(sql)?;
    if stmt.column_count() == 0 {
        stmt.execute([])?;
        return Ok(());
    }

    let columns: Vec<String> = stmt.column_names().iter().map(|s| s.to_string()).collect();
    let mut rows: Vec<Vec<String>> = Vec::new();
    {
        let mut query = stmt.query([])?;
        while let Some(row) = query.next()? {
            let mut values = Vec::with_capacity(columns.len());
            for i in 0..columns.len() {
                values.push(format_value(row.get_ref(i)?));
            }
            rows.push(values);
        }
    }
    print_table(&columns, &rows);

    Ok(())
}

fn format_value(value: ValueRef<'_>) -> String {
    match value {
        ValueRef::Null => "NULL".to_string(),
        ValueRef::Integer(i) => i.to_string(),
        ValueRef::Real(f) => f.to_string(),
        ValueRef::Text(bytes) => String::from_utf8_lossy(bytes).into_owned(),
        ValueRef::Blob(bytes) => format!("<{} bytes>", bytes.len()),
    }
}

fn print_table(columns: &[String], rows: &[Vec<String>]) {
    if rows.is_empty() {
        return;
    }

    let mut widths: Vec<usize> = columns.iter().map(|c| c.chars().count()).collect();
    for row in rows {
        for (i, value) in row.iter().enumerate() {
            widths[i] = widths[i].max(value.chars().count());
        }
    }

    print_row(&widths, columns);
    let separator: Vec<String> = widths.iter().map(|w| "-".repeat(*w)).collect();
    print_row(&widths, &separator);
    for row in rows {
        print_row(&widths, row);
    }
}

fn print_row(widths: &[usize], values: &[String]) {
    let mut line = String::new();
    for (i, value) in values.iter().enumerate() {
        if i > 0 {
            line.push_str("  ");
        }
        line.push_str(value);
        let padding = widths[i].saturating_sub(value.chars().count());
        line.extend(std::iter::repeat_n(' ', padding));
    }
    println!("{}", line.trim_end());
}

/// Index of the first semicolon that terminates a complete SQL statement.
///
/// Semicolons inside string literals or `BEGIN ... END` trigger bodies do not
/// terminate the statement; `sqlite3_complete` decides where the real boundary
/// is.
fn statement_end(sql: &str) -> Option<usize> {
    sql.char_indices()
        .filter(|(_, ch)| *ch == ';')
        .find(|(i, _)| is_complete(&sql[..=*i]))
        .map(|(i, _)| i)
}

fn is_complete(sql: &str) -> bool {
    let Ok(c_sql) = CString::new(sql) else {
        return false;
    };
    unsafe { ffi::sqlite3_complete(c_sql.as_ptr()) != 0 }
}

/// Whether `sql` contains anything besides whitespace and comments.
fn has_sql(sql: &str) -> bool {
    let bytes = sql.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b' ' | b'\t' | b'\r' | b'\n' => i += 1,
            b'-' if bytes.get(i + 1) == Some(&b'-') => {
                i += 2;
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                i += 2;
                while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                    i += 1;
                }
                i = (i + 2).min(bytes.len());
            }
            b';' => i += 1,
            _ => return true,
        }
    }
    false
}

enum MetaResult {
    Continue,
    Exit,
}

fn meta_command(conn: &Connection, line: &str) -> Result<MetaResult> {
    let (name, rest) = match line.split_once(char::is_whitespace) {
        Some((name, rest)) => (name, rest.trim()),
        None => (line, ""),
    };

    match name {
        ".quit" | ".exit" => Ok(MetaResult::Exit),
        ".help" => {
            println!("{HELP}");
            Ok(MetaResult::Continue)
        }
        ".tables" => {
            let pattern = like_pattern(rest);
            let mut stmt = conn.prepare(
                "SELECT name FROM sqlite_master \
                 WHERE type IN ('table', 'view') AND name NOT LIKE 'sqlite_%' \
                 AND (?1 = '' OR name LIKE ?1) \
                 ORDER BY name",
            )?;
            let names = stmt.query_map([pattern.as_str()], |row| row.get::<_, String>(0))?;
            for name in names {
                println!("{}", name?);
            }
            Ok(MetaResult::Continue)
        }
        ".schema" => {
            let pattern = like_pattern(rest);
            let mut stmt = conn.prepare(
                "SELECT sql FROM sqlite_master \
                 WHERE sql IS NOT NULL AND (?1 = '' OR name LIKE ?1) \
                 ORDER BY type DESC, name",
            )?;
            let statements = stmt.query_map([pattern.as_str()], |row| row.get::<_, String>(0))?;
            for sql in statements {
                println!("{};", sql?);
            }
            Ok(MetaResult::Continue)
        }
        _ => {
            eprintln!("Unknown command: {name}. Type \".help\" for usage hints.");
            Ok(MetaResult::Continue)
        }
    }
}

fn like_pattern(term: &str) -> String {
    if term.is_empty() {
        String::new()
    } else {
        format!("%{term}%")
    }
}

const HELP: &str = "\
.help              Show this message
.tables [PATTERN]  List tables and views
.schema [PATTERN]  Show CREATE statements
.quit, .exit       Exit the shell

SQL statements may span multiple lines and end with a semicolon.";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn statement_end_ignores_semicolons_inside_strings() {
        let sql = "INSERT INTO t VALUES ('a;b'); SELECT 1;";
        let end = statement_end(sql).unwrap();
        assert_eq!(&sql[..=end], "INSERT INTO t VALUES ('a;b');");
    }

    #[test]
    fn has_sql_ignores_comments_and_whitespace() {
        assert!(!has_sql("  -- a comment\n /* another */ \n ;"));
        assert!(has_sql("-- a comment\nSELECT 1;"));
    }

    #[test]
    fn execute_input_runs_multiple_statements() {
        let conn = Connection::open_in_memory().unwrap();
        execute_input(
            &conn,
            "CREATE TABLE t (id INTEGER);\nINSERT INTO t VALUES (1);\nINSERT INTO t VALUES (2);\n",
        )
        .unwrap();

        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM t", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 2);
    }
}
