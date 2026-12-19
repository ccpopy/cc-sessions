use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Component, Path, PathBuf};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use chrono::{SecondsFormat, Utc};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::error::{AppError, AppResult};
use crate::models::{DeleteResult, PreviewEvent, SessionMetaBrief, SessionSummary, UserPromptList};
use crate::paths;

const PROVIDER: &str = "opencode";
const LOCATOR_PREFIX: &str = "opencode:";

#[derive(Debug, Serialize, Deserialize)]
struct SessionLocator {
    db: String,
    session: String,
}

#[derive(Default)]
struct SessionDetails {
    first_user_message: String,
    model: Option<String>,
    tokens_used: i64,
    bytes: u64,
}

struct RawSessionRow {
    id: String,
    project_id: String,
    parent_id: Option<String>,
    directory: String,
    title: String,
    version: String,
    model: Option<String>,
    time_created: i64,
    time_updated: i64,
    time_archived: Option<i64>,
}

#[derive(Clone)]
struct MessageRow {
    id: String,
    session_id: String,
    role: String,
    parent_id: Option<String>,
    finish: Option<String>,
    model: Option<String>,
    tokens: i64,
    created_at_ms: i64,
}

pub fn default_data_dir() -> PathBuf {
    paths::default_opencode_dir()
}

pub fn database_path(data_dir: &Path) -> PathBuf {
    data_dir.join("opencode.db")
}

pub fn validate_data_dir(data_dir: &Path) -> AppResult<u32> {
    let db = database_path(data_dir);
    if !data_dir.is_dir() || !db.is_file() {
        return Ok(0);
    }
    let connection = open_readonly(&db)?;
    let has_v1 = table_exists(&connection, "session")?;
    let has_v2 = table_exists(&connection, "session_v2")?;
    let count = match (has_v1, has_v2) {
        (true, true) => connection.query_row(
            "SELECT COUNT(*) FROM (SELECT id FROM session UNION SELECT id FROM session_v2)",
            [],
            |row| row.get::<_, u32>(0),
        )?,
        (true, false) => connection.query_row("SELECT COUNT(*) FROM session", [], |row| {
            row.get::<_, u32>(0)
        })?,
        (false, true) => connection.query_row("SELECT COUNT(*) FROM session_v2", [], |row| {
            row.get::<_, u32>(0)
        })?,
        (false, false) => 0,
    };
    Ok(count)
}

pub fn list_sessions(data_dir: &Path) -> AppResult<Vec<SessionSummary>> {
    let db_path = database_path(data_dir);
    let connection = open_readonly(&db_path)?;
    let details = load_session_details(&connection)?;
    let database_bytes = fs::metadata(&db_path)
        .map(|metadata| metadata.len())
        .unwrap_or(0);
    let rows = load_session_rows(&connection)?;
    let mut sessions = Vec::with_capacity(rows.len());
    for row in rows {
        let detail = details.get(&row.id);
        let cwd = paths::strip_verbatim(&row.directory);
        let model = detail.and_then(|value| value.model.clone()).or(row.model);
        sessions.push(SessionSummary {
            provider: PROVIDER.into(),
            id: row.id.clone(),
            rollout_path: encode_locator(&db_path, &row.id)?,
            cwd_display: paths::basename_display(&cwd),
            cwd,
            title: row.title,
            first_user_message: detail
                .map(|value| value.first_user_message.clone())
                .unwrap_or_default(),
            model,
            reasoning_effort: None,
            source: row.parent_id.map(|parent| format!("parent:{parent}")),
            agent_nickname: None,
            agent_role: None,
            conversion_origin: None,
            tokens_used: detail.map(|value| value.tokens_used).unwrap_or_default(),
            created_at: row.time_created / 1000,
            updated_at: row.time_updated / 1000,
            activity_at_ms: None,
            archived: row.time_archived.is_some(),
            git_branch: None,
            rollout_bytes: detail
                .map(|value| value.bytes)
                .filter(|bytes| *bytes > 0)
                .unwrap_or(database_bytes),
            logs_count: 0,
            has_backup: false,
            resume_command: crate::fs_ops::session_resume_command("opencode", &row.id),
        });
        let _ = (row.project_id, row.version);
    }
    Ok(sessions)
}

fn load_session_rows(connection: &Connection) -> AppResult<Vec<RawSessionRow>> {
    let mut by_id: HashMap<String, RawSessionRow> = HashMap::new();
    for table in ["session", "session_v2"] {
        if !table_exists(connection, table)? {
            continue;
        }
        for row in read_session_table_rows(connection, table)? {
            match by_id.get(&row.id) {
                Some(existing) if existing.time_updated > row.time_updated => {}
                _ => {
                    by_id.insert(row.id.clone(), row);
                }
            }
        }
    }
    let mut rows = by_id.into_values().collect::<Vec<_>>();
    rows.sort_by(|left, right| {
        right
            .time_updated
            .cmp(&left.time_updated)
            .then_with(|| right.time_created.cmp(&left.time_created))
            .then_with(|| left.id.cmp(&right.id))
    });
    Ok(rows)
}

fn read_session_table_rows(connection: &Connection, table: &str) -> AppResult<Vec<RawSessionRow>> {
    let columns = table_column_names(connection, table)?;
    let select_or_null = |name: &str, fallback: &str| {
        if columns.contains(name) {
            name.to_string()
        } else {
            fallback.to_string()
        }
    };
    let project_expr = select_or_null("project_id", "''");
    let parent_expr = select_or_null("parent_id", "NULL");
    let dir_expr = select_or_null("directory", "''");
    let title_expr = select_or_null("title", "''");
    let version_expr = select_or_null("version", if table == "session_v2" { "'v2'" } else { "''" });
    let model_expr = select_or_null("model", "NULL");
    let created_expr = select_or_null("time_created", "0");
    let updated_expr = select_or_null("time_updated", &created_expr);
    let archived_expr = select_or_null("time_archived", "NULL");

    let sql = format!(
        "SELECT id, {project_expr}, {parent_expr}, {dir_expr}, {title_expr}, {version_expr}, {model_expr}, {created_expr}, {updated_expr}, {archived_expr}
         FROM {table} ORDER BY {updated_expr} DESC, {created_expr} DESC"
    );
    let mut statement = connection.prepare(&sql)?;
    let rows = statement.query_map([], |row| {
        let raw_model: Option<String> = row.get(6)?;
        Ok(RawSessionRow {
            id: row.get(0)?,
            project_id: row.get::<_, Option<String>>(1)?.unwrap_or_default(),
            parent_id: row.get(2)?,
            directory: row.get::<_, Option<String>>(3)?.unwrap_or_default(),
            title: row.get::<_, Option<String>>(4)?.unwrap_or_default(),
            version: row.get::<_, Option<String>>(5)?.unwrap_or_default(),
            model: raw_model.as_deref().and_then(parse_session_model_column),
            time_created: row.get::<_, Option<i64>>(7)?.unwrap_or(0),
            time_updated: row.get::<_, Option<i64>>(8)?.unwrap_or(0),
            time_archived: row.get(9)?,
        })
    })?;
    rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
}

fn parse_session_model_column(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(value) = serde_json::from_str::<Value>(trimmed) {
        return value
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
            .or_else(|| extract_model_from_value(&value));
    }
    Some(trimmed.to_string())
}

pub fn preview_range(locator: &str, offset: usize, limit: usize) -> AppResult<Vec<PreviewEvent>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let locator = decode_locator(locator)?;
    let connection = open_readonly(Path::new(&locator.db))?;
    load_preview_page(&connection, &locator.session, offset, limit)
}

