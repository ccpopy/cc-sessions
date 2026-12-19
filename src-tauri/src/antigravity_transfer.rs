//! Antigravity 会话的快照导出、恢复与跨机迁移支持。
//!
//! 权威对话状态位于 `conversations/<uuid>.db`（内部含私有 protobuf `step_payload`），
//! 与 `brain/<uuid>/`、`annotations/<uuid>.pbtxt`、`chapter_titles/<uuid>.pb` 及
//! `conversation_summaries.db` 中的单条摘要索引共同构成完整会话：
//! - 绝不改写专有 protobuf 二进制载荷；
//! - 对 SQLite 文件通过隔离临时副本 + `VACUUM INTO` 合并活跃 WAL，做到零副作用读取；
//! - 恢复/导入时按目标 `conversation_summaries.db` 列交集写回，兼容上下游版本演进。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use rusqlite::types::Value as SqlValue;
use rusqlite::{Connection, ErrorCode, OpenFlags, OptionalExtension};
use serde::{Deserialize, Serialize};
use walkdir::WalkDir;

use crate::error::{AppError, AppResult};
use crate::models::ProviderDirs;
use crate::path_safety::{self, EntryKind};
use crate::paths;
use crate::state_db::open_ro_probe_at;

const SNAPSHOT_VERSION: u32 = 1;
static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", content = "value")]
pub enum SnapshotValue {
    Null,
    Integer(i64),
    Real(f64),
    Text(String),
    /// base64 编码的二进制（例如 `conversation_summaries.raw_summary`）。
    Blob(String),
}

impl SnapshotValue {
    fn from_sql(value: SqlValue) -> Self {
        match value {
            SqlValue::Null => Self::Null,
            SqlValue::Integer(v) => Self::Integer(v),
            SqlValue::Real(v) => Self::Real(v),
            SqlValue::Text(v) => Self::Text(v),
            SqlValue::Blob(bytes) => Self::Blob(STANDARD.encode(bytes)),
        }
    }

    fn to_sql(&self) -> AppResult<SqlValue> {
        Ok(match self {
            Self::Null => SqlValue::Null,
            Self::Integer(v) => SqlValue::Integer(*v),
            Self::Real(v) => SqlValue::Real(*v),
            Self::Text(v) => SqlValue::Text(v.clone()),
            Self::Blob(raw) => SqlValue::Blob(STANDARD.decode(raw).map_err(|error| {
                AppError::Other(format!("Antigravity 快照二进制无法解码: {error}"))
            })?),
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AntigravitySessionSnapshot {
    pub version: u32,
    pub exported_at: String,
    pub session_id: String,
    /// `"cli"` = Antigravity CLI 根目录；`"app"` = Antigravity 桌面端根目录。
    pub store: String,
    pub source_cwd: String,
    pub source_updated_at: i64,
    #[serde(default)]
    pub summary_row: Option<BTreeMap<String, SnapshotValue>>,
    #[serde(default)]
    pub parent_id: Option<String>,
    #[serde(default)]
    pub fts_rows: Vec<BTreeMap<String, SnapshotValue>>,
    #[serde(default)]
    pub has_conversation_db: bool,
    #[serde(default)]
    pub has_brain_dir: bool,
    #[serde(default)]
    pub has_annotation: bool,
    #[serde(default)]
    pub has_chapter_title: bool,
}

pub fn validate_session_id(id: &str) -> AppResult<()> {
    let trimmed = id.trim();
    if trimmed != id || trimmed.is_empty() || trimmed.len() > 128 {
        return Err(AppError::Other(format!("Antigravity 会话 id 无效: {id}")));
    }
    if !trimmed
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_'))
    {
        return Err(AppError::Other(format!(
            "Antigravity 会话 id 含非法字符: {id}"
        )));
    }
    Ok(())
}

fn sidecar_sqlite_path(db_path: &Path, suffix: &str) -> PathBuf {
    let mut os = db_path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

pub(crate) fn validate_db_paths(root: &Path, db: &Path) -> AppResult<bool> {
    let exists =
        path_safety::validate_descendant(root, db, EntryKind::File, true, "Antigravity 数据库")?;
    for suffix in ["-wal", "-shm", "-journal"] {
        path_safety::validate_descendant(
            root,
            &sidecar_sqlite_path(db, suffix),
            EntryKind::File,
            true,
            "Antigravity 数据库辅助文件",
        )?;
    }
    Ok(exists)
}

fn create_stage_dir(target_root: &Path) -> AppResult<PathBuf> {
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let stage = target_root.join(format!(".cc-sessions-{}-{seq}", std::process::id()));
    fs::create_dir(&stage)?;
    Ok(stage)
}

fn snapshot_sqlite_file(src_db: &Path, dest_db: &Path) -> AppResult<()> {
    let conn = open_ro_probe_at(src_db)?;
    // Windows SQLite cannot open deeply nested bundle destinations beyond MAX_PATH.
    if cfg!(windows) && dest_db.as_os_str().len() >= 240 {
        let stage = create_stage_dir(&std::env::temp_dir())?;
        let temp = stage.join("snapshot.db");
        let result = (|| -> AppResult<()> {
            conn.execute(
                "VACUUM INTO ?1",
                [paths::strip_verbatim(&temp.to_string_lossy())],
            )?;
            fs::copy(temp, dest_db)?;
            Ok(())
        })();
        let _ = fs::remove_dir_all(stage);
        return result;
    }
    conn.execute(
        "VACUUM INTO ?1",
        [paths::strip_verbatim(&dest_db.to_string_lossy())],
    )?;
    Ok(())
}

fn summary_store_hint(summary: &BTreeMap<String, SnapshotValue>) -> Option<&'static str> {
    let src = match summary.get("source") {
        Some(SnapshotValue::Text(v)) => v.trim().to_ascii_uppercase(),
        _ => String::new(),
    };
    let dir = match summary.get("app_data_dir") {
        Some(SnapshotValue::Text(v)) => v.trim().to_ascii_lowercase(),
        _ => String::new(),
    };
    if src.contains("CLI")
        || dir == "antigravity-cli"
        || dir.ends_with("/antigravity-cli")
        || dir.ends_with("\\antigravity-cli")
    {
        Some("cli")
    } else if dir == "antigravity"
        || dir.ends_with("/antigravity")
        || dir.ends_with("\\antigravity")
    {
        Some("app")
    } else {
        None
    }
}

fn read_summary_artifacts_from_db(
    root: &Path,
    session_id: &str,
) -> AppResult<(
    Option<BTreeMap<String, SnapshotValue>>,
    Option<String>,
    Vec<BTreeMap<String, SnapshotValue>>,
)> {
    let db = root.join("conversation_summaries.db");
    if !validate_db_paths(root, &db)? {
        return Ok((None, None, Vec::new()));
    }
    let conn = &open_ro_probe_at(&db)?;

    let mut summary_row = None;
    if table_exists(conn, "conversation_summaries")? {
        let mut stmt =
            conn.prepare("SELECT * FROM conversation_summaries WHERE conversation_id = ?1")?;
        let cols: Vec<String> = stmt.column_names().iter().map(|s| s.to_string()).collect();
        summary_row = stmt
            .query_row([session_id], |row| {
                let mut map = BTreeMap::new();
                for (idx, col) in cols.iter().enumerate() {
                    map.insert(col.clone(), SnapshotValue::from_sql(row.get(idx)?));
                }
                Ok(map)
            })
            .optional()?;
    }

    let parent_id = if table_exists(conn, "conversation_parents")? {
        conn.query_row(
            "SELECT parent_id FROM conversation_parents WHERE conversation_id = ?1",
            [session_id],
            |row| row.get::<_, String>(0),
        )
        .optional()?
        .filter(|v| !v.trim().is_empty())
    } else {
        None
    };

    let mut fts_rows = Vec::new();
    if table_exists(conn, "conversations_fts")? {
        let mut stmt =
            conn.prepare("SELECT * FROM conversations_fts WHERE conversation_id = ?1")?;
        let cols: Vec<String> = stmt.column_names().iter().map(|s| s.to_string()).collect();
        let rows = stmt.query_map([session_id], |row| {
            let mut map = BTreeMap::new();
            for (idx, col) in cols.iter().enumerate() {
                map.insert(col.clone(), SnapshotValue::from_sql(row.get(idx)?));
            }
            Ok(map)
        })?;
        for row in rows {
            fts_rows.push(row?);
        }
    }

    Ok((summary_row, parent_id, fts_rows))
}

fn table_exists(conn: &Connection, name: &str) -> AppResult<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type IN ('table','view') AND name = ?1)",
        [name],
        |row| row.get::<_, bool>(0),
    )?)
}

