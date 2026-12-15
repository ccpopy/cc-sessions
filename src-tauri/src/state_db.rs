use std::fs;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OpenFlags};

use crate::error::{AppError, AppResult};
use crate::paths;

pub struct ReadOnlyConnection {
    conn: Connection,
    _snapshot: Option<SqliteSnapshot>,
}

impl Deref for ReadOnlyConnection {
    type Target = Connection;

    fn deref(&self) -> &Self::Target {
        &self.conn
    }
}

struct SqliteSnapshot {
    dir: PathBuf,
}

impl Drop for SqliteSnapshot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

pub fn open(codex_dir: &Path) -> AppResult<Connection> {
    let path = paths::state_db_path(codex_dir)?;
    let existed = path.is_file() && fs::metadata(&path).map(|m| m.len() > 0).unwrap_or(false);
    let conn = Connection::open_with_flags(
        &path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    // 已有库保留其既有 journal_mode（兼容 codex migrate-nfs-db 切成的 DELETE 等模式），
    // 仅在新建/空库时初始化为 WAL。
    if !existed {
        conn.pragma_update(None, "journal_mode", "WAL")?;
    }
    conn.pragma_update(None, "foreign_keys", "ON")?;
    Ok(conn)
}

pub fn open_ro(codex_dir: &Path) -> AppResult<ReadOnlyConnection> {
    open_ro_db(codex_dir, "state_5.sqlite")
}

pub(crate) fn open_ro_db(codex_dir: &Path, db_name: &str) -> AppResult<ReadOnlyConnection> {
    let source = match db_name {
        "state_5.sqlite" => paths::state_db_path(codex_dir)?,
        "logs_2.sqlite" => paths::logs_db_path(codex_dir)?,
        _ => paths::codex_sqlite_dir(codex_dir)?.join(db_name),
    };
    open_ro_at(source, db_name)
}

pub(crate) fn open_ro_at(source: PathBuf, db_name: &str) -> AppResult<ReadOnlyConnection> {
    let (db_path, snapshot) = if paths::is_wsl_unc_path(&source) {
        snapshot_sqlite_db(
            source
                .parent()
                .ok_or_else(|| AppError::Path("SQLite 路径缺少父目录".into()))?,
            db_name,
        )?
    } else {
        (source, None)
    };
    let conn = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    Ok(ReadOnlyConnection {
        conn,
        _snapshot: snapshot,
    })
}

const PROBE_SNAPSHOT_MAX_BYTES: u64 = 64 * 1024 * 1024;

/// Strictly side-effect-free read-only probe for SQLite databases.
///
/// Never creates/touches `-shm` or modifies the target database/WAL mtime:
/// - When no non-empty `-wal` exists on a local filesystem, opens directly with `?mode=ro&immutable=1`.
/// - When a non-empty `-wal` exists (or on WSL UNC), copies db + sidecars to a temporary snapshot
///   (up to `PROBE_SNAPSHOT_MAX_BYTES`) so latest WAL commits are visible without touching the
///   original directory or `-shm`. Falls back to direct read-only open only for oversized DBs.
pub(crate) fn open_ro_probe_at(source: &Path) -> AppResult<ReadOnlyConnection> {
    let db_name = source
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("state_5.sqlite");
    let wal_path = sqlite_sidecar_path(source, "-wal");
    let has_nonempty_wal = fs::metadata(&wal_path)
        .map(|meta| meta.is_file() && meta.len() > 0)
        .unwrap_or(false);

    if paths::is_wsl_unc_path(source) {
        return open_ro_at(source.to_path_buf(), db_name);
    }

    if !has_nonempty_wal {
        if let Ok(conn) = open_ro_immutable(source) {
            return Ok(ReadOnlyConnection {
                conn,
                _snapshot: None,
            });
        }
    }

    let db_bytes = fs::metadata(source).map(|meta| meta.len()).unwrap_or(0);
    let wal_bytes = fs::metadata(&wal_path).map(|meta| meta.len()).unwrap_or(0);
    if has_nonempty_wal && db_bytes.saturating_add(wal_bytes) <= PROBE_SNAPSHOT_MAX_BYTES {
        if let Some(parent) = source.parent() {
            if let Ok((snapshot_db, snapshot)) = snapshot_sqlite_db(parent, db_name) {
                if let Ok(conn) = Connection::open_with_flags(
                    snapshot_db,
                    OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
                ) {
                    return Ok(ReadOnlyConnection {
                        conn,
                        _snapshot: snapshot,
                    });
                }
            }
        }
    }

    let conn = Connection::open_with_flags(
        source,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    Ok(ReadOnlyConnection {
        conn,
        _snapshot: None,
    })
}

fn open_ro_immutable(source: &Path) -> AppResult<Connection> {
    let canonical = source.canonicalize()?;
    let clean = PathBuf::from(paths::strip_verbatim(&canonical.to_string_lossy()));
    let mut uri = url::Url::from_file_path(&clean)
        .map_err(|_| AppError::Path(format!("无法构造只读 SQLite URI: {}", source.display())))?;
    uri.query_pairs_mut()
        .append_pair("mode", "ro")
        .append_pair("immutable", "1");
    let conn = Connection::open_with_flags(
        uri.as_str(),
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_URI
            | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    Ok(conn)
}

pub fn count_threads(codex_dir: &Path) -> AppResult<u32> {
    let conn = open_ro(codex_dir)?;
    let n: u32 = conn.query_row("SELECT COUNT(*) FROM threads", [], |r| r.get(0))?;
    Ok(n)
}

pub fn count_threads_at(db_path: &Path) -> AppResult<u32> {
    let conn = open_ro_probe_at(db_path)?;
    let n: u32 = conn.query_row("SELECT COUNT(*) FROM threads", [], |r| r.get(0))?;
    Ok(n)
}

fn snapshot_sqlite_db(
    source_dir: &Path,
    db_name: &str,
) -> AppResult<(PathBuf, Option<SqliteSnapshot>)> {
    let source_db = source_dir.join(db_name);
    let snapshot_dir = std::env::temp_dir().join(format!(
        "cc-session-manager-sqlite-{}-{}-{}",
        sanitize_snapshot_name(db_name),
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    fs::create_dir_all(&snapshot_dir)?;

    let snapshot_db = snapshot_dir.join(db_name);
    copy_sqlite_file(&source_db, &snapshot_db, true)?;
    copy_sqlite_file(
        &sqlite_sidecar_path(&source_db, "-wal"),
        &sqlite_sidecar_path(&snapshot_db, "-wal"),
        false,
    )?;
    copy_sqlite_file(
        &sqlite_sidecar_path(&source_db, "-shm"),
        &sqlite_sidecar_path(&snapshot_db, "-shm"),
        false,
    )?;

    Ok((snapshot_db, Some(SqliteSnapshot { dir: snapshot_dir })))
}

fn copy_sqlite_file(source: &Path, dest: &Path, required: bool) -> AppResult<()> {
    let attempts = if required { 6 } else { 1 };
    let mut last_err: Option<std::io::Error> = None;
    for attempt in 0..attempts {
        match fs::copy(source, dest) {
            Ok(_) => return Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound && !required => return Ok(()),
            Err(err) => {
                last_err = Some(err);
                if attempt + 1 < attempts {
                    if let Some(parent) = source.parent() {
                        let _ = fs::read_dir(parent).map(|entries| entries.count());
                    }
                    thread::sleep(Duration::from_millis(250));
                }
            }
        }
    }
    let Some(err) = last_err else {
        return Ok(());
    };
    if err.kind() == std::io::ErrorKind::NotFound {
        return Err(AppError::NotFound(format!(
            "SQLite 文件不存在，无法创建只读快照: {}",
            source.to_string_lossy()
        )));
    }
    Err(AppError::Other(format!(
        "复制 SQLite 只读快照失败: {} -> {} ({})",
        source.to_string_lossy(),
        dest.to_string_lossy(),
        err
    )))
}

fn sqlite_sidecar_path(db_path: &Path, suffix: &str) -> PathBuf {
    PathBuf::from(format!("{}{}", db_path.to_string_lossy(), suffix))
}

fn sanitize_snapshot_name(name: &str) -> String {
    name.chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nested_sqlite_reads_writes_and_validates_without_moving_session_root() -> AppResult<()> {
        let root = std::env::temp_dir().join(format!(
            "cc-state-layout-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(root.join("sqlite"))?;
        fs::create_dir_all(root.join("sessions"))?;
        let database = root.join("sqlite/state_5.sqlite");
        let seed = Connection::open(&database)?;
        seed.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE threads (id TEXT); INSERT INTO threads VALUES ('first');")?;
        // The writer remains open, so the read must include its committed WAL.
        assert_eq!(count_threads(&root)?, 1);
        assert_eq!(paths::validate_codex_dir(&root)?, (true, true, true));
        let writer = open(&root)?;
        writer.execute("INSERT INTO threads VALUES ('second')", [])?;
        assert_eq!(count_threads(&root)?, 2);
        assert_eq!(
            paths::thread_history_db_path(&root)?,
            root.join("sqlite/thread_history_1.sqlite")
        );
        assert_eq!(
            paths::logs_db_path(&root)?,
            root.join("sqlite/logs_2.sqlite")
        );
        assert!(!root.join("state_5.sqlite").exists());
        assert!(!root.join("sqlite/sessions").exists());
        drop(writer);
        drop(seed);
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn missing_explicit_database_is_not_created_or_replaced_by_fallback() -> AppResult<()> {
        let root = std::env::temp_dir().join(format!(
            "cc-state-missing-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(root.join("sqlite"))?;
        fs::write(root.join("config.toml"), "sqlite_home = 'missing'")?;
        fs::write(root.join("state_5.sqlite"), b"root sentinel")?;
        fs::write(root.join("sqlite/state_5.sqlite"), b"nested sentinel")?;
        assert!(open_ro(&root).is_err());
        assert!(open(&root).is_err());
        assert!(!root.join("missing").exists());
        assert_eq!(fs::read(root.join("state_5.sqlite"))?, b"root sentinel");
        assert_eq!(
            fs::read(root.join("sqlite/state_5.sqlite"))?,
            b"nested sentinel"
        );
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn open_preserves_existing_delete_journal_mode_for_nfs_dbs() -> AppResult<()> {
        let root = std::env::temp_dir().join(format!(
            "cc-state-delete-journal-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&root)?;
        let state_path = root.join("state_5.sqlite");
        let logs_path = root.join("logs_2.sqlite");

        {
            let seed = Connection::open(&state_path)?;
            seed.execute_batch(
                "PRAGMA journal_mode=DELETE; CREATE TABLE threads (id TEXT PRIMARY KEY);",
            )?;
            let logs_seed = Connection::open(&logs_path)?;
            logs_seed.execute_batch(
                "PRAGMA journal_mode=DELETE; CREATE TABLE logs (id INTEGER PRIMARY KEY, thread_id TEXT);",
            )?;
        }

        let state_conn = open(&root)?;
        let state_mode: String =
            state_conn.pragma_query_value(None, "journal_mode", |row| row.get(0))?;
        assert_eq!(state_mode.to_ascii_lowercase(), "delete");
        drop(state_conn);

        let logs_conn = crate::logs_db::open(&root)?;
        let logs_mode: String =
            logs_conn.pragma_query_value(None, "journal_mode", |row| row.get(0))?;
        assert_eq!(logs_mode.to_ascii_lowercase(), "delete");
        drop(logs_conn);

        fs::remove_dir_all(root)?;
        Ok(())
    }
}