pub(crate) fn load_preview_events_from_locator(locator: &str) -> AppResult<Vec<PreviewEvent>> {
    let locator = decode_locator(locator)?;
    let connection = open_readonly(Path::new(&locator.db))?;
    load_preview_events(&connection, &locator.session)
}

pub fn preview_user_prompts(locator: &str) -> AppResult<UserPromptList> {
    let locator = decode_locator(locator)?;
    let connection = open_readonly(Path::new(&locator.db))?;
    let events = load_preview_events(&connection, &locator.session)?;
    Ok(crate::rollout::user_prompts_from_events(events, |event| {
        matches!(event.role.as_str(), "assistant" | "reasoning" | "tool_call")
    }))
}

pub fn preview_meta(locator: &str) -> AppResult<SessionMetaBrief> {
    let locator = decode_locator(locator)?;
    let connection = open_readonly(Path::new(&locator.db))?;
    for table in ["session", "session_v2"] {
        if !table_exists(&connection, table)? {
            continue;
        }
        let columns = table_column_names(&connection, table)?;
        let dir_expr = if columns.contains("directory") {
            "directory"
        } else {
            "''"
        };
        let version_expr = if columns.contains("version") {
            "version"
        } else if table == "session_v2" {
            "'v2'"
        } else {
            "''"
        };
        let created_expr = if columns.contains("time_created") {
            "time_created"
        } else {
            "0"
        };
        let found = connection
            .query_row(
                &format!(
                    "SELECT id, {dir_expr}, {version_expr}, {created_expr} FROM {table} WHERE id = ?1"
                ),
                [&locator.session],
                |row| {
                    let created: i64 = row.get::<_, Option<i64>>(3)?.unwrap_or(0);
                    Ok(SessionMetaBrief {
                        id: Some(row.get(0)?),
                        timestamp: timestamp(created),
                        cwd: row.get::<_, Option<String>>(1)?,
                        originator: Some("OpenCode".into()),
                        cli_version: row.get::<_, Option<String>>(2)?,
                        source: Some("opencode.db".into()),
                        model_provider: Some(PROVIDER.into()),
                    })
                },
            )
            .optional()?;
        if let Some(meta) = found {
            return Ok(meta);
        }
    }
    Err(AppError::NotFound(format!(
        "OpenCode 会话不存在: {}",
        locator.session
    )))
}

pub(crate) fn session_table_for_id(
    connection: &Connection,
    id: &str,
) -> AppResult<Option<&'static str>> {
    let mut found = None;
    for table in ["session", "session_v2"] {
        if table_exists(connection, table)?
            && connection.query_row(
                &format!("SELECT EXISTS(SELECT 1 FROM {table} WHERE id = ?1)"),
                [id],
                |r| r.get::<_, bool>(0),
            )?
            && found.replace(table).is_some()
        {
            return Err(AppError::Other(format!(
                "OpenCode 新旧会话表同时包含 {id}，无法确定归属"
            )));
        }
    }
    Ok(found)
}

pub(crate) fn descendant_session_ids(
    connection: &Connection,
    table: &str,
    session_id: &str,
) -> AppResult<Vec<String>> {
    if !table_column_names(connection, table)?.contains("parent_id") {
        return Ok(vec![session_id.to_string()]);
    }
    let mut statement = connection.prepare(&format!(
        "WITH RECURSIVE descendants(id) AS (
            SELECT id FROM {table} WHERE id = ?1
            UNION
            SELECT child.id FROM {table} child JOIN descendants parent ON child.parent_id = parent.id
         ) SELECT id FROM descendants",
    ))?;
    let rows = statement.query_map([session_id], |row| row.get::<_, String>(0))?;
    let ids = rows.collect::<Result<Vec<_>, _>>()?;
    let other = if table == "session" {
        "session_v2"
    } else {
        "session"
    };
    if table_exists(connection, other)? {
        let mut check = connection.prepare(&format!("SELECT 1 FROM {other} WHERE id=?1"))?;
        for id in &ids {
            if check.exists([id])? {
                return Err(AppError::Other(format!(
                    "OpenCode 新旧会话表同时包含 {id}，无法确定归属"
                )));
            }
        }
    }
    Ok(ids)
}

fn update_session_field(
    data_dir: &Path,
    id: &str,
    field: &str,
    value: impl rusqlite::ToSql,
) -> AppResult<u32> {
    let mut db = open_writable(&database_path(data_dir))?;
    let transaction = db.transaction()?;
    let table = session_table_for_id(&transaction, id)?
        .ok_or_else(|| AppError::NotFound(format!("OpenCode 会话不存在: {id}")))?;
    let changed = transaction.execute(
        &format!("UPDATE {table} SET {field} = ?1 WHERE id = ?2"),
        params![value, id],
    )?;
    transaction.commit()?;
    Ok(changed as u32)
}

pub fn set_archived(data_dir: &Path, id: &str, archived: bool) -> AppResult<()> {
    update_session_field(data_dir, id, "time_archived", archived.then(current_millis))?;
    Ok(())
}

pub fn rename_session(data_dir: &Path, id: &str, title: &str) -> AppResult<u32> {
    let title = title.trim();
    if title.is_empty() {
        return Err(AppError::Other("会话名称不能为空".into()));
    }
    if title.chars().count() > 120 {
        return Err(AppError::Other("会话名称过长（最多 120 个字符）".into()));
    }
    update_session_field(data_dir, id, "title", title)
}

pub fn delete_session(data_dir: &Path, id: &str) -> AppResult<DeleteResult> {
    let db = database_path(data_dir);
    let mut connection = open_writable(&db)?;
    connection.execute_batch("PRAGMA foreign_keys = ON")?;
    let transaction = connection.transaction()?;
    let Some(table) = session_table_for_id(&transaction, id)? else {
        return Ok(DeleteResult {
            id: id.into(),
            rollout_path: None,
            threads_rows_deleted: 0,
            logs_rows_deleted: 0,
            history_rows_deleted: 0,
            rollout_deleted: false,
            rollout_missing: true,
            sidecar_deleted: false,
            tasks_deleted: false,
            file_history_deleted: false,
            shared_data_preserved: false,
            desktop_restart_required: false,
            ok: true,
            error: None,
        });
    };
    let descendant_ids = descendant_session_ids(&transaction, table, id)?;

    let has_message = table_exists(&transaction, "message")?;
    let has_part = table_exists(&transaction, "part")?;
    let has_session_message = table_exists(&transaction, "session_message")?;
    let has_session_part = table_exists(&transaction, "session_part")?;
    let has_session_input = table_exists(&transaction, "session_input")?;
    let has_session_entry = table_exists(&transaction, "session_entry")?;
    let has_event = table_exists(&transaction, "event")?;
    let has_event_sequence = table_exists(&transaction, "event_sequence")?;
    let mut related_rows = 0u32;
    for descendant_id in &descendant_ids {
        if has_message {
            related_rows = related_rows.saturating_add(transaction.query_row(
                "SELECT COUNT(*) FROM message WHERE session_id = ?1",
                [descendant_id],
                |row| row.get::<_, u32>(0),
            )?);
        }
        if has_part {
            related_rows = related_rows.saturating_add(transaction.query_row(
                "SELECT COUNT(*) FROM part WHERE session_id = ?1",
                [descendant_id],
                |row| row.get::<_, u32>(0),
            )?);
        }
        for (table, exists) in [
            ("session_part", has_session_part),
            ("session_message", has_session_message),
            ("session_input", has_session_input),
            ("session_entry", has_session_entry),
        ] {
            if exists && table_column_names(&transaction, table)?.contains("session_id") {
                related_rows = related_rows.saturating_add(transaction.query_row(
                    &format!("SELECT COUNT(*) FROM {table} WHERE session_id = ?1"),
                    [descendant_id],
                    |row| row.get::<_, u32>(0),
                )?);
                transaction.execute(
                    &format!("DELETE FROM {table} WHERE session_id = ?1"),
                    [descendant_id],
                )?;
            }
        }
        if has_event {
            related_rows = related_rows.saturating_add(transaction.query_row(
                "SELECT COUNT(*) FROM event WHERE aggregate_id = ?1",
                [descendant_id],
                |row| row.get::<_, u32>(0),
            )?);
            transaction.execute("DELETE FROM event WHERE aggregate_id = ?1", [descendant_id])?;
        }
        if has_event_sequence {
            related_rows = related_rows.saturating_add(transaction.execute(
                "DELETE FROM event_sequence WHERE aggregate_id = ?1",
                [descendant_id],
            )? as u32);
        }
    }

    let mut deleted = 0u32;
    for descendant_id in descendant_ids.iter().rev() {
        deleted = deleted.saturating_add(transaction.execute(
            &format!("DELETE FROM {table} WHERE id = ?1"),
            [descendant_id],
        )? as u32);
    }
    transaction.commit()?;

    for descendant_id in &descendant_ids {
        remove_session_diff_if_present(data_dir, descendant_id);
    }

    Ok(DeleteResult {
        id: id.into(),
        rollout_path: Some(encode_locator(&db, id)?),
        threads_rows_deleted: deleted,
        logs_rows_deleted: related_rows,
        history_rows_deleted: 0,
        rollout_deleted: true,
        rollout_missing: false,
        sidecar_deleted: false,
        tasks_deleted: false,
        file_history_deleted: false,
        shared_data_preserved: false,
        desktop_restart_required: false,
        ok: true,
        error: None,
    })
}