pub(crate) fn table_columns(conn: &Connection, table: &str) -> AppResult<Vec<String>> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let rows = stmt.query_map([], |row| row.get::<_, String>(1))?;
    Ok(rows.collect::<Result<Vec<_>, _>>()?)
}

fn session_exists_in_root(root: &Path, id: &str) -> AppResult<bool> {
    if !root.is_dir() {
        return Ok(false);
    }
    if root
        .join("conversations")
        .join(format!("{id}.db"))
        .try_exists()?
        || root.join("brain").join(id).try_exists()?
        || root
            .join("annotations")
            .join(format!("{id}.pbtxt"))
            .try_exists()?
        || root
            .join("chapter_titles")
            .join(format!("{id}.pb"))
            .try_exists()?
    {
        return Ok(true);
    }
    let db = root.join("conversation_summaries.db");
    if !validate_db_paths(root, &db)? {
        return Ok(false);
    }
    let conn = open_ro_probe_at(&db)?;
    Ok(table_exists(&conn, "conversation_summaries")?
        && conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM conversation_summaries WHERE conversation_id = ?1)",
            [id],
            |row| row.get::<_, bool>(0),
        )?)
}

fn resolve_source_root(
    dirs: &ProviderDirs,
    session_id: &str,
    rollout_locator: Option<&str>,
) -> AppResult<(String, PathBuf)> {
    let cli_dir = dirs.antigravity_path();
    let app_dir = crate::antigravity_sessions::resolve_app_dir(
        dirs.antigravity_app_dir.as_deref().unwrap_or(""),
    );
    let locator = rollout_locator
        .map(crate::antigravity_sessions::decode_locator)
        .transpose()?;
    for (store, root) in [("cli", cli_dir), ("app", app_dir)] {
        let matches = match &locator {
            Some(decoded) => decoded.session == session_id && Path::new(&decoded.root) == root,
            None => session_exists_in_root(&root, session_id)?,
        };
        if matches {
            return Ok((store.to_string(), root));
        }
    }
    Err(AppError::NotFound(format!(
        "Antigravity 数据目录内未找到匹配的会话: {session_id}"
    )))
}

fn copy_directory_tree_plain(src: &Path, dest: &Path) -> AppResult<()> {
    let src_meta = fs::symlink_metadata(src)?;
    if path_safety::metadata_is_link_or_reparse(&src_meta) || !src_meta.is_dir() {
        return Err(AppError::Path(format!(
            "Antigravity brain 目录不能是符号链接或 junction: {}",
            src.display()
        )));
    }
    let canonical_src = src.canonicalize()?;
    fs::create_dir_all(dest)?;
    for entry in WalkDir::new(src).follow_links(false) {
        let entry = entry
            .map_err(|error| AppError::Other(format!("遍历目录失败 {}: {error}", src.display())))?;
        let path = entry.path();
        if path == src {
            continue;
        }
        let meta = fs::symlink_metadata(path)?;
        if path_safety::metadata_is_link_or_reparse(&meta) {
            return Err(AppError::Path(format!(
                "Antigravity brain 包含符号链接或 junction，已拒绝: {}",
                path.display()
            )));
        }
        if !path.canonicalize()?.starts_with(&canonical_src) {
            return Err(AppError::Path(format!(
                "Antigravity brain 条目逃出根目录: {}",
                path.display()
            )));
        }
        let rel = path.strip_prefix(src).map_err(|error| {
            AppError::Path(format!("计算相对路径失败 {}: {error}", path.display()))
        })?;
        let target = dest.join(rel);
        if meta.is_dir() {
            fs::create_dir_all(&target)?;
        } else if meta.is_file() {
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::copy(path, &target)?;
        }
    }
    Ok(())
}

fn first_workspace_cwd_from_summary(summary: Option<&BTreeMap<String, SnapshotValue>>) -> String {
    let Some(SnapshotValue::Text(raw)) = summary.and_then(|row| row.get("workspace_uris")) else {
        return String::new();
    };
    let Ok(serde_json::Value::Array(items)) = serde_json::from_str::<serde_json::Value>(raw) else {
        return crate::antigravity_sessions::file_uri_to_local_path(raw).unwrap_or_default();
    };
    for item in items {
        if let Some(uri) = item.as_str() {
            if let Some(path) = crate::antigravity_sessions::file_uri_to_local_path(uri) {
                return path;
            }
        }
    }
    String::new()
}

fn updated_seconds_from_summary(summary: Option<&BTreeMap<String, SnapshotValue>>) -> i64 {
    let mut best = 0i64;
    for key in ["last_modified_time", "last_user_input_time"] {
        if let Some(SnapshotValue::Text(raw)) = summary.and_then(|row| row.get(key)) {
            if let Some(ms) = crate::antigravity_sessions::parse_timestamp_ms(raw) {
                best = best.max(ms / 1000);
            }
        }
    }
    best
}

