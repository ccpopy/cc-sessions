//! Current Codex Desktop SQLite state that is keyed directly by a Core thread id.
//!
//! These stores are not part of Codex Core's `state_5.sqlite`. Desktop keeps its own persisted
//! catalog and generated turn summaries under `.codex/sqlite` (production `codex.db` and
//! `codex-thread-summaries.db`, plus legacy dev variants `codex-dev.db` /
//! `codex-thread-summaries-dev.db`); leaving rows behind after deleting the Core rollout creates
//! stale ghost entries that survive a Desktop restart.

use std::fs;
use std::path::Path;
use std::time::Duration;

use rusqlite::{params, Connection, OpenFlags, TransactionBehavior};

use crate::error::{AppError, AppResult};

const DESKTOP_SQLITE_DIR: &str = "sqlite";
const THREAD_CATALOG_DBS: &[&str] = &["codex.db", "codex-dev.db"];
const THREAD_CATALOG_TABLES: &[&str] = &[
    "local_thread_catalog",
    "automation_runs",
    "active_chat_turns",
    "inbox_items",
    "live_visualization_suggestions",
    "local_thread_catalog_scan_entries",
    "thread_timeline_ledger",
];
const THREAD_SUMMARIES_DBS: &[&str] =
    &["codex-thread-summaries.db", "codex-thread-summaries-dev.db"];
const THREAD_SUMMARIES_TABLES: &[&str] = &["thread_turn_summaries"];

pub(super) fn clear_deleted_thread_rows(codex: &Path, thread_ids: &[String]) -> AppResult<()> {
    if thread_ids.is_empty() {
        return Ok(());
    }
    for db_name in THREAD_CATALOG_DBS {
        clear_tables_in_store(codex, db_name, THREAD_CATALOG_TABLES, thread_ids)?;
    }
    for db_name in THREAD_SUMMARIES_DBS {
        clear_tables_in_store(codex, db_name, THREAD_SUMMARIES_TABLES, thread_ids)?;
    }
    Ok(())
}

pub(super) fn sync_moved_thread_cwd(
    codex: &Path,
    thread_ids: &[String],
    new_cwd: &str,
) -> AppResult<()> {
    if thread_ids.is_empty() || new_cwd.trim().is_empty() {
        return Ok(());
    }
    for db_name in THREAD_CATALOG_DBS {
        let database_path = codex.join(DESKTOP_SQLITE_DIR).join(db_name);
        let metadata = match fs::symlink_metadata(&database_path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        if !metadata.is_file() || crate::path_safety::metadata_is_link_or_reparse(&metadata) {
            return Err(AppError::Path(format!(
                "Codex Desktop 数据库不是普通文件: {}",
                database_path.to_string_lossy()
            )));
        }
        let mut connection = Connection::open_with_flags(
            &database_path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        connection.busy_timeout(Duration::from_secs(5))?;
        if !table_exists(&connection, "local_thread_catalog")?
            || !column_exists(&connection, "local_thread_catalog", "thread_id")?
            || !column_exists(&connection, "local_thread_catalog", "cwd")?
        {
            continue;
        }
        let has_host_id = column_exists(&connection, "local_thread_catalog", "host_id")?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let sql = if has_host_id {
            "UPDATE local_thread_catalog SET cwd = ?1 WHERE thread_id = ?2 AND host_id = 'local'"
        } else {
            "UPDATE local_thread_catalog SET cwd = ?1 WHERE thread_id = ?2"
        };
        for thread_id in thread_ids {
            transaction.execute(sql, params![new_cwd, thread_id])?;
        }
        transaction.commit()?;
    }
    Ok(())
}

fn clear_tables_in_store(
    codex: &Path,
    database_name: &str,
    table_names: &[&str],
    thread_ids: &[String],
) -> AppResult<()> {
    let database_path = codex.join(DESKTOP_SQLITE_DIR).join(database_name);
    let metadata = match fs::symlink_metadata(&database_path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    if !metadata.is_file() || crate::path_safety::metadata_is_link_or_reparse(&metadata) {
        return Err(AppError::Path(format!(
            "Codex Desktop 数据库不是普通文件: {}",
            database_path.to_string_lossy()
        )));
    }

    let mut connection = Connection::open_with_flags(
        &database_path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    connection.busy_timeout(Duration::from_secs(5))?;

    let mut targets = Vec::new();
    for &table_name in table_names {
        if !table_exists(&connection, table_name)? {
            continue;
        }
        if !column_exists(&connection, table_name, "thread_id")? {
            if table_name == "local_thread_catalog" || table_name == "thread_turn_summaries" {
                return Err(AppError::Other(format!(
                    "Codex Desktop 数据库表 {table_name} 缺少 thread_id 字段: {}",
                    database_path.to_string_lossy()
                )));
            }
            continue;
        }
        targets.push(table_name);
    }
    if targets.is_empty() {
        return Ok(());
    }

    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    for table_name in targets {
        let sql = format!("DELETE FROM {table_name} WHERE thread_id = ?1");
        for thread_id in thread_ids {
            transaction.execute(&sql, [thread_id])?;
        }
    }
    transaction.commit()?;
    Ok(())
}

fn table_exists(connection: &Connection, table_name: &str) -> AppResult<bool> {
    Ok(connection.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = ?1
        )",
        [table_name],
        |row| row.get(0),
    )?)
}

fn column_exists(connection: &Connection, table_name: &str, column_name: &str) -> AppResult<bool> {
    // Identifiers come only from the private constants above; values remain bound parameters.
    let pragma = format!("PRAGMA table_info({table_name})");
    let mut statement = connection.prepare(&pragma)?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let current: String = row.get(1)?;
        if current == column_name {
            return Ok(true);
        }
    }
    Ok(false)
}