fn remove_session_diff_if_present(data_dir: &Path, session_id: &str) {
    let diff_dir = data_dir.join("storage").join("session_diff");
    if !diff_dir.is_dir() {
        return;
    }
    let file_name = format!("{session_id}.json");
    let candidate = Path::new(&file_name);
    if candidate.components().count() != 1
        || !matches!(candidate.components().next(), Some(Component::Normal(_)))
    {
        return;
    }
    let target = diff_dir.join(&file_name);
    let Ok(meta) = fs::symlink_metadata(&target) else {
        return;
    };
    if meta.is_file() && !crate::path_safety::metadata_is_link_or_reparse(&meta) {
        let _ = crate::path_safety::remove_path(
            &diff_dir,
            &target,
            crate::path_safety::EntryKind::File,
            "OpenCode session_diff 文件",
        );
    }
}

fn load_session_details(connection: &Connection) -> AppResult<HashMap<String, SessionDetails>> {
    let mut details: HashMap<String, SessionDetails> = HashMap::new();
    let has_legacy = table_exists(connection, "message")? && table_exists(connection, "part")?;
    if has_legacy {
        let messages = load_messages(connection)?;
        for message in messages {
            let detail = details.entry(message.session_id.clone()).or_default();
            detail.model = message.model.clone().or_else(|| detail.model.clone());
            detail.tokens_used = detail.tokens_used.saturating_add(message.tokens);
            detail.bytes = detail
                .bytes
                .saturating_add(message.id.len() as u64 + message.role.len() as u64);
        }
        let mut statement = connection
            .prepare("SELECT session_id, SUM(octet_length(data)) FROM part GROUP BY session_id")?;
        let rows = statement.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, u64>(1)?))
        })?;
        for row in rows {
            let (session_id, bytes) = row?;
            crate::operation_metrics::record(|c| c.sql_rows += 1);
            let detail = details.entry(session_id).or_default();
            detail.bytes = detail.bytes.saturating_add(bytes);
        }
        // Only the first useful user text crosses the SQLite boundary. Tool payloads are never
        // materialized in Rust just to calculate their byte length.
        let mut first_prompt = connection.prepare(
            "SELECT p.id FROM part p JOIN message m ON m.id = p.message_id
             WHERE p.session_id = ?1
               AND CASE WHEN json_valid(m.data) THEN json_extract(m.data, '$.role') END = 'user'
             ORDER BY p.time_created, p.id",
        )?;
        let mut part_data = connection.prepare("SELECT data FROM part WHERE id = ?1")?;
        for (id, detail) in &mut details {
            let candidates = first_prompt.query_map([id], |row| row.get::<_, String>(0))?;
            for candidate in candidates {
                let data = part_data.query_row([candidate?], |row| row.get::<_, String>(0))?;
                crate::operation_metrics::record(|c| {
                    c.sql_rows += 2;
                    c.read_bytes += data.len() as u64;
                });
                let Ok(value) = serde_json::from_str::<Value>(&data) else {
                    continue;
                };
                if value.get("type").and_then(Value::as_str) != Some("text") {
                    continue;
                }
                let text = value
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                if !text.is_empty() {
                    detail.first_user_message = text.to_string();
                    break;
                }
            }
        }
    }
    if table_exists(connection, "session_message")? {
        load_v2_session_details(connection, &mut details)?;
        if table_exists(connection, "session_part")? {
            let mut sizes = connection.prepare(
                "SELECT session_id, SUM(octet_length(data)) FROM session_part GROUP BY session_id",
            )?;
            let mut rows = sizes.query([])?;
            while let Some(row) = rows.next()? {
                if let Some(detail) = details.get_mut(&row.get::<_, String>(0)?) {
                    detail.bytes = detail.bytes.saturating_add(row.get::<_, u64>(1)?);
                }
            }
        }
    }
    Ok(details)
}

pub(crate) fn session_uses_v2_messages(
    connection: &Connection,
    session_id: &str,
) -> AppResult<bool> {
    if !table_exists(connection, "session_message")? {
        return Ok(false);
    }
    if !table_column_names(connection, "session_message")?.contains("session_id") {
        return Ok(false);
    }
    let count: i64 = connection.query_row(
        "SELECT COUNT(*) FROM session_message WHERE session_id = ?1",
        [session_id],
        |row| row.get(0),
    )?;
    Ok(count > 0)
}

pub(crate) fn legacy_edit_tables_exist(connection: &Connection) -> AppResult<bool> {
    Ok(table_exists(connection, "session")?
        && table_exists(connection, "message")?
        && table_exists(connection, "part")?)
}

fn load_v2_session_details(
    connection: &Connection,
    details: &mut HashMap<String, SessionDetails>,
) -> AppResult<()> {
    let columns = table_column_names(connection, "session_message")?;
    if !columns.contains("session_id") || !columns.contains("data") {
        return Ok(());
    }
    let type_expr = if columns.contains("type") {
        "type"
    } else {
        "NULL"
    };
    let order_expr = if columns.contains("seq") {
        "seq ASC, time_created ASC, id ASC"
    } else if columns.contains("time_created") {
        "time_created ASC, id ASC"
    } else {
        "rowid ASC"
    };
    let mut statement = connection.prepare(&format!(
        "SELECT session_id, {type_expr}, data, octet_length(data) FROM session_message ORDER BY {order_expr}"
    ))?;
    let rows = statement.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, Option<String>>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, Option<i64>>(3)?,
        ))
    })?;
    for row in rows {
        let (session_id, row_type, data, octet_len) = row?;
        let detail = details.entry(session_id).or_default();
        detail.bytes = detail
            .bytes
            .saturating_add(octet_len.unwrap_or(data.len() as i64).max(0) as u64);
        let Ok(value) = serde_json::from_str::<Value>(&data) else {
            continue;
        };
        if let Some(model) = extract_model_from_value(&value) {
            detail.model = Some(model);
        }
        detail.tokens_used = detail
            .tokens_used
            .saturating_add(extract_tokens_from_v2_value(&value));
        if detail.first_user_message.is_empty() {
            let role = v2_message_role(row_type.as_deref(), &value);
            if role == "user" {
                if let Some(text) = extract_first_text_from_v2_message(&value) {
                    detail.first_user_message = text;
                }
            }
        }
    }
    Ok(())
}