pub fn export_session_assets(
    dirs: &ProviderDirs,
    session_id: &str,
    rollout_locator: Option<&str>,
    snapshot_dest: &Path,
    assets_dest_dir: &Path,
) -> AppResult<AntigravitySessionSnapshot> {
    validate_session_id(session_id)?;
    let (default_store, root) = resolve_source_root(dirs, session_id, rollout_locator)?;
    let (summary_row, parent_id, fts_rows) = read_summary_artifacts_from_db(&root, session_id)?;
    let store = summary_row
        .as_ref()
        .and_then(summary_store_hint)
        .unwrap_or(if default_store == "cli" { "cli" } else { "app" })
        .to_string();

    let conv_db = root.join("conversations").join(format!("{session_id}.db"));
    let brain_dir = root.join("brain").join(session_id);
    let annotation_file = root.join("annotations").join(format!("{session_id}.pbtxt"));
    let chapter_file = root.join("chapter_titles").join(format!("{session_id}.pb"));

    let has_conversation_db = validate_db_paths(&root, &conv_db)?;
    let has_brain_dir = path_safety::validate_descendant(
        &root,
        &brain_dir,
        EntryKind::Directory,
        true,
        "Antigravity brain",
    )?;
    let has_annotation = path_safety::validate_descendant(
        &root,
        &annotation_file,
        EntryKind::File,
        true,
        "Antigravity 注解",
    )?;
    let has_chapter_title = path_safety::validate_descendant(
        &root,
        &chapter_file,
        EntryKind::File,
        true,
        "Antigravity 章节标题",
    )?;
    if !has_conversation_db
        && !has_brain_dir
        && !has_annotation
        && !has_chapter_title
        && summary_row.is_none()
    {
        return Err(AppError::NotFound(format!(
            "Antigravity 会话没有任何可导出的本地数据: {session_id}"
        )));
    }

    fs::create_dir_all(assets_dest_dir)?;
    if has_conversation_db {
        snapshot_sqlite_file(&conv_db, &assets_dest_dir.join("conversation.db"))?;
    }
    if has_brain_dir {
        copy_directory_tree_plain(&brain_dir, &assets_dest_dir.join("brain"))?;
    }
    if has_annotation {
        fs::copy(&annotation_file, assets_dest_dir.join("annotation.pbtxt"))?;
    }
    if has_chapter_title {
        fs::copy(&chapter_file, assets_dest_dir.join("chapter_title.pb"))?;
    }

    let source_cwd = first_workspace_cwd_from_summary(summary_row.as_ref());
    let source_updated_at = updated_seconds_from_summary(summary_row.as_ref());
    let snapshot = AntigravitySessionSnapshot {
        version: SNAPSHOT_VERSION,
        exported_at: chrono::Utc::now().to_rfc3339(),
        session_id: session_id.to_string(),
        store,
        source_cwd,
        source_updated_at,
        summary_row,
        parent_id,
        fts_rows,
        has_conversation_db,
        has_brain_dir,
        has_annotation,
        has_chapter_title,
    };
    write_snapshot(snapshot_dest, &snapshot)?;
    Ok(snapshot)
}

pub fn write_snapshot(path: &Path, snapshot: &AntigravitySessionSnapshot) -> AppResult<()> {
    validate_snapshot(snapshot)?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, serde_json::to_vec_pretty(snapshot)?)?;
    Ok(())
}

pub fn read_snapshot(path: &Path, expected_id: &str) -> AppResult<AntigravitySessionSnapshot> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_file() || path_safety::metadata_is_link_or_reparse(&metadata) {
        return Err(AppError::Path(format!(
            "Antigravity 会话快照必须是普通文件: {}",
            path.display()
        )));
    }
    let snapshot: AntigravitySessionSnapshot = serde_json::from_slice(&fs::read(path)?)?;
    validate_snapshot(&snapshot)?;
    if snapshot.session_id != expected_id {
        return Err(AppError::Other(format!(
            "Antigravity 会话快照 id 与清单不一致: 快照 {}，清单 {expected_id}",
            snapshot.session_id
        )));
    }
    Ok(snapshot)
}

pub fn verify_snapshot_file(path: &Path, expected_id: &str) -> AppResult<()> {
    read_snapshot(path, expected_id).map(|_| ())
}

fn validate_snapshot(snapshot: &AntigravitySessionSnapshot) -> AppResult<()> {
    if snapshot.version == 0 || snapshot.version > SNAPSHOT_VERSION {
        return Err(AppError::Other(format!(
            "不支持的 Antigravity 会话快照版本: {}",
            snapshot.version
        )));
    }
    validate_session_id(&snapshot.session_id)?;
    if !matches!(snapshot.store.as_str(), "cli" | "app") {
        return Err(AppError::Other(format!(
            "Antigravity 快照 store 类型无效: {}",
            snapshot.store
        )));
    }
    for row in snapshot.summary_row.iter().chain(&snapshot.fts_rows) {
        match row.get("conversation_id") {
            Some(SnapshotValue::Text(id)) if id == &snapshot.session_id => {}
            _ => {
                return Err(AppError::Other(
                    "Antigravity 快照索引行 conversation_id 与 session_id 不一致".into(),
                ));
            }
        }
    }
    Ok(())
}

pub fn target_root_for_snapshot(
    dirs: &ProviderDirs,
    snapshot: &AntigravitySessionSnapshot,
) -> PathBuf {
    if snapshot.store == "cli" {
        dirs.antigravity_path()
    } else {
        crate::antigravity_sessions::resolve_app_dir(
            dirs.antigravity_app_dir.as_deref().unwrap_or(""),
        )
    }
}

pub fn local_path_to_file_uri(local_path: &str) -> String {
    let cleaned = paths::strip_verbatim(local_path.trim()).replace('\\', "/");
    let normalized = if cleaned.starts_with('/') {
        cleaned
    } else {
        format!("/{cleaned}")
    };
    let bytes = normalized.as_bytes();
    let mut encoded = String::from("file://");
    for (idx, &byte) in bytes.iter().enumerate() {
        let is_drive_colon =
            idx == 2 && byte == b':' && bytes.get(1).is_some_and(u8::is_ascii_alphabetic);
        if is_drive_colon {
            encoded.push_str("%3A");
        } else if byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'-' | b'_' | b'.' | b'~') {
            encoded.push(
                if idx == 1 && byte.is_ascii_uppercase() && bytes.get(2) == Some(&b':') {
                    byte.to_ascii_lowercase() as char
                } else {
                    byte as char
                },
            );
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

fn ensure_target_summaries_schema(conn: &Connection) -> AppResult<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS conversation_summaries (
            conversation_id TEXT PRIMARY KEY,
            title TEXT NOT NULL DEFAULT '',
            preview TEXT NOT NULL DEFAULT '',
            step_count INTEGER NOT NULL DEFAULT 0,
            last_modified_time DATETIME NOT NULL DEFAULT '',
            workspace_uris TEXT NOT NULL DEFAULT '[]',
            status TEXT NOT NULL DEFAULT '',
            source TEXT NOT NULL DEFAULT '',
            project_id TEXT NOT NULL DEFAULT '',
            agent_name TEXT NOT NULL DEFAULT '',
            parent_conversation_id TEXT NOT NULL DEFAULT '',
            nesting_depth INTEGER NOT NULL DEFAULT 0,
            battle_id TEXT NOT NULL DEFAULT '',
            winning_conversation_id TEXT NOT NULL DEFAULT '',
            not_fully_idle NUMERIC NOT NULL DEFAULT false,
            killed NUMERIC NOT NULL DEFAULT false,
            last_user_input_time DATETIME NOT NULL DEFAULT '',
            last_user_input_step_index INTEGER NOT NULL DEFAULT -1,
            app_data_dir TEXT NOT NULL DEFAULT '',
            raw_summary BLOB,
            group_id TEXT NOT NULL DEFAULT ''
        );
        CREATE TABLE IF NOT EXISTS conversation_parents (
            conversation_id TEXT PRIMARY KEY,
            parent_id TEXT NOT NULL
        ) WITHOUT ROWID;",
    )?;
    Ok(())
}

