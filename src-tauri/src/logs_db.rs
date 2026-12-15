use std::fs;
use std::path::Path;

use rusqlite::{Connection, OpenFlags};

use crate::error::AppResult;
use crate::state_db::ReadOnlyConnection;

pub fn open(codex_dir: &Path) -> AppResult<Connection> {
    let path = crate::paths::logs_db_path(codex_dir)?;
    let existed = path.is_file() && fs::metadata(&path).map(|m| m.len() > 0).unwrap_or(false);
    let conn = Connection::open_with_flags(
        &path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    // 保留已有库的 journal_mode（避免覆盖 codex migrate-nfs-db 切成的 DELETE 模式）。
    if !existed {
        conn.pragma_update(None, "journal_mode", "WAL")?;
    }
    Ok(conn)
}

pub fn open_ro(codex_dir: &Path) -> AppResult<ReadOnlyConnection> {
    crate::state_db::open_ro_db(codex_dir, "logs_2.sqlite")
}

#[allow(dead_code)]
pub fn count_for_thread(conn: &Connection, thread_id: &str) -> AppResult<i64> {
    let n: i64 = conn.query_row(
        "SELECT COUNT(*) FROM logs WHERE thread_id = ?",
        [thread_id],
        |r| r.get(0),
    )?;
    Ok(n)
}