pub(crate) fn load_preview_events(
    connection: &Connection,
    session_id: &str,
) -> AppResult<Vec<PreviewEvent>> {
    load_preview_page(connection, session_id, 0, usize::MAX)
}

pub(crate) fn load_preview_page(
    connection: &Connection,
    session_id: &str,
    offset: usize,
    limit: usize,
) -> AppResult<Vec<PreviewEvent>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let has_legacy = table_exists(connection, "message")? && table_exists(connection, "part")?;
    if has_legacy {
        let legacy_events = load_legacy_preview_page(connection, session_id, offset, limit)?;
        if !legacy_events.is_empty() {
            return Ok(legacy_events);
        }
        if !session_uses_v2_messages(connection, session_id)? {
            return Ok(legacy_events);
        }
        let legacy_total: i64 = connection.query_row(
            "SELECT COUNT(*) FROM part WHERE session_id = ?1",
            [session_id],
            |row| row.get(0),
        )?;
        if legacy_total > 0 {
            return Ok(legacy_events);
        }
    }
    if session_uses_v2_messages(connection, session_id)? {
        return load_v2_preview_page(connection, session_id, offset, limit);
    }
    Ok(Vec::new())
}

fn load_legacy_preview_page(
    connection: &Connection,
    session_id: &str,
    offset: usize,
    limit: usize,
) -> AppResult<Vec<PreviewEvent>> {
    // Today each valid native part with a message emits exactly one display event (including
    // metadata parts). Filter invalid/orphan records BEFORE applying display-event offsets.
    // Materialize only the ordered keys so sorting never retains all part payloads.
    let mut statement = connection.prepare(
        "WITH page AS MATERIALIZED (
            SELECT p.id, p.time_created FROM part p
            WHERE p.session_id = ?1 AND json_valid(p.data)
              AND EXISTS (SELECT 1 FROM message m WHERE m.id = p.message_id AND m.session_id = ?1)
            ORDER BY p.time_created, p.id LIMIT ?2 OFFSET ?3
         )
         SELECT p.id, p.message_id, p.time_created, p.data, m.session_id, m.time_created, m.data
         FROM page JOIN part p ON p.id = page.id JOIN message m ON m.id = p.message_id
         ORDER BY page.time_created, page.id",
    )?;
    let rows = statement.query_map(
        params![
            session_id,
            i64::try_from(limit).unwrap_or(i64::MAX),
            i64::try_from(offset).unwrap_or(i64::MAX)
        ],
        |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, i64>(5)?,
                row.get::<_, String>(6)?,
            ))
        },
    )?;
    let mut events = Vec::new();
    for row in rows {
        let (part_id, message_id, created, data, source_session, message_created, message_data) =
            row?;
        crate::operation_metrics::record(|c| {
            c.sql_rows += 1;
            c.read_bytes += (data.len() + message_data.len()) as u64;
        });
        let message = parse_message(message_id, source_session, message_created, &message_data);
        let Ok(part) = serde_json::from_str::<Value>(&data) else {
            continue;
        };
        let raw = opencode_part_to_preview_raw(&message, &part_id, created, part);
        if let Some(event) = crate::claude_sessions::classify_preview(offset + events.len(), raw) {
            events.push(event);
        }
    }
    Ok(events)
}

fn load_v2_preview_page(
    connection: &Connection,
    session_id: &str,
    offset: usize,
    limit: usize,
) -> AppResult<Vec<PreviewEvent>> {
    let columns = table_column_names(connection, "session_message")?;
    // OpenCode 2.6 的新回复按 ordinal 分块；导入的旧会话仍可能将 content 内嵌在消息中。
    let mut parts = if table_exists(connection, "session_part")? {
        Some(connection.prepare(
            "SELECT data FROM session_part WHERE session_id=?1 AND message_id=?2 ORDER BY ordinal",
        )?)
    } else {
        None
    };
    let id_expr = if columns.contains("id") {
        "id"
    } else {
        "CAST(rowid AS TEXT)"
    };
    let type_expr = if columns.contains("type") {
        "type"
    } else {
        "NULL"
    };
    let seq_expr = if columns.contains("seq") {
        "seq"
    } else {
        "rowid"
    };
    let created_expr = if columns.contains("time_created") {
        "time_created"
    } else {
        "0"
    };
    let order_expr = if columns.contains("seq") {
        "seq ASC, time_created ASC, id ASC"
    } else if columns.contains("time_created") {
        "time_created ASC, id ASC"
    } else {
        "rowid ASC"
    };
    let mut statement = connection.prepare(&format!(
        "SELECT {id_expr}, {type_expr}, {seq_expr}, {created_expr}, data
         FROM session_message WHERE session_id = ?1 ORDER BY {order_expr}"
    ))?;
    let rows = statement.query_map([session_id], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, Option<String>>(1)?,
            row.get::<_, Option<i64>>(2)?,
            row.get::<_, Option<i64>>(3)?,
            row.get::<_, String>(4)?,
        ))
    })?;
    let mut events = Vec::new();
    let mut event_index = 0usize;
    for row in rows {
        let (msg_id, row_type, seq, created, data) = row?;
        crate::operation_metrics::record(|c| {
            c.sql_rows += 1;
            c.read_bytes += data.len() as u64;
        });
        let Ok(mut value) = serde_json::from_str::<Value>(&data) else {
            continue;
        };
        if let Some(parts) = parts
            .as_mut()
            .filter(|_| row_type.as_deref() == Some("assistant"))
        {
            let mut rows = parts.query([session_id, &msg_id])?;
            let mut blocks = Vec::new();
            while let Some(row) = rows.next()? {
                let data: String = row.get(0)?;
                crate::operation_metrics::record(|c| {
                    c.sql_rows += 1;
                    c.read_bytes += data.len() as u64;
                });
                blocks.push(serde_json::from_str(&data)?);
            }
            if !blocks.is_empty() {
                let object = value.as_object_mut().ok_or_else(|| {
                    AppError::Other(format!("OpenCode 消息 {msg_id} 缺少正文对象"))
                })?;
                object.insert("content".into(), Value::Array(blocks));
            }
        }
        let raw_events = v2_session_message_to_raw_events(
            session_id,
            &msg_id,
            row_type.as_deref(),
            seq,
            created.unwrap_or(0),
            &value,
        );
        for raw in raw_events {
            if let Some(event) = crate::claude_sessions::classify_preview(event_index, raw) {
                if event_index >= offset {
                    events.push(event);
                    if events.len() >= limit {
                        return Ok(events);
                    }
                }
                event_index += 1;
            }
        }
    }
    Ok(events)
}