fn check_db_not_busy(db_path: &Path) -> AppResult<()> {
    if !db_path.is_file() {
        return Ok(());
    }
    let conn = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    conn.busy_timeout(Duration::from_millis(200))?;
    conn.execute_batch("BEGIN IMMEDIATE; ROLLBACK;")
        .map_err(db_write_error)
}

pub(crate) fn db_write_error(error: rusqlite::Error) -> AppError {
    match error {
        rusqlite::Error::SqliteFailure(err, _)
            if matches!(err.code, ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked) =>
        {
            AppError::Other(
                "[SESSION_BUSY] Antigravity 会话正在被客户端占用，请关闭对应会话或退出 Antigravity 后重试".into(),
            )
        }
        error => error.into(),
    }
}

fn mapped_target_cwd<'a>(
    source_cwd: &str,
    project_mappings: &'a HashMap<String, String>,
) -> Option<&'a str> {
    let trimmed = source_cwd.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(exact) = project_mappings.get(trimmed) {
        return Some(exact.as_str());
    }
    let stripped = paths::strip_verbatim(trimmed);
    #[cfg(windows)]
    {
        let normalized = stripped.replace('/', "\\").to_ascii_lowercase();
        project_mappings.iter().find_map(|(k, v)| {
            let key_norm = paths::strip_verbatim(k.trim())
                .replace('/', "\\")
                .to_ascii_lowercase();
            (key_norm == normalized).then_some(v.as_str())
        })
    }
    #[cfg(not(windows))]
    {
        project_mappings.get(&stripped).map(String::as_str)
    }
}

fn write_summary(
    tx: &Connection,
    snapshot: &AntigravitySessionSnapshot,
    original_summary: &BTreeMap<String, SnapshotValue>,
    overwrite: bool,
    project_mappings: &HashMap<String, String>,
) -> AppResult<()> {
    let id = &snapshot.session_id;
    let mut summary = original_summary.clone();
    let mapped_cwd = mapped_target_cwd(&snapshot.source_cwd, project_mappings);
    if let Some(target_cwd) = mapped_cwd {
        let uri = local_path_to_file_uri(target_cwd);
        let encoded = serde_json::to_string(&[uri])?;
        summary.insert("workspace_uris".to_string(), SnapshotValue::Text(encoded));
    }

    ensure_target_summaries_schema(tx)?;

    let allowed_cols: HashSet<String> = table_columns(tx, "conversation_summaries")?
        .into_iter()
        .collect();
    let insert_cols: Vec<String> = summary
        .keys()
        .filter(|k| allowed_cols.contains(*k))
        .cloned()
        .collect();
    if !allowed_cols.contains("conversation_id") {
        return Err(AppError::Other(
            "Antigravity 摘要库缺少 conversation_id 列".into(),
        ));
    }
    let col_list = insert_cols.join(", ");
    let placeholders = (1..=insert_cols.len())
        .map(|i| format!("?{i}"))
        .collect::<Vec<_>>()
        .join(", ");
    let updates = insert_cols
        .iter()
        .filter(|k| k.as_str() != "conversation_id")
        .map(|k| format!("{k}=excluded.{k}"))
        .collect::<Vec<_>>()
        .join(", ");
    let conflict = if updates.is_empty() {
        "DO NOTHING".to_string()
    } else {
        format!("DO UPDATE SET {updates}")
    };
    let values = insert_cols
        .iter()
        .map(|k| summary[k].to_sql())
        .collect::<AppResult<Vec<_>>>()?;
    tx.execute(
        &format!(
            "INSERT INTO conversation_summaries ({col_list}) VALUES ({placeholders}) ON CONFLICT(conversation_id) {conflict}"
        ),
        rusqlite::params_from_iter(values),
    )?;

    if table_exists(tx, "conversation_parents")? {
        if let Some(parent_id) = snapshot.parent_id.as_deref() {
            tx.execute(
                "INSERT OR REPLACE INTO conversation_parents (conversation_id, parent_id) VALUES (?1, ?2)",
                rusqlite::params![id, parent_id],
            )?;
        } else if overwrite {
            tx.execute(
                "DELETE FROM conversation_parents WHERE conversation_id = ?1",
                [id],
            )?;
        }
    }

    if table_exists(tx, "conversations_fts")? {
        tx.execute(
            "DELETE FROM conversations_fts WHERE conversation_id = ?1",
            [id],
        )?;
        let fts_cols: HashSet<String> = table_columns(tx, "conversations_fts")?
            .into_iter()
            .collect();
        for row in &snapshot.fts_rows {
            let mut patched = row.clone();
            if let Some(target_cwd) = mapped_cwd {
                patched.insert(
                    "workspace".to_string(),
                    SnapshotValue::Text(target_cwd.to_string()),
                );
            }
            let cols: Vec<String> = patched
                .keys()
                .filter(|k| fts_cols.contains(*k))
                .cloned()
                .collect();
            if cols.is_empty() {
                continue;
            }
            let col_list = cols.join(", ");
            let placeholders = (1..=cols.len())
                .map(|i| format!("?{i}"))
                .collect::<Vec<_>>()
                .join(", ");
            let values = cols
                .iter()
                .map(|k| patched[k].to_sql())
                .collect::<AppResult<Vec<_>>>()?;
            tx.execute(
                &format!("INSERT INTO conversations_fts ({col_list}) VALUES ({placeholders})"),
                rusqlite::params_from_iter(values),
            )?;
        }
    }

    Ok(())
}

pub fn import_session_assets(
    dirs: &ProviderDirs,
    snapshot: &AntigravitySessionSnapshot,
    assets_dir: Option<&Path>,
    overwrite: bool,
    project_mappings: &HashMap<String, String>,
) -> AppResult<bool> {
    validate_snapshot(snapshot)?;
    let id = &snapshot.session_id;
    let target_root = target_root_for_snapshot(dirs, snapshot);
    fs::create_dir_all(&target_root)?;
    let db_path = target_root.join("conversation_summaries.db");
    validate_db_paths(&target_root, &db_path)?;
    if !overwrite && session_exists_in_root(&target_root, id)? {
        return Ok(false);
    }
    let conv = target_root.join("conversations").join(format!("{id}.db"));
    let assets = [
        (
            snapshot.has_conversation_db,
            "conversation.db",
            conv.clone(),
            EntryKind::File,
        ),
        (
            snapshot.has_brain_dir,
            "brain",
            target_root.join("brain").join(id),
            EntryKind::Directory,
        ),
        (
            snapshot.has_annotation,
            "annotation.pbtxt",
            target_root.join("annotations").join(format!("{id}.pbtxt")),
            EntryKind::File,
        ),
        (
            snapshot.has_chapter_title,
            "chapter_title.pb",
            target_root.join("chapter_titles").join(format!("{id}.pb")),
            EntryKind::File,
        ),
    ];
    let stage = create_stage_dir(&target_root)?;
    // Keep the old files on the same volume until the SQLite transaction commits.
    let mut undo = Vec::new();
    let result = (|| -> AppResult<()> {
        let mut swaps = Vec::new();
        for (present, name, dest, kind) in assets {
            if !present {
                continue;
            }
            let dir = assets_dir
                .ok_or_else(|| AppError::NotFound(format!("Antigravity 快照缺少资产目录: {id}")))?;
            let src = dir.join(name);
            path_safety::validate_descendant(dir, &src, kind, false, "Antigravity 快照资产")?;
            let exists = path_safety::validate_descendant(
                &target_root,
                &dest,
                kind,
                true,
                "Antigravity 还原目标",
            )?;
            let staged = stage.join(name);
            if kind == EntryKind::Directory {
                if exists {
                    path_safety::validate_tree(&target_root, &dest, "Antigravity brain 还原目标")?;
                }
                copy_directory_tree_plain(&src, &staged)?;
            } else {
                fs::copy(&src, &staged)?;
            }
            if dest == conv {
                let check: String =
                    open_ro_probe_at(&staged)?
                        .query_row("PRAGMA quick_check(1)", [], |row| row.get(0))?;
                if check != "ok" || fs::metadata(&staged)?.len() == 0 {
                    return Err(AppError::Other(format!("Antigravity 会话数据库无效: {id}")));
                }
                validate_db_paths(&target_root, &conv)?;
                for suffix in ["-wal", "-shm", "-journal"] {
                    swaps.push((None, sidecar_sqlite_path(&conv, suffix)));
                }
            }
            fs::create_dir_all(dest.parent().unwrap())?;
            swaps.push((Some(staged), dest));
        }
        let mut conn;
        let transaction = if let Some(original_summary) = snapshot.summary_row.as_ref() {
            conn = Connection::open(&db_path)?;
            conn.busy_timeout(Duration::from_secs(3))?;
            let tx = conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(db_write_error)?;
            write_summary(&tx, snapshot, original_summary, overwrite, project_mappings)?;
            Some(tx)
        } else {
            None
        };
        if snapshot.has_conversation_db {
            check_db_not_busy(&conv)?;
        }
        for (index, (new, dest)) in swaps.into_iter().enumerate() {
            if dest.try_exists()? {
                if !overwrite {
                    return Err(AppError::Other(format!(
                        "Antigravity 还原目标已存在: {}",
                        dest.display()
                    )));
                }
                let old = stage.join(format!("old-{index}"));
                crate::atomic_file::rename_file_no_replace(&dest, &old)?;
                undo.push((old, dest.clone()));
            }
            if let Some(new) = new {
                crate::atomic_file::rename_file_no_replace(&new, &dest)?;
                undo.push((dest, new));
            }
        }
        if let Some(tx) = transaction {
            tx.commit().map_err(db_write_error)?;
        }
        Ok(())
    })();
    if let Err(error) = &result {
        let mut failures = Vec::new();
        for (from, to) in undo.into_iter().rev() {
            if let Err(err) = crate::atomic_file::rename_file_no_replace(&from, &to) {
                failures.push(format!("{} -> {}: {err}", from.display(), to.display()));
            }
        }
        if !failures.is_empty() {
            return Err(AppError::Other(format!(
                "{error}；Antigravity 回滚未完成，已保留 {}：{}",
                stage.display(),
                failures.join("；")
            )));
        }
    }
    let _ = fs::remove_dir_all(&stage);
    result?;
    Ok(true)
}