fn v2_session_message_to_raw_events(
    session_id: &str,
    msg_id: &str,
    row_type: Option<&str>,
    seq: Option<i64>,
    created_ms: i64,
    value: &Value,
) -> Vec<Value> {
    let role = v2_message_role(row_type, value);
    let model = extract_model_from_value(value);
    let finish = value
        .get("finish")
        .or_else(|| value.get("info").and_then(|info| info.get("finish")))
        .and_then(Value::as_str)
        .map(str::to_string);
    let parent_id = value
        .get("parentID")
        .or_else(|| value.get("info").and_then(|info| info.get("parentID")))
        .and_then(Value::as_str)
        .map(str::to_string);
    let message = MessageRow {
        id: msg_id.to_string(),
        session_id: session_id.to_string(),
        role: role.clone(),
        parent_id,
        finish,
        model: model.clone(),
        tokens: extract_tokens_from_v2_value(value),
        created_at_ms: created_ms,
    };

    if let Some(parts) = value.get("parts").and_then(Value::as_array) {
        let mut out = Vec::with_capacity(parts.len());
        for (idx, part) in parts.iter().enumerate() {
            let part_id = part
                .get("id")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| format!("{msg_id}:part-{idx}"));
            out.push(opencode_part_to_preview_raw(
                &message,
                &part_id,
                created_ms,
                part.clone(),
            ));
        }
        if !out.is_empty() {
            return out;
        }
    }

    if let Some(content) = value.get("content") {
        if let Some(text) = content.as_str() {
            if !text.trim().is_empty() {
                return vec![opencode_part_to_preview_raw(
                    &message,
                    msg_id,
                    created_ms,
                    json!({ "type": "text", "text": text }),
                )];
            }
        } else if let Some(blocks) = content.as_array() {
            let mut out = Vec::with_capacity(blocks.len());
            for (idx, block) in blocks.iter().enumerate() {
                let block_type = block.get("type").and_then(Value::as_str).unwrap_or("");
                let normalized_part = match block_type {
                    "text" => block.clone(),
                    "reasoning" | "thinking" => json!({
                        "type": "reasoning",
                        "text": block
                            .get("text")
                            .or_else(|| block.get("thinking"))
                            .or_else(|| block.get("reasoning"))
                            .and_then(Value::as_str)
                            .unwrap_or("")
                    }),
                    "tool" => block.clone(),
                    "tool_use" | "tool-call" => json!({
                        "type": "tool",
                        "callID": block.get("id").or_else(|| block.get("toolCallId")).cloned().unwrap_or(Value::Null),
                        "tool": block.get("name").or_else(|| block.get("toolName")).cloned().unwrap_or(Value::String("tool".into())),
                        "state": {
                            "input": block.get("input").or_else(|| block.get("args")).cloned().unwrap_or(Value::Null)
                        }
                    }),
                    _ => block.clone(),
                };
                out.push(opencode_part_to_preview_raw(
                    &message,
                    &format!("{msg_id}:block-{idx}"),
                    created_ms,
                    normalized_part,
                ));
            }
            if !out.is_empty() {
                return out;
            }
        }
    }

    if let Some(text) = value.get("text").and_then(Value::as_str) {
        if !text.trim().is_empty() {
            return vec![opencode_part_to_preview_raw(
                &message,
                msg_id,
                created_ms,
                json!({ "type": "text", "text": text }),
            )];
        }
    }

    let kind = row_type
        .or_else(|| value.get("type").and_then(Value::as_str))
        .unwrap_or("session_message");
    vec![json!({
        "type": kind,
        "timestamp": timestamp(created_ms),
        "content": value
            .get("summary")
            .or_else(|| value.get("text"))
            .and_then(Value::as_str)
            .unwrap_or(""),
        "opencode": {
            "session_id": session_id,
            "message_id": msg_id,
            "seq": seq,
            "schema": "session_message",
            "part_type": kind,
            "data": value,
        }
    })]
}

fn v2_message_role(row_type: Option<&str>, value: &Value) -> String {
    let raw = value
        .get("role")
        .or_else(|| value.get("info").and_then(|info| info.get("role")))
        .and_then(Value::as_str)
        .or(row_type)
        .unwrap_or("other");
    match raw {
        "user" | "assistant" => raw.to_string(),
        _ => "other".to_string(),
    }
}

fn extract_model_from_value(value: &Value) -> Option<String> {
    value
        .get("modelID")
        .or_else(|| value.get("model").and_then(|m| m.get("modelID")))
        .or_else(|| value.get("model").and_then(|m| m.get("id")))
        .or_else(|| value.get("model").filter(|m| m.is_string()))
        .or_else(|| value.get("info").and_then(|info| info.get("modelID")))
        .or_else(|| {
            value
                .get("info")
                .and_then(|info| info.get("model"))
                .and_then(|m| m.get("modelID"))
        })
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .map(str::to_string)
}

fn extract_tokens_from_v2_value(value: &Value) -> i64 {
    let direct = message_tokens(value);
    if direct > 0 {
        return direct;
    }
    value.get("info").map(message_tokens).unwrap_or(0)
}

fn extract_first_text_from_v2_message(value: &Value) -> Option<String> {
    if let Some(parts) = value.get("parts").and_then(Value::as_array) {
        for part in parts {
            if part.get("type").and_then(Value::as_str) == Some("text") {
                if let Some(text) = part
                    .get("text")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|text| !text.is_empty())
                {
                    return Some(text.to_string());
                }
            }
        }
    }
    if let Some(content) = value.get("content") {
        if let Some(text) = content
            .as_str()
            .map(str::trim)
            .filter(|text| !text.is_empty())
        {
            return Some(text.to_string());
        }
        if let Some(blocks) = content.as_array() {
            for block in blocks {
                if block.get("type").and_then(Value::as_str) == Some("text") {
                    if let Some(text) = block
                        .get("text")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|text| !text.is_empty())
                    {
                        return Some(text.to_string());
                    }
                }
            }
        }
    }
    value
        .get("text")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

fn table_column_names(connection: &Connection, table: &str) -> AppResult<HashSet<String>> {
    let mut statement = connection.prepare(&format!("PRAGMA table_info(\"{table}\")"))?;
    let rows = statement.query_map([], |row| row.get::<_, String>(1))?;
    rows.collect::<Result<HashSet<_>, _>>().map_err(Into::into)
}

fn load_messages(connection: &Connection) -> AppResult<Vec<MessageRow>> {
    let mut statement = connection.prepare(
        "SELECT id, session_id, time_created, data FROM message ORDER BY time_created ASC, id ASC",
    )?;
    let mut rows = statement.query([])?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        let data: String = row.get(3)?;
        crate::operation_metrics::record(|c| {
            c.sql_rows += 1;
            c.read_bytes += data.len() as u64;
        });
        out.push(parse_message(row.get(0)?, row.get(1)?, row.get(2)?, &data));
    }
    Ok(out)
}

fn parse_message(id: String, session_id: String, created_at_ms: i64, data: &str) -> MessageRow {
    let value = serde_json::from_str::<Value>(data).unwrap_or(Value::Null);
    MessageRow {
        id,
        session_id,
        role: value
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or("other")
            .to_string(),
        parent_id: value
            .get("parentID")
            .and_then(Value::as_str)
            .map(str::to_string),
        finish: value
            .get("finish")
            .and_then(Value::as_str)
            .map(str::to_string),
        model: value
            .get("modelID")
            .or_else(|| value.get("model").and_then(|model| model.get("modelID")))
            .and_then(Value::as_str)
            .map(str::to_string),
        tokens: message_tokens(&value),
        created_at_ms,
    }
}