/// 验证并解析外部提交的 Antigravity backup/bundle 资产目录内文件路径（无符号链接）。
pub fn validate_assets_tree(container_root: &Path, assets_dir: &Path) -> AppResult<()> {
    path_safety::validate_tree(container_root, assets_dir, "Antigravity 资产目录")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct TestDir {
        path: PathBuf,
    }

    impl TestDir {
        fn new(name: &str) -> Self {
            let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "cc-sessions-ag-transfer-{name}-{}-{seq}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self { path }
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn seed_antigravity_root(root: &Path, id: &str, store: &str) -> Vec<u8> {
        fs::create_dir_all(root.join("conversations")).unwrap();
        fs::create_dir_all(
            root.join("brain")
                .join(id)
                .join(".system_generated")
                .join("logs"),
        )
        .unwrap();
        fs::create_dir_all(root.join("annotations")).unwrap();
        fs::create_dir_all(root.join("chapter_titles")).unwrap();

        let transcript = root
            .join("brain")
            .join(id)
            .join(".system_generated")
            .join("logs")
            .join("transcript_full.jsonl");
        let lines = vec![
            json!({"step_index": 0, "type": "USER_INPUT", "created_at": "2026-12-10T01:00:00Z", "content": "Backup Antigravity session"}),
            json!({"step_index": 1, "type": "PLANNER_RESPONSE", "created_at": "2026-12-10T01:00:05Z", "model": "gemini-4-neon-xhigh", "content": "Done!", "input_tokens": 120, "output_tokens": 30}),
        ];
        fs::write(
            &transcript,
            lines
                .iter()
                .map(|v| serde_json::to_string(v).unwrap())
                .collect::<Vec<_>>()
                .join("\n"),
        )
        .unwrap();
        fs::write(
            root.join("brain").join(id).join("plan.md"),
            "# Implementation Plan\n",
        )
        .unwrap();
        fs::write(
            root.join("annotations").join(format!("{id}.pbtxt")),
            "title:\"Sample AG Title\"\n",
        )
        .unwrap();
        fs::write(
            root.join("chapter_titles").join(format!("{id}.pb")),
            b"chapter-bytes",
        )
        .unwrap();

        let conv_db = root.join("conversations").join(format!("{id}.db"));
        let conn = Connection::open(&conv_db).unwrap();
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             CREATE TABLE steps (idx INTEGER PRIMARY KEY, step_payload BLOB);",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO steps VALUES (0, ?1)",
            [b"proto-step-0".as_slice()],
        )
        .unwrap();
        drop(conn);

        let sum_db = root.join("conversation_summaries.db");
        let sconn = Connection::open(&sum_db).unwrap();
        ensure_target_summaries_schema(&sconn).unwrap();
        let raw_blob = vec![0x08u8, 0x01, 0x12, 0x04, 0xde, 0xad, 0xbe, 0xef];
        let (source_val, app_dir_val) = if store == "cli" {
            ("CORTEX_TRAJECTORY_SOURCE_CLI", "antigravity-cli")
        } else {
            ("CORTEX_TRAJECTORY_SOURCE_APP", "antigravity")
        };
        sconn
            .execute(
                "INSERT INTO conversation_summaries (conversation_id, title, preview, step_count, last_modified_time, workspace_uris, source, app_data_dir, raw_summary)
                 VALUES (?1, 'Sample AG Title', 'Backup Antigravity session', 2, '2026-12-10 01:00:05+00:00', '[\"file:///f%3A/src/demo\"]', ?2, ?3, ?4)",
                rusqlite::params![id, source_val, app_dir_val, raw_blob],
            )
            .unwrap();
        sconn
            .execute(
                "INSERT INTO conversation_parents VALUES (?1, '00000000-0000-0000-0000-000000000000')",
                [id],
            )
            .unwrap();
        raw_blob
    }

    #[test]
    fn roundtrips_file_uri_windows_and_unicode() {
        let win_uri = local_path_to_file_uri(r"F:\codex\项目\cc-sessions");
        assert_eq!(win_uri, "file:///f%3A/codex/%E9%A1%B9%E7%9B%AE/cc-sessions");
        let posix_uri = local_path_to_file_uri("/home/user/项目/demo");
        assert_eq!(posix_uri, "file:///home/user/%E9%A1%B9%E7%9B%AE/demo");
        assert_eq!(
            crate::antigravity_sessions::file_uri_to_local_path(&posix_uri).as_deref(),
            Some("/home/user/项目/demo")
        );
    }

    #[test]
    fn exports_without_touching_source_and_restores_with_wal_and_project_mapping() {
        let tmp = TestDir::new("roundtrip");
        let src_cli = tmp.path.join("src-cli");
        let src_app = tmp.path.join("src-app");
        let dst_cli = tmp.path.join("dst-cli");
        let dst_app = tmp.path.join("dst-app");
        fs::create_dir_all(&src_app).unwrap();
        fs::create_dir_all(&dst_app).unwrap();

        let id = "11111111-2222-3333-4444-555555555555";
        let raw_blob = seed_antigravity_root(&src_cli, id, "cli");
        let conv_shm = sidecar_sqlite_path(
            &src_cli.join("conversations").join(format!("{id}.db")),
            "-shm",
        );
        let _ = fs::remove_file(&conv_shm);

        let src_dirs = ProviderDirs {
            antigravity_dir: Some(src_cli.to_string_lossy().into_owned()),
            antigravity_app_dir: Some(src_app.to_string_lossy().into_owned()),
            ..ProviderDirs::default()
        };
        let snap_path = tmp
            .path
            .join("out")
            .join("sessions")
            .join(format!("{id}.json"));
        let assets_dir = tmp.path.join("out").join("assets").join(id);

        let exported = export_session_assets(&src_dirs, id, None, &snap_path, &assets_dir).unwrap();
        assert_eq!(exported.store, "cli");
        assert!(exported.has_conversation_db);
        assert!(exported.has_brain_dir);
        assert!(exported.has_annotation);
        assert!(exported.has_chapter_title);
        assert!(!conv_shm.exists(), "must not create -shm in source root");

        let read_back = read_snapshot(&snap_path, id).unwrap();
        assert_eq!(
            read_back.summary_row.as_ref().unwrap().get("raw_summary"),
            Some(&SnapshotValue::Blob(STANDARD.encode(&raw_blob)))
        );

        let dst_dirs = ProviderDirs {
            antigravity_dir: Some(dst_cli.to_string_lossy().into_owned()),
            antigravity_app_dir: Some(dst_app.to_string_lossy().into_owned()),
            ..ProviderDirs::default()
        };
        let mut mappings = HashMap::new();
        mappings.insert(
            "F:\\src\\demo".to_string(),
            "D:\\new-host\\demo".to_string(),
        );
        mappings.insert("f:/src/demo".to_string(), "/d/new-host/demo".to_string());
        mappings.insert(
            "f:\\src\\demo".to_string(),
            "D:\\new-host\\demo".to_string(),
        );

        let written =
            import_session_assets(&dst_dirs, &read_back, Some(&assets_dir), false, &mappings)
                .unwrap();
        assert!(written);
        // Second non-overwrite import must conflict-skip
        let skipped =
            import_session_assets(&dst_dirs, &read_back, Some(&assets_dir), false, &mappings)
                .unwrap();
        assert!(!skipped);
        // Overwrite import must succeed cleanly without lock conflicts
        let overwritten =
            import_session_assets(&dst_dirs, &read_back, Some(&assets_dir), true, &mappings)
                .unwrap();
        assert!(overwritten);

        // Verify WAL row survived into restored conversation DB
        let restored_conv =
            Connection::open(dst_cli.join("conversations").join(format!("{id}.db"))).unwrap();
        let step_blob: Vec<u8> = restored_conv
            .query_row("SELECT step_payload FROM steps WHERE idx = 0", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(step_blob, b"proto-step-0");
        assert!(dst_cli.join("brain").join(id).join("plan.md").is_file());
        assert!(dst_cli
            .join("annotations")
            .join(format!("{id}.pbtxt"))
            .is_file());
        assert!(dst_cli
            .join("chapter_titles")
            .join(format!("{id}.pb"))
            .is_file());

        let listed = crate::antigravity_sessions::list_sessions(&dst_cli, &dst_app).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, id);
        assert_eq!(listed[0].title, "Sample AG Title");
        assert_eq!(
            listed[0].cwd,
            if cfg!(windows) {
                r"d:\new-host\demo"
            } else {
                "/d/new-host/demo"
            }
        );
    }

    fn fixture_dirs(path: &Path) -> ProviderDirs {
        ProviderDirs {
            antigravity_dir: Some(path.to_string_lossy().into_owned()),
            antigravity_app_dir: Some(path.join("unused-app").to_string_lossy().into_owned()),
            ..ProviderDirs::default()
        }
    }

    #[test]
    fn antigravity_annotation_only_session_rejects_oversized_titles_and_can_be_reopened(
    ) -> AppResult<()> {
        let tmp = TestDir::new("metadata-local");
        let root = &tmp.path;
        let logs = root.join("brain/sample/.system_generated/logs");
        fs::create_dir_all(&logs)?;
        fs::write(
            logs.join("transcript.jsonl"),
            r#"{"step_index":0,"type":"USER_INPUT","content":"example"}"#,
        )?;
        let dirs = fixture_dirs(root);
        let lock = crate::family::FamilyLock::default();
        let rename = |title: String| {
            crate::sessions::rename_session_with_dirs(
                Some("antigravity".into()),
                dirs.clone(),
                "sample".into(),
                None,
                title,
                &lock,
            )
        };
        let path = root.join("annotations/sample.pbtxt");
        assert!(rename("题".repeat(121)).is_err());
        assert!(!path.exists());
        let title = "示例 🗂️";
        rename(title.into())?;
        crate::sessions::set_archived_with_dirs(
            Some("antigravity".into()),
            dirs,
            "sample".into(),
            true,
            &lock,
        )?;
        let sessions = crate::antigravity_sessions::list_sessions(root, &root.join("unused-app"))?;
        assert_eq!(sessions[0].title, title);
        assert!(sessions[0].archived);
        assert!(!root.join("conversation_summaries.db").exists());
        Ok(())
    }

    #[test]
    fn antigravity_metadata_updates_annotations_summary_and_search_header_only() -> AppResult<()> {
        let tmp = TestDir::new("metadata");
        let root = &tmp.path;
        let id = "sample";
        let blob = seed_antigravity_root(root, id, "cli");
        let path = root.join("annotations/sample.pbtxt");
        let extra =
            r#"other:{title:"nested" archived:true} last_user_view_time:{seconds:12} # untouched"#;
        fs::write(&path, format!("title:\"old\" \" title\" {extra}\n"))?;
        let db = Connection::open(root.join("conversation_summaries.db"))?;
        db.execute_batch(
            "CREATE VIRTUAL TABLE conversations_fts USING fts5(conversation_id UNINDEXED,chunk_index UNINDEXED,title,archived UNINDEXED);
             INSERT INTO conversations_fts VALUES ('sample',-1,'old',0), ('sample',0,'',0), ('other',-1,'other',0);"
        )?;
        let dirs = fixture_dirs(root);
        let lock = crate::family::FamilyLock::default();
        let provider = Some("antigravity".to_string());
        let title = r#"项目 "alpha" \ 新标题"#;
        let transcript = root.join("brain/sample/.system_generated/logs/transcript_full.jsonl");
        let before = fs::read(&transcript)?;
        assert_eq!(
            crate::sessions::rename_session_with_dirs(
                provider.clone(),
                dirs.clone(),
                id.into(),
                None,
                title.into(),
                &lock,
            )?,
            1
        );
        for archived in [true, false] {
            crate::sessions::set_archived_with_dirs(
                provider.clone(),
                dirs.clone(),
                id.into(),
                archived,
                &lock,
            )?;
            let sessions =
                crate::antigravity_sessions::list_sessions(root, &root.join("unused-app"))?;
            assert_eq!(sessions[0].title, title);
            assert_eq!(sessions[0].archived, archived);
            let annotation = fs::read_to_string(&path)?;
            assert!(annotation.contains(extra));
            assert_eq!(annotation.matches("archival_status_timestamp").count(), 1);
            assert_eq!(annotation.matches("archived:").count(), 2);
            let fts_header = db.query_row("SELECT title,archived FROM conversations_fts WHERE conversation_id='sample' AND chunk_index=-1",[],|r|Ok((r.get::<_,String>(0)?,r.get::<_,bool>(1)?)))?;
            assert_eq!(fts_header, (title.into(), archived));
            assert_eq!(db.query_row("SELECT count(*) FROM conversations_fts WHERE (title='other' OR title='') AND archived=0",[],|r|r.get::<_,i64>(0))?,2);
        }
        assert_eq!(db.query_row("SELECT title,raw_summary FROM conversation_summaries WHERE conversation_id='sample'",[],|r|Ok((r.get::<_,String>(0)?,r.get::<_,Vec<u8>>(1)?)))?,(title.into(),blob));
        assert_eq!(fs::read(transcript)?, before);
        Ok(())
    }

    #[test]
    fn antigravity_metadata_selects_only_the_listed_app_copy_and_rejects_malformed_data(
    ) -> AppResult<()> {
        let tmp = TestDir::new("metadata-app");
        let cli = &tmp.path;
        let app = cli.join("unused-app");
        seed_antigravity_root(cli, "same", "cli");
        seed_antigravity_root(&app, "same", "app");
        let app_item =
            crate::antigravity_sessions::list_sessions(&cli.join("missing"), &app)?.remove(0);
        let rename = |id: &str, locator: Option<String>| {
            crate::sessions::rename_session_with_dirs(
                Some("antigravity".into()),
                fixture_dirs(cli),
                id.into(),
                locator,
                "custom".into(),
                &crate::family::FamilyLock::default(),
            )
        };
        let ann = app.join("annotations/same.pbtxt");
        let original = fs::read(&ann)?;
        assert!(rename("same", None).is_err());
        assert!(rename("wrong", Some(app_item.rollout_path.clone())).is_err());
        assert_eq!(fs::read(&ann)?, original);
        fs::remove_file(&ann)?;
        rename("same", Some(app_item.rollout_path.clone()))?;
        assert_eq!(fs::read(cli.join("annotations/same.pbtxt"))?, original);
        assert!(fs::read_to_string(&ann)?.contains("custom"));
        for broken in [
            "title:\"unfinished",
            "archived:true archived:false",
            "extra:{ title:\"nested\"",
        ] {
            fs::write(&ann, broken)?;
            assert!(rename("same", Some(app_item.rollout_path.clone())).is_err());
            assert_eq!(fs::read_to_string(&ann)?, broken);
        }
        Ok(())
    }

    #[test]
    fn antigravity_metadata_busy_and_failed_commit_leave_both_copies_unchanged() -> AppResult<()> {
        let tmp = TestDir::new("metadata-rollback");
        let root = &tmp.path;
        seed_antigravity_root(root, "sample", "app");
        let ann = root.join("annotations/sample.pbtxt");
        let original = fs::read(&ann)?;
        let db = Connection::open(root.join("conversation_summaries.db"))?;
        let rename = || {
            crate::sessions::rename_session_with_dirs(
                Some("antigravity".into()),
                fixture_dirs(root),
                "sample".into(),
                None,
                "not committed".into(),
                &crate::family::FamilyLock::default(),
            )
        };
        db.execute("UPDATE conversation_summaries SET not_fully_idle = 1", [])?;
        assert!(rename().unwrap_err().to_string().contains("SESSION_BUSY"));
        assert_eq!(fs::read(&ann)?, original);
        db.execute_batch(
            "UPDATE conversation_summaries SET not_fully_idle = 0;
             CREATE TABLE bad_reference (ref TEXT REFERENCES conversation_summaries(conversation_id)
                 DEFERRABLE INITIALLY DEFERRED);
             CREATE TRIGGER fail_commit AFTER UPDATE OF title ON conversation_summaries
             BEGIN INSERT INTO bad_reference VALUES ('missing'); END;",
        )?;
        let error = rename().unwrap_err();
        assert!(error.to_string().contains("FOREIGN KEY"), "{error}");
        assert_eq!(fs::read(&ann)?, original);
        assert_eq!(
            db.query_row("SELECT title FROM conversation_summaries", [], |r| r
                .get::<_, String>(0))?,
            "Sample AG Title"
        );
        Ok(())
    }

    #[test]
    fn failed_summary_commit_preserves_existing_session_assets() -> AppResult<()> {
        let tmp = TestDir::new("rollback");
        let src = tmp.path.join("src");
        let dst = tmp.path.join("dst");
        let id = "local-session";
        seed_antigravity_root(&src, id, "cli");
        seed_antigravity_root(&dst, id, "cli");
        let assets = tmp.path.join("assets");
        let snap = export_session_assets(
            &fixture_dirs(&src),
            id,
            None,
            &tmp.path.join("snapshot.json"),
            &assets,
        )?;
        let db = dst.join("conversations/local-session.db");
        Connection::open(&db)?.execute("UPDATE steps SET step_payload = X'CAFE'", [])?;
        let plan = dst.join("brain/local-session/plan.md");
        fs::write(&plan, "local plan")?;
        let ann = dst.join("annotations/local-session.pbtxt");
        fs::write(&ann, "local annotation")?;
        let writer = Connection::open(&db)?;
        writer.execute_batch("BEGIN IMMEDIATE;")?;
        let err = import_session_assets(
            &fixture_dirs(&dst),
            &snap,
            Some(&assets),
            true,
            &HashMap::new(),
        )
        .unwrap_err();
        assert!(err.to_string().contains("SESSION_BUSY"), "{err}");
        writer.execute_batch("ROLLBACK;")?;
        drop(writer);
        assert_eq!(fs::read_to_string(&plan)?, "local plan");
        // A concurrent reader allows BEGIN IMMEDIATE and the upsert, but blocks COMMIT.
        let reader = Connection::open(dst.join("conversation_summaries.db"))?;
        reader.execute_batch("PRAGMA journal_mode=DELETE; UPDATE conversation_summaries SET title = 'local'; BEGIN; SELECT * FROM conversation_summaries;")?;
        let err = import_session_assets(
            &fixture_dirs(&dst),
            &snap,
            Some(&assets),
            true,
            &HashMap::new(),
        )
        .unwrap_err();
        assert!(err.to_string().contains("SESSION_BUSY"), "{err}");
        reader.execute_batch("ROLLBACK;")?;
        assert_eq!(fs::read_to_string(plan)?, "local plan");
        assert_eq!(fs::read_to_string(ann)?, "local annotation");
        let bytes: Vec<u8> =
            Connection::open(db)?
                .query_row("SELECT step_payload FROM steps", [], |row| row.get(0))?;
        assert_eq!(bytes, [0xca, 0xfe]);
        let title: String =
            reader.query_row("SELECT title FROM conversation_summaries", [], |row| {
                row.get(0)
            })?;
        assert_eq!(title, "local");
        Ok(())
    }

    #[test]
    fn rejects_incomplete_assets_and_unrelated_fts_rows_before_writing() -> AppResult<()> {
        let tmp = TestDir::new("missing");
        let src = tmp.path.join("src");
        let dst = tmp.path.join("dst");
        seed_antigravity_root(&src, "one", "cli");
        let assets = tmp.path.join("assets");
        let mut snap = export_session_assets(
            &fixture_dirs(&src),
            "one",
            None,
            &tmp.path.join("snapshot.json"),
            &assets,
        )?;
        for file in ["annotation.pbtxt", "chapter_title.pb"] {
            fs::rename(assets.join(file), assets.join("missing"))?;
            assert!(
                import_session_assets(
                    &fixture_dirs(&dst),
                    &snap,
                    Some(&assets),
                    true,
                    &HashMap::new()
                )
                .is_err(),
                "{file}"
            );
            assert!(!dst.join("conversations/one.db").exists());
            fs::rename(assets.join("missing"), assets.join(file))?;
        }
        snap.fts_rows.push(BTreeMap::from([(
            "conversation_id".into(),
            SnapshotValue::Text("another".into()),
        )]));
        assert!(validate_snapshot(&snap).is_err());
        Ok(())
    }

    #[test]
    fn export_rejects_a_corrupt_conversation_database() -> AppResult<()> {
        let tmp = TestDir::new("corrupt");
        let src = tmp.path.join("源目录");
        seed_antigravity_root(&src, "one", "cli");
        fs::write(src.join("conversations/one.db"), b"not a sqlite database")?;
        assert!(export_session_assets(
            &fixture_dirs(&src),
            "one",
            None,
            &tmp.path.join("snap.json"),
            &tmp.path.join("assets")
        )
        .is_err());
        Ok(())
    }

    #[test]
    fn listing_and_export_leave_source_untouched_and_include_live_wal() -> AppResult<()> {
        let tmp = TestDir::new("live-wal");
        let src = tmp.path.join("源目录#1");
        seed_antigravity_root(&src, "one", "cli");
        let summaries = src.join("conversation_summaries.db");
        Connection::open(&summaries)?.execute_batch("PRAGMA journal_mode=WAL;")?;
        let db = src.join("conversations/one.db");
        let writer = Connection::open(&db)?;
        writer
            .execute_batch("PRAGMA wal_autocheckpoint=0; INSERT INTO steps VALUES (1, X'ABCD');")?;
        assert!(fs::metadata(sidecar_sqlite_path(&db, "-wal"))?.len() > 0);
        let listed = crate::antigravity_sessions::list_sessions(&src, &tmp.path.join("unused"))?;
        let assets = tmp.path.join("assets");
        export_session_assets(
            &fixture_dirs(&src),
            "one",
            Some(&listed[0].rollout_path),
            &tmp.path.join("snap.json"),
            &assets,
        )?;
        assert!(!sidecar_sqlite_path(&summaries, "-shm").exists());
        assert!(!sidecar_sqlite_path(&summaries, "-wal").exists());
        let saved = Connection::open(assets.join("conversation.db"))?;
        assert_eq!(
            saved.query_row("SELECT count(*) FROM steps", [], |r| r.get::<_, i64>(0))?,
            2
        );
        Ok(())
    }
}