fn opencode_part_to_preview_raw(
    message: &MessageRow,
    part_id: &str,
    created: i64,
    part: Value,
) -> Value {
    let part_type = part.get("type").and_then(Value::as_str).unwrap_or("part");
    let timestamp = timestamp(created.or_else_ms(message.created_at_ms));
    let phase = if message.role == "assistant" {
        match message.finish.as_deref() {
            Some("tool-calls") => Some("commentary"),
            Some(_) if part_type == "text" => Some("final_answer"),
            Some(_) => Some("commentary"),
            None if matches!(part_type, "reasoning" | "tool") => Some("commentary"),
            None => None,
        }
    } else {
        None
    };
    let opencode = json!({
        "session_id": message.session_id,
        "part_id": part_id,
        "message_id": message.id,
        "parent_id": message.parent_id,
        "finish": message.finish,
        "part_type": part_type,
        "phase": phase,
        "part": part
    });
    let content = match part_type {
        "text" => {
            json!({"type":"text","text":part.get("text").and_then(Value::as_str).unwrap_or("")})
        }
        "reasoning" => {
            json!({"type":"thinking","thinking":part.get("text").and_then(Value::as_str).unwrap_or("")})
        }
        "tool" => json!({
            "type":"tool_use",
            "id":part.get("callID").or_else(|| part.get("id")).cloned().unwrap_or(Value::Null),
            "name":part.get("tool").or_else(|| part.get("name")).cloned().unwrap_or(Value::String("tool".into())),
            "input":part.get("state").and_then(|state| state.get("input")).cloned().unwrap_or(Value::Null),
            "state":part.get("state").cloned().unwrap_or(Value::Null)
        }),
        _ => {
            return json!({
                "type": part_type,
                "timestamp": timestamp,
                "opencode": opencode
            })
        }
    };
    json!({
        "type": message.role,
        "timestamp": timestamp,
        "message": {
            "role":message.role,
            "phase":phase,
            "content":[content],
            "model":message.model
        },
        "opencode": opencode
    })
}

pub(crate) fn resolve_locator(value: &str) -> AppResult<(PathBuf, String)> {
    let locator = decode_locator(value)?;
    Ok((PathBuf::from(locator.db), locator.session))
}

trait MillisFallback {
    fn or_else_ms(self, fallback: i64) -> i64;
}

impl MillisFallback for i64 {
    fn or_else_ms(self, fallback: i64) -> i64 {
        if self > 0 {
            self
        } else {
            fallback
        }
    }
}

fn message_tokens(value: &Value) -> i64 {
    let Some(tokens) = value.get("tokens") else {
        return 0;
    };
    tokens
        .get("total")
        .and_then(Value::as_i64)
        .or_else(|| {
            Some(
                tokens.get("input").and_then(Value::as_i64).unwrap_or(0)
                    + tokens.get("output").and_then(Value::as_i64).unwrap_or(0),
            )
        })
        .unwrap_or(0)
        .max(0)
}

pub(crate) fn encode_locator(db: &Path, session_id: &str) -> AppResult<String> {
    let raw = serde_json::to_vec(&SessionLocator {
        db: db.to_string_lossy().into_owned(),
        session: session_id.to_string(),
    })?;
    Ok(format!("{LOCATOR_PREFIX}{}", URL_SAFE_NO_PAD.encode(raw)))
}

fn decode_locator(value: &str) -> AppResult<SessionLocator> {
    let encoded = value
        .strip_prefix(LOCATOR_PREFIX)
        .ok_or_else(|| AppError::Path("OpenCode 会话定位符格式无效".into()))?;
    let raw = URL_SAFE_NO_PAD
        .decode(encoded)
        .map_err(|error| AppError::Path(format!("OpenCode 会话定位符无法解码: {error}")))?;
    let locator: SessionLocator = serde_json::from_slice(&raw)?;
    if locator.session.trim().is_empty() || !Path::new(&locator.db).is_file() {
        return Err(AppError::Path("OpenCode 会话定位符指向无效数据库".into()));
    }
    Ok(locator)
}

fn open_readonly(path: &Path) -> AppResult<Connection> {
    if !path.is_file() {
        return Err(AppError::NotFound(format!(
            "OpenCode 数据库不存在: {}",
            path.to_string_lossy()
        )));
    }
    Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).map_err(Into::into)
}

fn open_writable(path: &Path) -> AppResult<Connection> {
    if !path.is_file() {
        return Err(AppError::NotFound(format!(
            "OpenCode 数据库不存在: {}",
            path.to_string_lossy()
        )));
    }
    Connection::open(path).map_err(Into::into)
}

fn table_exists(connection: &Connection, table: &str) -> AppResult<bool> {
    Ok(connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
        [table],
        |row| row.get::<_, bool>(0),
    )?)
}

fn timestamp(millis: i64) -> Option<String> {
    chrono::DateTime::<Utc>::from_timestamp_millis(millis)
        .map(|value| value.to_rfc3339_opts(SecondsFormat::Millis, true))
}

fn current_millis() -> i64 {
    Utc::now().timestamp_millis()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQUENCE: AtomicU64 = AtomicU64::new(0);

    fn fixture() -> AppResult<PathBuf> {
        let root = std::env::temp_dir().join(format!(
            "cc-sessions-opencode-{}-{}",
            std::process::id(),
            SEQUENCE.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&root)?;
        let connection = Connection::open(database_path(&root))?;
        connection.execute_batch(
            "PRAGMA foreign_keys = ON;
             CREATE TABLE session (id TEXT PRIMARY KEY, project_id TEXT NOT NULL, parent_id TEXT, slug TEXT NOT NULL, directory TEXT NOT NULL, title TEXT NOT NULL, version TEXT NOT NULL, time_created INTEGER NOT NULL, time_updated INTEGER NOT NULL, time_archived INTEGER);
             CREATE TABLE message (id TEXT PRIMARY KEY, session_id TEXT NOT NULL REFERENCES session(id) ON DELETE CASCADE, time_created INTEGER NOT NULL, time_updated INTEGER NOT NULL, data TEXT NOT NULL);
             CREATE TABLE part (id TEXT PRIMARY KEY, message_id TEXT NOT NULL REFERENCES message(id) ON DELETE CASCADE, session_id TEXT NOT NULL REFERENCES session(id) ON DELETE CASCADE, time_created INTEGER NOT NULL, time_updated INTEGER NOT NULL, data TEXT NOT NULL);
             CREATE TABLE event_sequence (aggregate_id TEXT PRIMARY KEY, seq INTEGER NOT NULL);
             CREATE TABLE event (id TEXT PRIMARY KEY, aggregate_id TEXT NOT NULL REFERENCES event_sequence(aggregate_id) ON DELETE CASCADE, seq INTEGER NOT NULL, type TEXT NOT NULL, data TEXT NOT NULL);",
        )?;
        connection.execute(
            "INSERT INTO session VALUES (?1, 'global', NULL, 'slug', 'F:\\project', 'Hello', '1.0', 1000, 4000, NULL)",
            ["ses_test"],
        )?;
        connection.execute(
            "INSERT INTO message VALUES ('msg_user', 'ses_test', 1000, 1000, ?1)",
            [json!({"role":"user"}).to_string()],
        )?;
        connection.execute(
            "INSERT INTO message VALUES ('msg_assistant', 'ses_test', 2000, 2000, ?1)",
            [json!({
                "role":"assistant",
                "parentID":"msg_user",
                "finish":"stop",
                "modelID":"gpt-test",
                "tokens":{"total":12}
            })
            .to_string()],
        )?;
        connection.execute(
            "INSERT INTO part VALUES ('part_user', 'msg_user', 'ses_test', 1000, 1000, ?1)",
            [json!({"type":"text","text":"你好"}).to_string()],
        )?;
        connection.execute(
            "INSERT INTO part VALUES ('part_assistant', 'msg_assistant', 'ses_test', 2000, 2000, ?1)",
            [json!({"type":"text","text":"你好，我是 OpenCode"}).to_string()],
        )?;
        Ok(root)
    }

    #[test]
    fn opencode_sessions_support_preview_and_management() -> AppResult<()> {
        let root = fixture()?;
        let sessions = list_sessions(&root)?;
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].first_user_message, "你好");
        assert_eq!(sessions[0].model.as_deref(), Some("gpt-test"));
        assert_eq!(sessions[0].tokens_used, 12);
        let preview = preview_range(&sessions[0].rollout_path, 0, 10)?;
        assert_eq!(preview.len(), 2);
        assert_eq!(preview[0].role, "user");
        assert_eq!(preview[1].role, "assistant");
        let timeline = preview_user_prompts(&sessions[0].rollout_path)?;
        assert_eq!(timeline.prompts.len(), 1);
        assert_eq!(timeline.prompts[0].text, "你好");
        assert_eq!(
            timeline.prompts[0]
                .response
                .as_ref()
                .map(|item| item.text.as_str()),
            Some("你好，我是 OpenCode")
        );

        rename_session(&root, "ses_test", "Renamed")?;
        set_archived(&root, "ses_test", true)?;
        let renamed = list_sessions(&root)?;
        assert_eq!(renamed[0].title, "Renamed");
        assert!(renamed[0].archived);
        let deleted = delete_session(&root, "ses_test")?;
        assert!(deleted.ok && deleted.rollout_deleted);
        assert!(list_sessions(&root)?.is_empty());
        fs::remove_dir_all(root).ok();
        Ok(())
    }

    #[test]
    fn performance_opencode_preview_reads_only_page_payloads() -> AppResult<()> {
        let root = fixture()?;
        let connection = Connection::open(database_path(&root))?;
        for index in 0..100 {
            connection.execute(
                "INSERT INTO part VALUES (?1, 'msg_assistant', 'ses_test', ?2, ?2, ?3)",
                params![
                    format!("more-{index}"),
                    3000 + index,
                    json!({"type":"text","text":"x".repeat(1000)}).to_string()
                ],
            )?;
        }
        // Invalid native records do not consume a display-event offset.
        connection.execute(
            "INSERT INTO part VALUES ('bad', 'msg_user', 'ses_test', 500, 500, 'broken')",
            [],
        )?;
        let locator = encode_locator(&database_path(&root), "ses_test")?;
        let full = load_preview_events(&connection, "ses_test")?;
        let (page, counters) =
            crate::operation_metrics::measured(|| preview_range(&locator, 80, 3));
        let page = page?;
        assert_eq!(
            serde_json::to_value(&page)?,
            serde_json::to_value(&full[80..83])?
        );
        assert!(preview_range(&locator, 0, 0)?.is_empty());
        drop(connection);
        fs::remove_dir_all(root)?;
        assert!(counters.sql_rows <= 6, "read {} rows", counters.sql_rows);
        assert!(
            counters.read_bytes < 5000,
            "read {} bytes",
            counters.read_bytes
        );
        Ok(())
    }

    #[test]
    fn performance_opencode_list_does_not_transfer_tool_payloads() -> AppResult<()> {
        let root = fixture()?;
        let connection = Connection::open(database_path(&root))?;
        connection.execute(
            "INSERT INTO part VALUES ('large-tool', 'msg_assistant', 'ses_test', 3000, 3000, ?1)",
            [json!({"type":"tool","state":{"output":"x".repeat(1_000_000)}}).to_string()],
        )?;
        let (sessions, counters) = crate::operation_metrics::measured(|| list_sessions(&root));
        let sessions = sessions?;
        assert_eq!(sessions[0].first_user_message, "你好");
        assert_eq!(sessions[0].tokens_used, 12);
        assert!(sessions[0].rollout_bytes > 1_000_000);
        drop(connection);
        fs::remove_dir_all(root)?;
        assert!(
            counters.read_bytes < 10_000,
            "transferred {} bytes",
            counters.read_bytes
        );
        Ok(())
    }

    #[test]
    fn rename_and_archive_preserve_last_activity_time() -> AppResult<()> {
        let root = fixture()?;
        rename_session(&root, "ses_test", "Renamed")?;
        set_archived(&root, "ses_test", true)?;

        let connection = Connection::open(database_path(&root))?;
        let (updated, archived) = connection.query_row(
            "SELECT time_updated, time_archived FROM session WHERE id = 'ses_test'",
            [],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, Option<i64>>(1)?)),
        )?;
        assert_eq!(updated, 4000);
        assert!(archived.is_some());

        fs::remove_dir_all(root).ok();
        Ok(())
    }

    #[test]
    fn preview_preserves_turn_and_process_metadata() -> AppResult<()> {
        let root = fixture()?;
        let connection = Connection::open(database_path(&root))?;
        connection.execute(
            "INSERT INTO message VALUES ('msg_process', 'ses_test', 1500, 1500, ?1)",
            [json!({
                "role":"assistant",
                "parentID":"msg_user",
                "finish":"tool-calls",
                "modelID":"gpt-test"
            })
            .to_string()],
        )?;
        connection.execute(
            "INSERT INTO part VALUES ('part_reasoning', 'msg_process', 'ses_test', 1500, 1500, ?1)",
            [json!({"type":"reasoning","text":"先检查工作区"}).to_string()],
        )?;
        connection.execute(
            "INSERT INTO part VALUES ('part_tool', 'msg_process', 'ses_test', 1600, 1600, ?1)",
            [json!({
                "type":"tool",
                "callID":"call_1",
                "tool":"read",
                "state":{"input":{"path":"README.md"}}
            })
            .to_string()],
        )?;
        drop(connection);

        let locator = list_sessions(&root)?[0].rollout_path.clone();
        let preview = preview_range(&locator, 0, 20)?;
        assert_eq!(preview.len(), 4);
        assert_eq!(preview[1].role, "reasoning");
        assert_eq!(preview[2].role, "tool_call");

        for event in &preview[1..=2] {
            assert_eq!(event.raw["opencode"]["parent_id"], "msg_user");
            assert_eq!(event.raw["opencode"]["finish"], "tool-calls");
            assert_eq!(event.raw["opencode"]["phase"], "commentary");
            assert!(event.raw["opencode"]["part_id"].is_string());
            assert!(event.raw["opencode"]["message_id"].is_string());
        }
        assert_eq!(preview[3].raw["opencode"]["finish"], "stop");
        assert_eq!(preview[3].raw["opencode"]["phase"], "final_answer");
        assert_eq!(preview[3].raw["message"]["phase"], "final_answer");

        fs::remove_dir_all(root).ok();
        Ok(())
    }

    #[test]
    fn deleting_parent_removes_all_descendants_and_aggregate_events() -> AppResult<()> {
        let root = fixture()?;
        let connection = Connection::open(database_path(&root))?;
        connection.execute(
            "INSERT INTO session VALUES ('ses_child', 'global', 'ses_test', 'child', 'F:\\project', 'Child', '1.0', 2000, 3000, NULL)",
            [],
        )?;
        connection.execute(
            "INSERT INTO session VALUES ('ses_grandchild', 'global', 'ses_child', 'grandchild', 'F:\\project', 'Grandchild', '1.0', 2500, 3500, NULL)",
            [],
        )?;
        for (session_id, message_id, part_id) in [
            ("ses_child", "msg_child", "part_child"),
            ("ses_grandchild", "msg_grandchild", "part_grandchild"),
        ] {
            connection.execute(
                "INSERT INTO message VALUES (?1, ?2, 2000, 2000, ?3)",
                params![message_id, session_id, json!({"role":"user"}).to_string()],
            )?;
            connection.execute(
                "INSERT INTO part VALUES (?1, ?2, ?3, 2000, 2000, ?4)",
                params![
                    part_id,
                    message_id,
                    session_id,
                    json!({"type":"text","text":"child"}).to_string()
                ],
            )?;
        }
        for session_id in ["ses_test", "ses_child", "ses_grandchild"] {
            connection.execute("INSERT INTO event_sequence VALUES (?1, 1)", [session_id])?;
            connection.execute(
                "INSERT INTO event VALUES (?1, ?2, 1, 'session.updated', '{}')",
                params![format!("event_{session_id}"), session_id],
            )?;
        }
        drop(connection);

        let deleted = delete_session(&root, "ses_test")?;
        assert_eq!(deleted.threads_rows_deleted, 3);

        let connection = Connection::open(database_path(&root))?;
        for table in ["session", "message", "part", "event", "event_sequence"] {
            let count =
                connection.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                    row.get::<_, u32>(0)
                })?;
            assert_eq!(count, 0, "expected {table} to be empty");
        }

        fs::remove_dir_all(root).ok();
        Ok(())
    }

    #[test]
    fn opencode_split_parts_preserve_order_tool_identity_paging_and_size() -> AppResult<()> {
        let db = Connection::open_in_memory()?;
        db.execute_batch(
            r#"CREATE TABLE session_message (id TEXT PRIMARY KEY,session_id TEXT,type TEXT,seq INTEGER,time_created INTEGER,data TEXT);
               CREATE TABLE session_part (message_id TEXT,session_id TEXT,ordinal INTEGER,type TEXT,data TEXT,PRIMARY KEY(message_id,ordinal));
               INSERT INTO session_message VALUES
                 ('msg_q','ses_1','user',1,1000,'{"text":"Question"}'),
                 ('msg_a','ses_1','assistant',2,2000,'{"model":{"id":"model-v2"},"content":[]}'),
                 ('msg_b','ses_1','assistant',3,3000,'{"content":[{"type":"text","text":"Inline"}]}');
               INSERT INTO session_part VALUES
                 ('msg_a','ses_1',2,'text','{"type":"text","text":"Answer"}'),
                 ('msg_a','ses_1',1,'tool','{"type":"tool","id":"call-a","name":"read","state":{"status":"completed","input":{},"content":[{"type":"text","text":"Result"}]}}'),
                 ('msg_a','ses_1',0,'reasoning','{"type":"reasoning","text":"Thinking"}'),
                 ('msg_a','ses_2',3,'text','{"type":"text","text":"Other"}');"#,
        )?;
        let events = load_preview_events(&db, "ses_1")?;
        assert_eq!(events.len(), 5);
        assert_eq!(events[1].text_summary, "Thinking");
        assert_eq!(events[2].raw["message"]["content"][0]["name"], "read");
        assert_eq!(events[2].raw["message"]["content"][0]["id"], "call-a");
        assert_eq!(events[3].text_summary, "Answer");
        assert_eq!(events[4].text_summary, "Inline");
        let page = load_preview_page(&db, "ses_1", 2, 2)?;
        assert_eq!(page.len(), 2);
        assert_eq!(page[1].raw, events[3].raw);
        let details = load_session_details(&db)?;
        let expected: u64 = db.query_row(
            "SELECT (SELECT sum(octet_length(data)) FROM session_message)+(SELECT sum(octet_length(data)) FROM session_part WHERE session_id='ses_1')",
            [],|r|r.get(0))?;
        assert_eq!(details["ses_1"].bytes, expected);
        assert_eq!(details["ses_1"].model.as_deref(), Some("model-v2"));
        Ok(())
    }

    #[test]
    fn opencode_v2_session_model_does_not_require_messages() {
        assert_eq!(
            parse_session_model_column(r#"{"id":"test-model","providerID":"test"}"#).as_deref(),
            Some("test-model")
        );
    }

    #[test]
    fn reads_v2_session_v2_and_session_message_tables_and_cleans_diff_on_delete() -> AppResult<()> {
        let root = std::env::temp_dir().join(format!(
            "cc-sessions-opencode-v2-{}-{}",
            std::process::id(),
            SEQUENCE.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(root.join("storage").join("session_diff"))?;
        let connection = Connection::open(database_path(&root))?;
        connection.execute_batch(
            "CREATE TABLE session_v2 (
                id TEXT PRIMARY KEY,
                project_id TEXT NOT NULL,
                parent_id TEXT,
                slug TEXT NOT NULL,
                directory TEXT NOT NULL,
                title TEXT NOT NULL,
                model TEXT,
                time_created INTEGER NOT NULL,
                time_updated INTEGER NOT NULL,
                time_archived INTEGER
             );
             CREATE TABLE session_message (
                id TEXT PRIMARY KEY,
                session_id TEXT NOT NULL,
                type TEXT NOT NULL,
                seq INTEGER NOT NULL,
                time_created INTEGER NOT NULL,
                time_updated INTEGER NOT NULL,
                data TEXT NOT NULL,
                UNIQUE(session_id, seq)
             );",
        )?;
        connection.execute(
            "INSERT INTO session_v2 VALUES ('ses_v2', 'global', NULL, 'v2-slug', 'F:\\project\\v2', 'V2 Title', 'claude-sonnet-4-6', 1000, 5000, NULL)",
            [],
        )?;
        connection.execute(
            "INSERT INTO session_message VALUES ('sm_1', 'ses_v2', 'user', 1, 1000, 1000, ?1)",
            [json!({
                "role": "user",
                "parts": [{"type": "text", "text": "v2 首条提问"}]
            })
            .to_string()],
        )?;
        connection.execute(
            "INSERT INTO session_message VALUES ('sm_2', 'ses_v2', 'assistant', 2, 2000, 2000, ?1)",
            [json!({
                "role": "assistant",
                "modelID": "claude-opus-4-6",
                "tokens": {"total": 42},
                "parts": [
                    {"type": "reasoning", "text": "v2 推理过程"},
                    {"type": "text", "text": "v2 正式回答"}
                ]
            })
            .to_string()],
        )?;
        drop(connection);
        let diff_file = root
            .join("storage")
            .join("session_diff")
            .join("ses_v2.json");
        fs::write(&diff_file, "[{\"file\":\"a.rs\"}]")?;

        assert_eq!(validate_data_dir(&root)?, 1);
        let sessions = list_sessions(&root)?;
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].id, "ses_v2");
        assert_eq!(sessions[0].first_user_message, "v2 首条提问");
        assert_eq!(sessions[0].model.as_deref(), Some("claude-opus-4-6"));
        assert_eq!(sessions[0].tokens_used, 42);

        let meta = preview_meta(&sessions[0].rollout_path)?;
        assert_eq!(meta.id.as_deref(), Some("ses_v2"));
        assert_eq!(meta.cli_version.as_deref(), Some("v2"));

        let events = preview_range(&sessions[0].rollout_path, 0, 10)?;
        let roles = events.iter().map(|e| e.role.as_str()).collect::<Vec<_>>();
        assert_eq!(roles, vec!["user", "reasoning", "assistant"]);
        assert_eq!(events[0].text_summary, "v2 首条提问");
        assert_eq!(events[1].text_summary, "v2 推理过程");
        assert_eq!(events[2].text_summary, "v2 正式回答");

        let page = preview_range(&sessions[0].rollout_path, 1, 1)?;
        assert_eq!(page.len(), 1);
        assert_eq!(page[0].role, "reasoning");

        rename_session(&root, "ses_v2", "V2 Renamed")?;
        set_archived(&root, "ses_v2", true)?;
        let updated = list_sessions(&root)?;
        assert_eq!(updated[0].title, "V2 Renamed");
        assert!(updated[0].archived);

        let deleted = delete_session(&root, "ses_v2")?;
        assert!(deleted.ok && deleted.rollout_deleted);
        assert_eq!(deleted.threads_rows_deleted, 1);
        assert_eq!(deleted.logs_rows_deleted, 2);
        assert!(
            !diff_file.exists(),
            "删除会话时应同步清理 session_diff 文件"
        );
        assert!(list_sessions(&root)?.is_empty());

        fs::remove_dir_all(root).ok();
        Ok(())
    }
}
