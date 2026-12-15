//! Antigravity（`agy` CLI 与 Antigravity 桌面端）会话的只读接入。
//!
//! Antigravity 在本机有两套对称的存储根目录，本模块统一成一个 `antigravity` provider：
//! - **Antigravity CLI (`agy`)**：`~/.gemini/antigravity-cli`
//! - **Antigravity 2.0 App**：`~/.gemini/antigravity`
//!
//! 每个存储目录内部布局一致：
//! - `conversation_summaries.db`：会话摘要索引（标题、概述、步数、更新时间、`workspace_uris`、父子关系）
//! - `brain/<uuid>/.system_generated/logs/transcript_full.jsonl`（旧格式回退 `transcript.jsonl`）：明文 JSONL 对话日志
//! - `annotations/<uuid>.pbtxt`：文本格式 protobuf 注解（自定义标题、`archived` 状态）
//! - `cache/last_conversations.json` / `conversations/<uuid>.db`：工作区路径兜底来源
//!
//! 权威对话状态存在 `conversations/<uuid>.db` 的私有 protobuf `step_payload` 中，
//! `transcript_full.jsonl` 是单向镜像，因此本模块只提供只读查看、搜索与导出。

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, UNIX_EPOCH};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use chrono::{DateTime, NaiveDateTime, SecondsFormat, Utc};
use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::error::{AppError, AppResult};
use crate::models::{PreviewEvent, SessionMetaBrief, SessionSummary, UserPromptList};
use crate::paths;

pub(crate) const PROVIDER: &str = "antigravity";
const LOCATOR_PREFIX: &str = "antigravity:";
const TITLE_MAX_CHARS: usize = 120;
const TRANSCRIPT_CACHE_CAPACITY: usize = 4096;
const PREVIEW_INDEX_CACHE_CAPACITY: usize = 16;
const PREVIEW_CHECKPOINT_STRIDE: usize = 200;
const LINE_BUFFER_SHRINK_THRESHOLD: usize = 512 * 1024;
const LINE_BUFFER_BASE_CAPACITY: usize = 64 * 1024;
const TOKEN_SCAN_BUDGET: Duration = Duration::from_millis(300);
const HEAD_SCAN_MAX_LINES: usize = 32;
const SQLITE_BUSY_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct SessionLocator {
    /// `"cli"` = 主目录（`~/.gemini/antigravity-cli` 或用户自定义目录）；
    /// `"app"` = 伴随桌面端目录（`~/.gemini/antigravity`）。
    pub store: String,
    pub root: String,
    pub transcript: String,
    pub session: String,
}

#[derive(Debug, Clone, Default)]
struct SummaryRecord {
    conversation_id: String,
    title: String,
    preview: String,
    step_count: i64,
    last_modified_ms: i64,
    last_user_input_ms: i64,
    cwd: String,
    parent_conversation_id: String,
    agent_name: String,
    source: String,
    app_data_dir: String,
}

#[derive(Debug, Clone, Default)]
struct AnnotationInfo {
    title: Option<String>,
    archived: bool,
}

#[derive(Debug, Clone, Default)]
struct TranscriptMeta {
    created_at_ms: i64,
    last_event_ms: i64,
    first_user_message: String,
    first_system_message: String,
    model: Option<String>,
    tokens_used: i64,
    complete: bool,
}

#[derive(Debug, Clone)]
struct PreviewCheckpoint {
    byte_offset: u64,
    line_idx: usize,
    event_idx: usize,
    pending_tools: VecDeque<(String, String)>,
}

type TranscriptStamp = (u64, i64);

fn app_dir_override() -> &'static Mutex<Option<PathBuf>> {
    static OVERRIDE: OnceLock<Mutex<Option<PathBuf>>> = OnceLock::new();
    OVERRIDE.get_or_init(|| Mutex::new(None))
}

/// 同步设置页或 CLI 指定的 Antigravity 桌面端目录覆盖；传入空串或 `None` 恢复自动检测。
pub fn set_app_dir_override(custom: Option<&Path>) {
    let normalized = custom
        .map(|path| path.to_string_lossy().trim().to_string())
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    let mut slot = app_dir_override()
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    *slot = normalized;
}

pub fn current_app_dir_override() -> Option<String> {
    app_dir_override()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .as_ref()
        .map(|path| path.to_string_lossy().into_owned())
}

/// 解析 Antigravity 桌面端数据目录：显式值 > 运行时覆盖 > 默认 `~/.gemini/antigravity`。
pub fn resolve_app_dir(custom: &str) -> PathBuf {
    let trimmed = custom.trim();
    if !trimmed.is_empty() {
        return PathBuf::from(trimmed);
    }
    if let Some(configured) = app_dir_override()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clone()
    {
        return configured;
    }
    paths::default_antigravity_app_dir()
}

fn transcript_cache() -> &'static Mutex<HashMap<PathBuf, (TranscriptStamp, TranscriptMeta)>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, (TranscriptStamp, TranscriptMeta)>>> =
        OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn preview_index_cache(
) -> &'static Mutex<HashMap<PathBuf, (TranscriptStamp, Vec<PreviewCheckpoint>)>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, (TranscriptStamp, Vec<PreviewCheckpoint>)>>> =
        OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn has_store_data(root: &Path) -> bool {
    root.is_dir()
        && (root.join("conversation_summaries.db").is_file() || root.join("brain").is_dir())
}

/// 仅校验单个 Antigravity 数据目录本身（不合并 CLI/桌面端另一目录，也不扫描 transcript 正文）。
///
/// 返回 `(valid, has_state_db, sessions_count)`。
pub fn validate_single_dir(root: &Path) -> AppResult<(bool, bool, u32)> {
    if root.as_os_str().is_empty() || !root.is_dir() {
        return Ok((false, false, 0));
    }
    let db_path = root.join("conversation_summaries.db");
    let has_state_db = db_path.is_file();
    let has_brain = root.join("brain").is_dir();
    if !has_state_db && !has_brain {
        return Ok((false, false, 0));
    }
    let brain_count = list_store_transcript_ids(root).len() as u32;
    let db_readable = if has_state_db {
        count_summaries_db_rows(&db_path).is_some()
    } else {
        false
    };
    let valid = db_readable || has_brain;
    Ok((valid, db_readable, brain_count))
}

fn count_summaries_db_rows(db_path: &Path) -> Option<u32> {
    let connection = open_readonly(db_path).ok()?;
    if !table_exists(&connection, "conversation_summaries") {
        return None;
    }
    let count: i64 = connection
        .query_row("SELECT COUNT(*) FROM conversation_summaries", [], |row| {
            row.get(0)
        })
        .ok()?;
    Some(count.max(0) as u32)
}

fn list_store_transcript_ids(root: &Path) -> HashSet<String> {
    let mut ids = HashSet::new();
    let brain_dir = root.join("brain");
    let Ok(entries) = fs::read_dir(&brain_dir) else {
        return ids;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(id) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if id == "tempmediaStorage" || !is_safe_id(&id) {
            continue;
        }
        if resolve_transcript_path(root, &id).is_some() {
            ids.insert(id);
        }
    }
    ids
}

pub fn validate_data_dir(cli_dir: &Path, app_dir: &Path) -> AppResult<u32> {
    let mut ids = HashSet::new();
    if has_store_data(cli_dir) {
        ids.extend(list_store_transcript_ids(cli_dir));
    }
    if !same_dir(cli_dir, app_dir) && has_store_data(app_dir) {
        ids.extend(list_store_transcript_ids(app_dir));
    }
    Ok(ids.len() as u32)
}

pub fn list_sessions(cli_dir: &Path, app_dir: &Path) -> AppResult<Vec<SessionSummary>> {
    list_sessions_with_budget(cli_dir, app_dir, Some(Instant::now() + TOKEN_SCAN_BUDGET))
}

pub fn list_sessions_for_stats(cli_dir: &Path, app_dir: &Path) -> AppResult<Vec<SessionSummary>> {
    list_sessions_with_budget(cli_dir, app_dir, None)
}

fn list_sessions_with_budget(
    cli_dir: &Path,
    app_dir: &Path,
    deadline: Option<Instant>,
) -> AppResult<Vec<SessionSummary>> {
    if !has_store_data(cli_dir) && !has_store_data(app_dir) {
        return Err(AppError::NotFound(format!(
            "未找到 Antigravity 会话数据：{} 与 {} 都不存在",
            cli_dir.to_string_lossy(),
            app_dir.to_string_lossy()
        )));
    }
    let mut out = collect_sessions(cli_dir, app_dir, deadline)?;
    out.sort_by(SessionSummary::compare_activity_desc);
    Ok(out)
}

fn collect_sessions(
    cli_dir: &Path,
    app_dir: &Path,
    deadline: Option<Instant>,
) -> AppResult<Vec<SessionSummary>> {
    let mut by_id: HashMap<String, SessionSummary> = HashMap::new();

    if has_store_data(cli_dir) {
        for session in scan_store(cli_dir, "cli", deadline)? {
            by_id.insert(session.id.clone(), session);
        }
    }
    if !same_dir(cli_dir, app_dir) && has_store_data(app_dir) {
        for session in scan_store(app_dir, "app", deadline)? {
            match by_id.get(&session.id) {
                Some(existing)
                    if existing.last_activity_at_ms() >= session.last_activity_at_ms() => {}
                _ => {
                    by_id.insert(session.id.clone(), session);
                }
            }
        }
    }
    Ok(by_id.into_values().collect())
}

fn same_dir(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    if let Ok(true) = same_file::is_same_file(a, b) {
        return true;
    }
    let norm = |path: &Path| -> String {
        let cleaned = paths::strip_verbatim(&path.to_string_lossy());
        let trimmed = cleaned.trim_end_matches(['/', '\\']);
        #[cfg(windows)]
        {
            trimmed.replace('/', "\\").to_ascii_lowercase()
        }
        #[cfg(not(windows))]
        {
            trimmed.to_string()
        }
    };
    norm(a) == norm(b)
}

// 路径直传可能指向未配置的目录，不能用其他目录里同 ID 的会话判断归属。
pub(crate) fn summary_for_locator(locator: &SessionLocator) -> AppResult<Option<SessionSummary>> {
    let root = Path::new(&locator.root);
    let sessions = scan_store(
        root,
        &locator.store,
        Some(Instant::now() + TOKEN_SCAN_BUDGET),
    )?;
    Ok(sessions
        .into_iter()
        .find(|session| session.id == locator.session))
}

fn scan_store(
    root: &Path,
    store: &str,
    deadline: Option<Instant>,
) -> AppResult<Vec<SessionSummary>> {
    let mut records = load_summaries_db(root);
    let mut seen_ids: HashSet<String> = records
        .iter()
        .map(|record| record.conversation_id.clone())
        .collect();

    // 若会话尚未同步进 conversation_summaries.db（或早期目录无索引库），直接扫 brain/* 补全。
    let brain_dir = root.join("brain");
    if let Ok(entries) = fs::read_dir(&brain_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let Some(id) = entry.file_name().to_str().map(str::to_string) else {
                continue;
            };
            if id == "tempmediaStorage" || !is_safe_id(&id) || seen_ids.contains(&id) {
                continue;
            }
            if resolve_transcript_path(root, &id).is_some() {
                seen_ids.insert(id.clone());
                records.push(SummaryRecord {
                    conversation_id: id,
                    ..SummaryRecord::default()
                });
            }
        }
    }

    // 按已知记录时间倒序扫描，确保有限预算下最近会话优先拿到完整 token 与模型信息。
    records.sort_by(|left, right| {
        let right_ts = right.last_modified_ms.max(right.last_user_input_ms);
        let left_ts = left.last_modified_ms.max(left.last_user_input_ms);
        right_ts.cmp(&left_ts)
    });

    let last_conv_cwds = load_last_conversations_cwds(root);
    let mut out = Vec::new();
    for mut record in records {
        let Some(transcript) = resolve_transcript_path(root, &record.conversation_id) else {
            // 早期 .pb 会话没有明文 JSONL 日志，列表跳过避免预览报错。
            continue;
        };
        let Ok(file_meta) = fs::metadata(&transcript) else {
            continue;
        };
        let rollout_bytes = file_meta.len();
        let file_mtime_ms = modified_millis(&file_meta);
        if record.cwd.is_empty() {
            if let Some(cwd) = last_conv_cwds.get(&record.conversation_id) {
                record.cwd = cwd.clone();
            } else if let Some(cwd) = read_conversation_db_cwd(root, &record.conversation_id) {
                record.cwd = cwd;
            }
        }

        let annotation = read_annotation(root, &record.conversation_id);
        let meta_transcript = resolve_meta_transcript_path(&transcript);
        let (meta_bytes, meta_mtime_ms) = if meta_transcript == transcript {
            (rollout_bytes, file_mtime_ms)
        } else if let Ok(meta) = fs::metadata(&meta_transcript) {
            (meta.len(), modified_millis(&meta))
        } else {
            (rollout_bytes, file_mtime_ms)
        };
        let tmeta = read_transcript_meta(&meta_transcript, meta_bytes, meta_mtime_ms, deadline);

        let recorded_ms = [
            record.last_modified_ms,
            record.last_user_input_ms,
            tmeta.last_event_ms,
        ]
        .into_iter()
        .filter(|ts| *ts > 0)
        .max()
        .unwrap_or(0);
        let updated_ms = if recorded_ms > 0 {
            recorded_ms
        } else {
            file_mtime_ms
        };
        let created_ms = if tmeta.created_at_ms > 0 {
            tmeta.created_at_ms
        } else {
            updated_ms
        };
        let updated_ms = updated_ms.max(created_ms);

        let first_user_message = if !tmeta.first_user_message.trim().is_empty() {
            tmeta.first_user_message
        } else {
            record.preview.clone()
        };
        let parent_id = record.parent_conversation_id.trim();
        let is_subagent = !parent_id.is_empty();
        let resolved_store = resolve_session_store(store, &record);
        let title = pick_non_empty(&[
            record.title.as_str(),
            annotation.title.as_deref().unwrap_or(""),
            record.preview.as_str(),
        ])
        .map(|value| truncate_title(&value))
        .or_else(|| {
            let trimmed = first_user_message.trim();
            (!trimmed.is_empty()).then(|| truncate_title(trimmed))
        })
        .or_else(|| subagent_fallback_title(&record.agent_name, &tmeta.first_system_message))
        .unwrap_or_else(|| record.conversation_id.clone());

        let cwd = paths::strip_verbatim(&record.cwd);
        let cwd_display = paths::basename_display(&cwd);
        let (source, agent_nickname) = if is_subagent {
            let nickname = (!record.agent_name.trim().is_empty())
                .then(|| record.agent_name.trim().to_string());
            (Some(format!("parent:{parent_id}")), nickname)
        } else {
            (Some(resolved_store.to_string()), None)
        };
        let resume_command = if !is_subagent && resolved_store == "cli" {
            crate::fs_ops::session_resume_command(PROVIDER, &record.conversation_id)
        } else {
            String::new()
        };

        out.push(SessionSummary {
            provider: PROVIDER.into(),
            id: record.conversation_id.clone(),
            rollout_path: encode_locator(&SessionLocator {
                store: resolved_store.to_string(),
                root: root.to_string_lossy().into_owned(),
                transcript: transcript.to_string_lossy().into_owned(),
                session: record.conversation_id,
            })?,
            cwd,
            cwd_display,
            title,
            first_user_message,
            model: tmeta.model,
            reasoning_effort: None,
            source,
            agent_nickname,
            agent_role: None,
            conversion_origin: None,
            tokens_used: tmeta.tokens_used,
            created_at: created_ms / 1000,
            updated_at: updated_ms / 1000,
            activity_at_ms: (updated_ms > 0).then_some(updated_ms),
            archived: annotation.archived,
            git_branch: None,
            rollout_bytes,
            logs_count: record.step_count.max(0),
            has_backup: false,
            resume_command,
        });
    }
    Ok(out)
}

fn load_summaries_db(root: &Path) -> Vec<SummaryRecord> {
    let db = root.join("conversation_summaries.db");
    let Ok(connection) = open_readonly(&db) else {
        return Vec::new();
    };
    if !table_exists(&connection, "conversation_summaries") {
        return Vec::new();
    }
    let columns = table_columns(&connection, "conversation_summaries");
    if !columns.contains("conversation_id") {
        return Vec::new();
    }

    let parents = load_parent_map(&connection);
    let col_text = |name: &str| -> String {
        if columns.contains(name) {
            format!("COALESCE(CAST({name} AS TEXT), '')")
        } else {
            "''".to_string()
        }
    };
    let col_int = |name: &str| -> String {
        if columns.contains(name) {
            format!("COALESCE({name}, 0)")
        } else {
            "0".to_string()
        }
    };
    let sql = format!(
        "SELECT conversation_id, {}, {}, {}, {}, {}, {}, {}, {}, {}, {} FROM conversation_summaries",
        col_text("title"),
        col_text("preview"),
        col_int("step_count"),
        col_text("last_modified_time"),
        col_text("last_user_input_time"),
        col_text("workspace_uris"),
        col_text("parent_conversation_id"),
        col_text("agent_name"),
        col_text("source"),
        col_text("app_data_dir"),
    );

    let Ok(mut stmt) = connection.prepare(&sql) else {
        return Vec::new();
    };
    let Ok(rows) = stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, i64>(3)?,
            row.get::<_, String>(4)?,
            row.get::<_, String>(5)?,
            row.get::<_, String>(6)?,
            row.get::<_, String>(7)?,
            row.get::<_, String>(8)?,
            row.get::<_, String>(9)?,
            row.get::<_, String>(10)?,
        ))
    }) else {
        return Vec::new();
    };

    let mut out = Vec::new();
    for row in rows.flatten() {
        let (
            conversation_id,
            title,
            preview,
            step_count,
            last_modified_raw,
            last_user_input_raw,
            workspace_uris,
            mut parent_conversation_id,
            agent_name,
            source,
            app_data_dir,
        ) = row;
        if !is_safe_id(&conversation_id) {
            continue;
        }
        if parent_conversation_id.trim().is_empty() {
            if let Some(parent) = parents.get(&conversation_id) {
                parent_conversation_id = parent.clone();
            }
        }
        out.push(SummaryRecord {
            conversation_id,
            title: title.trim().to_string(),
            preview: preview.trim().to_string(),
            step_count,
            last_modified_ms: parse_timestamp_ms(&last_modified_raw).unwrap_or(0),
            last_user_input_ms: parse_timestamp_ms(&last_user_input_raw).unwrap_or(0),
            cwd: parse_workspace_uris(&workspace_uris).unwrap_or_default(),
            parent_conversation_id: parent_conversation_id.trim().to_string(),
            agent_name: agent_name.trim().to_string(),
            source: source.trim().to_string(),
            app_data_dir: app_data_dir.trim().to_string(),
        });
    }
    out
}

fn resolve_session_store(default_store: &str, record: &SummaryRecord) -> &'static str {
    let src = record.source.trim().to_ascii_uppercase();
    let dir = record.app_data_dir.trim().to_ascii_lowercase();
    if src.contains("CLI")
        || dir == "antigravity-cli"
        || dir.ends_with("/antigravity-cli")
        || dir.ends_with("\\antigravity-cli")
    {
        "cli"
    } else if dir == "antigravity"
        || dir.ends_with("/antigravity")
        || dir.ends_with("\\antigravity")
    {
        "app"
    } else if default_store == "cli" {
        "cli"
    } else {
        "app"
    }
}

fn subagent_fallback_title(agent_name: &str, first_system_message: &str) -> Option<String> {
    let name = agent_name.trim();
    let brief = extract_system_message_brief(first_system_message);
    match (name.is_empty(), brief.is_empty()) {
        (false, false) => Some(truncate_title(&format!("{name}: {brief}"))),
        (false, true) => Some(truncate_title(name)),
        (true, false) => Some(truncate_title(&brief)),
        (true, true) => None,
    }
}

fn is_xml_wrapper_line(trimmed: &str) -> bool {
    trimmed.starts_with('<') && trimmed.ends_with('>') && !trimmed.contains(' ')
}

fn is_horizontal_rule_line(trimmed: &str) -> bool {
    !trimmed.is_empty()
        && trimmed
            .chars()
            .all(|ch| matches!(ch, '-' | '=' | '*' | '_'))
}

fn strip_system_message_tags(text: &str) -> &str {
    let mut s = text.trim();
    loop {
        let next = s
            .strip_prefix("<SYSTEM_MESSAGE>")
            .or_else(|| s.strip_prefix("</SYSTEM_MESSAGE>"))
            .or_else(|| s.strip_prefix("<system_message>"))
            .or_else(|| s.strip_prefix("</system_message>"))
            .map(str::trim_start)
            .unwrap_or(s);
        let next = next
            .strip_suffix("</SYSTEM_MESSAGE>")
            .or_else(|| next.strip_suffix("<SYSTEM_MESSAGE>"))
            .or_else(|| next.strip_suffix("</system_message>"))
            .or_else(|| next.strip_suffix("<system_message>"))
            .map(str::trim_end)
            .unwrap_or(next);
        if next.len() == s.len() {
            return next;
        }
        s = next;
    }
}

fn strip_leading_mention(text: &str) -> &str {
    let Some(rest) = text.strip_prefix('@') else {
        return text;
    };
    let Some((handle, after)) = rest.split_once(char::is_whitespace) else {
        return text;
    };
    let after = after.trim_start();
    if !handle.is_empty() && !after.is_empty() {
        after
    } else {
        text
    }
}

/// 从 `SYSTEM_MESSAGE` 原文中剥离系统样板声明、XML 标签、`[Message] ... content=` 信封
/// 以及纯 `[swarm]`/`[board]`/`[monitor]` 唤醒前缀，返回第一条有意义的任务摘要行。
fn extract_system_message_brief(raw: &str) -> String {
    let mut candidates: Vec<&str> = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || is_xml_wrapper_line(trimmed) || is_horizontal_rule_line(trimmed) {
            continue;
        }
        let lower = trimmed.to_ascii_lowercase();
        if lower.starts_with("the following is a <system_message>")
            || lower.starts_with("the following is a system_message")
        {
            continue;
        }
        let stripped = strip_system_message_tags(trimmed);
        if stripped.is_empty() {
            continue;
        }
        if stripped.starts_with("[Message]") {
            if let Some((_, after)) = stripped.split_once(" content=") {
                let body = strip_system_message_tags(after.trim());
                if !body.is_empty() {
                    candidates.push(body);
                }
                continue;
            }
        }
        candidates.push(stripped);
    }

    for candidate in candidates {
        let trimmed = candidate.trim();
        if trimmed.is_empty() {
            continue;
        }
        let lower = trimmed.to_ascii_lowercase();
        if lower.starts_with("[swarm]")
            || lower.starts_with("[board]")
            || lower.starts_with("[monitor]")
        {
            continue;
        }
        let trimmed = if lower.starts_with("you have just started. your assignment") {
            match trimmed.split_once(':') {
                Some((_, rest)) => rest.trim(),
                None => continue,
            }
        } else {
            trimmed
        };
        if trimmed.is_empty() {
            continue;
        }
        let cleaned = trimmed
            .trim_start_matches(|ch: char| matches!(ch, '#' | '-' | '*' | '>' | ' '))
            .trim();
        let cleaned = strip_leading_mention(cleaned).trim();
        if !cleaned.is_empty() {
            return cleaned.to_string();
        }
    }
    String::new()
}

fn load_parent_map(connection: &Connection) -> HashMap<String, String> {
    let mut out = HashMap::new();
    if !table_exists(connection, "conversation_parents") {
        return out;
    }
    let Ok(mut stmt) =
        connection.prepare("SELECT conversation_id, parent_id FROM conversation_parents")
    else {
        return out;
    };
    let Ok(rows) = stmt.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    }) else {
        return out;
    };
    for (id, parent) in rows.flatten() {
        if !id.trim().is_empty() && !parent.trim().is_empty() {
            out.insert(id, parent);
        }
    }
    out
}

fn load_last_conversations_cwds(root: &Path) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let path = root.join("cache").join("last_conversations.json");
    let Ok(raw) = fs::read_to_string(path) else {
        return out;
    };
    let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&raw) else {
        return out;
    };
    for (cwd, conv_id) in map {
        if let Some(id) = conv_id.as_str().map(str::trim).filter(|s| !s.is_empty()) {
            out.insert(id.to_string(), paths::strip_verbatim(cwd.trim()));
        }
    }
    out
}

fn read_conversation_db_cwd(root: &Path, id: &str) -> Option<String> {
    if !is_safe_id(id) {
        return None;
    }
    let db = root.join("conversations").join(format!("{id}.db"));
    let connection = open_readonly(&db).ok()?;
    if !table_exists(&connection, "trajectory_metadata_blob") {
        return None;
    }
    let blob: Vec<u8> = connection
        .query_row(
            "SELECT data FROM trajectory_metadata_blob WHERE id = 'main'",
            [],
            |row| row.get(0),
        )
        .optional()
        .ok()??;
    let marker = b"file:///";
    let start = blob
        .windows(marker.len())
        .position(|window| window == marker)?;
    let end = blob[start..]
        .iter()
        .position(|&byte| {
            byte < 0x20 || matches!(byte, b'"' | b'\'' | b'<' | b'>' | b'\0' | b' ' | b'\t')
        })
        .map(|offset| start + offset)
        .unwrap_or(blob.len());
    let uri = std::str::from_utf8(&blob[start..end]).ok()?;
    file_uri_to_local_path(uri)
}

fn resolve_transcript_path(root: &Path, id: &str) -> Option<PathBuf> {
    if !is_safe_id(id) {
        return None;
    }
    let logs = root
        .join("brain")
        .join(id)
        .join(".system_generated")
        .join("logs");
    let full = logs.join("transcript_full.jsonl");
    if full.is_file() {
        return Some(full);
    }
    let compact = logs.join("transcript.jsonl");
    compact.is_file().then_some(compact)
}

/// 元信息与 token 扫描优先使用同目录紧凑 `transcript.jsonl`（大小通常不到 `transcript_full.jsonl` 的一半），
/// 缺失或为空时回退原路径。
fn resolve_meta_transcript_path(transcript: &Path) -> PathBuf {
    if transcript.file_name().and_then(|n| n.to_str()) == Some("transcript_full.jsonl") {
        if let Some(parent) = transcript.parent() {
            let compact = parent.join("transcript.jsonl");
            if let Ok(meta) = fs::metadata(&compact) {
                if meta.is_file() && meta.len() > 0 {
                    return compact;
                }
            }
        }
    }
    transcript.to_path_buf()
}

fn is_safe_id(id: &str) -> bool {
    let trimmed = id.trim();
    !trimmed.is_empty()
        && trimmed == id
        && !trimmed.contains('/')
        && !trimmed.contains('\\')
        && !trimmed.contains(':')
        && trimmed != "."
        && trimmed != ".."
        && !trimmed.chars().any(char::is_control)
}

fn read_transcript_meta(
    path: &Path,
    bytes: u64,
    mtime_ms: i64,
    deadline: Option<Instant>,
) -> TranscriptMeta {
    let stamp = (bytes, mtime_ms);
    let budget_exhausted = deadline.is_some_and(|limit| Instant::now() >= limit);
    {
        let cache = transcript_cache()
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some((cached_stamp, meta)) = cache.get(path) {
            if *cached_stamp == stamp && (meta.complete || budget_exhausted) {
                return meta.clone();
            }
        }
    }

    let scan_full = !budget_exhausted;
    let meta = scan_transcript_file(path, scan_full).unwrap_or_default();

    let mut cache = transcript_cache()
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if cache.len() >= TRANSCRIPT_CACHE_CAPACITY {
        cache.clear();
    }
    cache.insert(path.to_path_buf(), (stamp, meta.clone()));
    meta
}

pub(crate) fn scan_header_prefix(trimmed: &str) -> &str {
    let limit = trimmed
        .find("\"content\"")
        .into_iter()
        .chain(trimmed.find("\"thinking\""))
        .chain(trimmed.find("\"tool_calls\""))
        .min()
        .unwrap_or(trimmed.len())
        .min(512);
    let mut end = limit;
    while end > 0 && !trimmed.is_char_boundary(end) {
        end -= 1;
    }
    &trimmed[..end]
}

pub(crate) fn is_fast_skippable_generic_line(header: &str) -> bool {
    header.contains("\"type\":\"GENERIC\"") || header.contains("\"type\": \"GENERIC\"")
}

fn shrink_line_buffer_if_oversized(line: &mut String) {
    if line.capacity() > LINE_BUFFER_SHRINK_THRESHOLD {
        *line = String::with_capacity(LINE_BUFFER_BASE_CAPACITY);
    }
}

fn extract_prefix_created_at_ms(header: &str) -> Option<i64> {
    let key = header
        .find("\"created_at\":\"")
        .map(|pos| pos + "\"created_at\":\"".len())
        .or_else(|| {
            header
                .find("\"created_at\": \"")
                .map(|pos| pos + "\"created_at\": \"".len())
        })?;
    let rest = &header[key..];
    let end = rest.find('"')?;
    parse_timestamp_ms(&rest[..end])
}

fn scan_transcript_file(path: &Path, full: bool) -> AppResult<TranscriptMeta> {
    let file = File::open(path)?;
    let mut reader = BufReader::new(file);
    let mut meta = TranscriptMeta {
        complete: full,
        ..TranscriptMeta::default()
    };
    let mut line = String::with_capacity(LINE_BUFFER_BASE_CAPACITY.min(8192));
    let mut line_no = 0usize;

    loop {
        line.clear();
        let read_bytes = reader.read_line(&mut line)?;
        if read_bytes == 0 {
            break;
        }
        line_no += 1;
        let trimmed = line.trim();
        if !trimmed.is_empty() {
            let header = scan_header_prefix(trimmed);
            if is_fast_skippable_generic_line(header) {
                if let Some(ts) = extract_prefix_created_at_ms(header) {
                    if meta.created_at_ms == 0 {
                        meta.created_at_ms = ts;
                    }
                    meta.last_event_ms = ts;
                }
            } else if let Ok(obj) = serde_json::from_str::<Value>(trimmed) {
                if let Some(ts) = obj
                    .get("created_at")
                    .and_then(Value::as_str)
                    .and_then(parse_timestamp_ms)
                {
                    if meta.created_at_ms == 0 {
                        meta.created_at_ms = ts;
                    }
                    meta.last_event_ms = ts;
                }
                match obj.get("type").and_then(Value::as_str).unwrap_or("") {
                    "USER_INPUT" if meta.first_user_message.is_empty() => {
                        if let Some(content) = obj.get("content").and_then(Value::as_str) {
                            let cleaned = unwrap_user_request(content);
                            if !cleaned.is_empty() {
                                meta.first_user_message = cleaned;
                            }
                        }
                    }
                    "SYSTEM_MESSAGE" if meta.first_system_message.is_empty() => {
                        if let Some(content) = obj.get("content").and_then(Value::as_str) {
                            let brief = extract_system_message_brief(content);
                            if !brief.is_empty() {
                                meta.first_system_message = brief.chars().take(512).collect();
                            }
                        }
                    }
                    "PLANNER_RESPONSE" => {
                        if let Some(model) = obj
                            .get("model")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|m| !m.is_empty())
                        {
                            meta.model = Some(model.to_string());
                        }
                        if full {
                            meta.tokens_used += step_tokens(&obj);
                        }
                    }
                    "CHECKPOINT" if full => {
                        meta.tokens_used += step_tokens(&obj);
                    }
                    _ => {}
                }
            }
        }
        shrink_line_buffer_if_oversized(&mut line);

        // 头扫模式严格限制在 HEAD_SCAN_MAX_LINES 行内无条件退出，防止无 USER_INPUT 的子会话退化为全文件扫描。
        if !full && line_no >= HEAD_SCAN_MAX_LINES {
            break;
        }
    }
    Ok(meta)
}

fn step_tokens(obj: &Value) -> i64 {
    let input = obj
        .get("input_tokens")
        .and_then(Value::as_i64)
        .unwrap_or(0)
        .max(0);
    let cache = obj
        .get("cache_read_tokens")
        .and_then(Value::as_i64)
        .unwrap_or(0)
        .max(0);
    let output = obj
        .get("output_tokens")
        .and_then(Value::as_i64)
        .unwrap_or(0)
        .max(0);
    input.saturating_add(cache).saturating_add(output)
}

fn read_annotation(root: &Path, id: &str) -> AnnotationInfo {
    if !is_safe_id(id) {
        return AnnotationInfo::default();
    }
    let path = root.join("annotations").join(format!("{id}.pbtxt"));
    let Ok(content) = fs::read_to_string(path) else {
        return AnnotationInfo::default();
    };
    parse_pbtxt_annotation(&content)
}

/// 解析 `annotations/<id>.pbtxt` 中的顶层 `title` 与 `archived` 字段。
fn parse_pbtxt_annotation(content: &str) -> AnnotationInfo {
    let mut info = AnnotationInfo::default();
    let bytes = content.as_bytes();
    let mut i = 0usize;
    let mut depth = 0usize;

    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if b == b'#' {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b == b'{' {
            depth += 1;
            i += 1;
            continue;
        }
        if b == b'}' {
            depth = depth.saturating_sub(1);
            i += 1;
            continue;
        }
        if b == b'"' || b == b'\'' {
            let _ = parse_pbtxt_string(bytes, &mut i);
            continue;
        }
        if is_ident_start(b) {
            let start = i;
            while i < bytes.len() && is_ident_char(bytes[i]) {
                i += 1;
            }
            let key = &content[start..i];
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i < bytes.len() && bytes[i] == b':' {
                i += 1;
                while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                    i += 1;
                }
                if depth == 0 && key == "archived" {
                    let val_start = i;
                    while i < bytes.len() && is_ident_char(bytes[i]) {
                        i += 1;
                    }
                    let val = &content[val_start..i];
                    info.archived = val == "true" || val == "1";
                } else if depth == 0
                    && key == "title"
                    && i < bytes.len()
                    && (bytes[i] == b'"' || bytes[i] == b'\'')
                {
                    let mut combined = String::new();
                    while i < bytes.len() && (bytes[i] == b'"' || bytes[i] == b'\'') {
                        combined.push_str(&parse_pbtxt_string(bytes, &mut i));
                        let mut peek = i;
                        while peek < bytes.len() && bytes[peek].is_ascii_whitespace() {
                            peek += 1;
                        }
                        if peek < bytes.len() && (bytes[peek] == b'"' || bytes[peek] == b'\'') {
                            i = peek;
                        } else {
                            break;
                        }
                    }
                    if !combined.trim().is_empty() {
                        info.title = Some(combined.trim().to_string());
                    }
                }
            }
            continue;
        }
        i += 1;
    }
    info
}

fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

fn is_ident_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn parse_pbtxt_string(bytes: &[u8], idx: &mut usize) -> String {
    let quote = bytes[*idx];
    *idx += 1;
    let mut raw = Vec::new();
    while *idx < bytes.len() {
        let b = bytes[*idx];
        *idx += 1;
        if b == quote {
            break;
        }
        if b != b'\\' || *idx >= bytes.len() {
            raw.push(b);
            continue;
        }
        let esc = bytes[*idx];
        *idx += 1;
        match esc {
            b'n' => raw.push(b'\n'),
            b'r' => raw.push(b'\r'),
            b't' => raw.push(b'\t'),
            b'\\' => raw.push(b'\\'),
            b'"' => raw.push(b'"'),
            b'\'' => raw.push(b'\''),
            b'x' if *idx + 2 <= bytes.len() => {
                if let Ok(hex) = std::str::from_utf8(&bytes[*idx..*idx + 2]) {
                    if let Ok(val) = u8::from_str_radix(hex, 16) {
                        raw.push(val);
                        *idx += 2;
                        continue;
                    }
                }
                raw.push(b'x');
            }
            b'0'..=b'7' => {
                let mut val = (esc - b'0') as u32;
                for _ in 0..2 {
                    if *idx < bytes.len() && matches!(bytes[*idx], b'0'..=b'7') {
                        val = val * 8 + (bytes[*idx] - b'0') as u32;
                        *idx += 1;
                    } else {
                        break;
                    }
                }
                raw.push((val & 0xff) as u8);
            }
            other => raw.push(other),
        }
    }
    String::from_utf8_lossy(&raw).into_owned()
}

// ---------------------------------------------------------------------------
// 预览、时间线、元信息
// ---------------------------------------------------------------------------

pub fn preview_range(locator: &str, offset: usize, limit: usize) -> AppResult<Vec<PreviewEvent>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let decoded = decode_locator(locator)?;
    let transcript_path = Path::new(&decoded.transcript);
    let file_meta = fs::metadata(transcript_path)?;
    let stamp = (file_meta.len(), modified_millis(&file_meta));

    let checkpoint = lookup_preview_checkpoint(transcript_path, stamp, offset);
    let mut file = File::open(transcript_path)?;
    if checkpoint.byte_offset > 0 {
        file.seek(SeekFrom::Start(checkpoint.byte_offset))?;
    }
    let mut reader = BufReader::new(file);
    let mut line = String::with_capacity(8192);
    let mut byte_offset = checkpoint.byte_offset;
    let mut line_idx = checkpoint.line_idx;
    let mut event_idx = checkpoint.event_idx;
    let mut pending_tools = checkpoint.pending_tools;
    let mut new_checkpoints: Vec<PreviewCheckpoint> = Vec::new();
    let mut next_checkpoint_at =
        (event_idx / PREVIEW_CHECKPOINT_STRIDE + 1) * PREVIEW_CHECKPOINT_STRIDE;

    let end_exclusive = offset.saturating_add(limit);
    let mut result = Vec::with_capacity(limit.min(1024));
    let mut step_events = Vec::with_capacity(8);

    loop {
        if event_idx >= end_exclusive {
            break;
        }
        let line_start_offset = byte_offset;
        let line_start_event_idx = event_idx;
        let line_start_line_idx = line_idx;
        let pending_before_line = if event_idx >= next_checkpoint_at
            || (event_idx > checkpoint.event_idx && end_exclusive.saturating_sub(event_idx) <= 16)
        {
            Some(pending_tools.clone())
        } else {
            None
        };

        line.clear();
        let read_bytes = reader.read_line(&mut line)?;
        if read_bytes == 0 {
            break;
        }
        byte_offset = byte_offset.saturating_add(read_bytes as u64);
        line_idx += 1;
        crate::operation_metrics::record(|c| {
            c.read_bytes += read_bytes as u64;
            c.parsed_lines += 1;
        });

        let should_save_stride = line_start_event_idx >= next_checkpoint_at;
        let mut saved_line_checkpoint = false;
        if should_save_stride {
            if let Some(pending_snapshot) = pending_before_line.clone() {
                new_checkpoints.push(PreviewCheckpoint {
                    byte_offset: line_start_offset,
                    line_idx: line_start_line_idx,
                    event_idx: line_start_event_idx,
                    pending_tools: pending_snapshot,
                });
                saved_line_checkpoint = true;
                while next_checkpoint_at <= line_start_event_idx {
                    next_checkpoint_at += PREVIEW_CHECKPOINT_STRIDE;
                }
            }
        }

        let trimmed = line.trim();
        if !trimmed.is_empty() {
            if let Ok(obj) = serde_json::from_str::<Value>(trimmed) {
                step_events.clear();
                expand_step_value(
                    &obj,
                    line_start_line_idx,
                    &decoded.store,
                    &mut event_idx,
                    &mut pending_tools,
                    &mut step_events,
                );
                let crossed_end = event_idx > end_exclusive;
                for event in step_events.drain(..) {
                    if event.index >= offset && event.index < end_exclusive {
                        result.push(event);
                    }
                }
                if crossed_end {
                    if !saved_line_checkpoint {
                        if let Some(pending_snapshot) = pending_before_line {
                            new_checkpoints.push(PreviewCheckpoint {
                                byte_offset: line_start_offset,
                                line_idx: line_start_line_idx,
                                event_idx: line_start_event_idx,
                                pending_tools: pending_snapshot,
                            });
                        }
                    }
                    break;
                }
                if event_idx == end_exclusive {
                    new_checkpoints.push(PreviewCheckpoint {
                        byte_offset,
                        line_idx,
                        event_idx,
                        pending_tools: pending_tools.clone(),
                    });
                    break;
                }
            }
        }
        shrink_line_buffer_if_oversized(&mut line);
    }

    if !new_checkpoints.is_empty() {
        store_preview_checkpoints(transcript_path, stamp, new_checkpoints);
    }
    Ok(result)
}

fn lookup_preview_checkpoint(
    path: &Path,
    stamp: TranscriptStamp,
    offset: usize,
) -> PreviewCheckpoint {
    let default = PreviewCheckpoint {
        byte_offset: 0,
        line_idx: 0,
        event_idx: 0,
        pending_tools: VecDeque::new(),
    };
    if offset == 0 {
        return default;
    }
    let cache = preview_index_cache()
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let Some((cached_stamp, checkpoints)) = cache.get(path) else {
        return default;
    };
    if *cached_stamp != stamp {
        return default;
    }
    checkpoints
        .iter()
        .rev()
        .find(|cp| cp.event_idx <= offset)
        .cloned()
        .unwrap_or(default)
}

fn store_preview_checkpoints(
    path: &Path,
    stamp: TranscriptStamp,
    additions: Vec<PreviewCheckpoint>,
) {
    let mut cache = preview_index_cache()
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if !cache.contains_key(path) && cache.len() >= PREVIEW_INDEX_CACHE_CAPACITY {
        cache.clear();
    }
    let entry = cache
        .entry(path.to_path_buf())
        .or_insert_with(|| (stamp, Vec::new()));
    if entry.0 != stamp {
        entry.0 = stamp;
        entry.1.clear();
    }
    for cp in additions {
        if entry
            .1
            .iter()
            .all(|existing| existing.event_idx != cp.event_idx)
        {
            entry.1.push(cp);
        }
    }
    entry.1.sort_by_key(|cp| cp.event_idx);
}

pub(crate) fn load_preview_events_from_locator(locator: &str) -> AppResult<Vec<PreviewEvent>> {
    let decoded = decode_locator(locator)?;
    let mut events = Vec::new();
    stream_events(&decoded, |event| {
        events.push(event);
        Ok(true)
    })?;
    Ok(events)
}

/// 逐行流式展开 Antigravity transcript 事件；回调返回 `Ok(false)` 时提前停止。
pub(crate) fn stream_events<F>(locator: &SessionLocator, mut on_event: F) -> AppResult<()>
where
    F: FnMut(PreviewEvent) -> AppResult<bool>,
{
    let file = File::open(&locator.transcript)?;
    let mut reader = BufReader::new(file);
    let mut line = String::with_capacity(8192);
    let mut line_idx = 0usize;
    let mut event_idx = 0usize;
    let mut pending_tools: VecDeque<(String, String)> = VecDeque::new();
    let mut step_events = Vec::with_capacity(8);

    loop {
        line.clear();
        let read_bytes = reader.read_line(&mut line)?;
        if read_bytes == 0 {
            break;
        }
        let current_line_idx = line_idx;
        line_idx += 1;
        crate::operation_metrics::record(|c| {
            c.read_bytes += read_bytes as u64;
            c.parsed_lines += 1;
        });
        let trimmed = line.trim();
        if !trimmed.is_empty() {
            if let Ok(obj) = serde_json::from_str::<Value>(trimmed) {
                step_events.clear();
                expand_step_value(
                    &obj,
                    current_line_idx,
                    &locator.store,
                    &mut event_idx,
                    &mut pending_tools,
                    &mut step_events,
                );
                for event in step_events.drain(..) {
                    if !on_event(event)? {
                        return Ok(());
                    }
                }
            }
        }
        shrink_line_buffer_if_oversized(&mut line);
    }
    Ok(())
}

pub fn preview_user_prompts(locator: &str) -> AppResult<UserPromptList> {
    let events = load_preview_events_from_locator(locator)?;
    Ok(crate::rollout::user_prompts_from_events(events, |event| {
        event.kind == "turn_error"
            || matches!(event.role.as_str(), "assistant" | "reasoning" | "tool_call")
    }))
}

pub fn preview_meta(locator: &str) -> AppResult<SessionMetaBrief> {
    let decoded = decode_locator(locator)?;
    let root = Path::new(&decoded.root);
    let transcript = Path::new(&decoded.transcript);

    let summary = load_summaries_db(root)
        .into_iter()
        .find(|row| row.conversation_id == decoded.session);

    let mut cwd = summary
        .as_ref()
        .map(|row| row.cwd.clone())
        .unwrap_or_default();
    if cwd.is_empty() {
        cwd = load_last_conversations_cwds(root)
            .remove(&decoded.session)
            .or_else(|| read_conversation_db_cwd(root, &decoded.session))
            .unwrap_or_default();
    }
    let cwd = paths::strip_verbatim(&cwd);

    let meta_transcript = resolve_meta_transcript_path(transcript);
    let meta = scan_transcript_file(&meta_transcript, false).unwrap_or_default();
    let timestamp = if meta.created_at_ms > 0 {
        timestamp_from_millis(meta.created_at_ms)
    } else {
        summary.as_ref().and_then(|row| {
            let ms = row.last_modified_ms.max(row.last_user_input_ms);
            (ms > 0).then(|| timestamp_from_millis(ms)).flatten()
        })
    };

    let resolved_store = summary
        .as_ref()
        .map(|row| resolve_session_store(&decoded.store, row))
        .unwrap_or(if decoded.store == "cli" { "cli" } else { "app" });

    Ok(SessionMetaBrief {
        id: Some(decoded.session),
        timestamp,
        cwd: (!cwd.is_empty()).then_some(cwd),
        originator: Some(if resolved_store == "cli" {
            "Antigravity CLI".into()
        } else {
            "Antigravity App".into()
        }),
        cli_version: None,
        source: transcript
            .file_name()
            .and_then(|name| name.to_str())
            .map(str::to_string),
        model_provider: meta.model,
    })
}

pub(crate) fn expand_step_value(
    obj: &Value,
    line_idx: usize,
    store: &str,
    next_event_index: &mut usize,
    pending_tools: &mut VecDeque<(String, String)>,
    events: &mut Vec<PreviewEvent>,
) {
    let step_type = obj.get("type").and_then(Value::as_str).unwrap_or("");
    let step_index = obj
        .get("step_index")
        .and_then(Value::as_u64)
        .unwrap_or(line_idx as u64);
    let created_at = obj.get("created_at").and_then(Value::as_str).unwrap_or("");
    let status = obj.get("status").and_then(Value::as_str).unwrap_or("");
    let mut sub_idx = 0usize;

    let mut next_uuid = || {
        let uuid = format!("ag:{step_index}:{sub_idx}");
        sub_idx += 1;
        uuid
    };

    match step_type {
        "USER_INPUT" => {
            pending_tools.clear();
            let raw_content = obj.get("content").and_then(Value::as_str).unwrap_or("");
            let base_text = unwrap_user_request(raw_content);
            let media_parts = extract_media_parts(obj.get("media"));
            let text = append_attachment_markers(base_text, &media_parts.non_image_markers);
            if text.is_empty() && media_parts.entries.is_empty() {
                return;
            }
            let uuid = next_uuid();
            let mut origin = json!({
                "store": store,
                "step_index": step_index,
                "step_type": step_type,
            });
            if !media_parts.entries.is_empty() {
                origin["media"] = Value::Array(media_parts.entries);
            }
            let mut content_blocks = Vec::new();
            if !text.is_empty() || media_parts.image_blocks.is_empty() {
                content_blocks.push(json!({ "type": "text", "text": text }));
            }
            content_blocks.extend(media_parts.image_blocks);
            push_claude_event(
                events,
                next_event_index,
                json!({
                    "type": "user",
                    "timestamp": created_at,
                    "uuid": uuid,
                    "message": {
                        "role": "user",
                        "content": content_blocks,
                    },
                    "antigravity": origin,
                }),
            );
        }
        "PLANNER_RESPONSE" => {
            let model = obj.get("model").and_then(Value::as_str);
            let input_tokens = obj.get("input_tokens").and_then(Value::as_i64);
            let cache_read_tokens = obj.get("cache_read_tokens").and_then(Value::as_i64);
            let output_tokens = obj.get("output_tokens").and_then(Value::as_i64);
            let base_origin = || {
                let mut origin = json!({
                    "store": store,
                    "step_index": step_index,
                    "step_type": step_type,
                });
                if let Some(m) = model {
                    origin["model"] = json!(m);
                }
                origin
            };

            let mut emitted_any = false;

            if let Some(thinking) = obj
                .get("thinking")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let uuid = next_uuid();
                push_claude_event(
                    events,
                    next_event_index,
                    json!({
                        "type": "assistant",
                        "timestamp": created_at,
                        "uuid": uuid,
                        "message": {
                            "role": "assistant",
                            "content": [{ "type": "thinking", "thinking": thinking }],
                        },
                        "antigravity": base_origin(),
                    }),
                );
                emitted_any = true;
            }

            if let Some(content) = obj
                .get("content")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let uuid = next_uuid();
                let mut origin = base_origin();
                if let Some(v) = input_tokens {
                    origin["input_tokens"] = json!(v);
                }
                if let Some(v) = cache_read_tokens {
                    origin["cache_read_tokens"] = json!(v);
                }
                if let Some(v) = output_tokens {
                    origin["output_tokens"] = json!(v);
                }
                push_claude_event(
                    events,
                    next_event_index,
                    json!({
                        "type": "assistant",
                        "timestamp": created_at,
                        "uuid": uuid,
                        "message": {
                            "role": "assistant",
                            "content": [{ "type": "text", "text": content }],
                        },
                        "antigravity": origin,
                    }),
                );
                emitted_any = true;
            }

            if let Some(calls) = obj.get("tool_calls").and_then(Value::as_array) {
                for (call_idx, call) in calls.iter().enumerate() {
                    let name = call
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown")
                        .to_string();
                    let tool_id = format!("ag_{step_index}_{call_idx}");
                    pending_tools.push_back((tool_id.clone(), name.clone()));
                    let input = normalize_tool_args(&name, call.get("args"));
                    let uuid = next_uuid();
                    push_claude_event(
                        events,
                        next_event_index,
                        json!({
                            "type": "assistant",
                            "timestamp": created_at,
                            "uuid": uuid,
                            "message": {
                                "role": "assistant",
                                "content": [{
                                    "type": "tool_use",
                                    "id": tool_id,
                                    "name": name,
                                    "input": input,
                                }],
                            },
                            "antigravity": base_origin(),
                        }),
                    );
                    emitted_any = true;
                }
            }

            let planner_error = obj
                .get("error")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .or_else(|| {
                    (status.eq_ignore_ascii_case("ERROR") && !emitted_any)
                        .then(|| "模型响应错误".to_string())
                });
            if let Some(err_text) = planner_error {
                let uuid = next_uuid();
                let mut origin = base_origin();
                if !status.is_empty() {
                    origin["status"] = json!(status);
                }
                let idx = *next_event_index;
                *next_event_index += 1;
                events.push(PreviewEvent {
                    index: idx,
                    timestamp: created_at.to_string(),
                    role: "other".into(),
                    kind: "turn_error".into(),
                    text_summary: truncate_summary(&err_text, 200),
                    raw: json!({
                        "type": "turn_error",
                        "timestamp": created_at,
                        "uuid": uuid,
                        "error": err_text,
                        "content": Value::Null,
                        "antigravity": origin,
                    }),
                });
            }
        }
        "GENERIC" => {
            let (tool_id, tool_name) = pending_tools.pop_front().unwrap_or_default();
            let content = obj.get("content").and_then(Value::as_str).unwrap_or("");
            let error_str = obj
                .get("error")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let media_parts = extract_media_parts(obj.get("media"));
            let result_text = append_attachment_markers(
                combine_content_and_error(content, error_str),
                &media_parts.non_image_markers,
            );
            let is_error = error_str.is_some() || status.eq_ignore_ascii_case("ERROR");
            let uuid = next_uuid();
            let mut origin = json!({
                "store": store,
                "step_index": step_index,
                "step_type": step_type,
                "status": status,
            });
            if !tool_name.is_empty() {
                origin["tool_name"] = json!(tool_name);
            }
            if !media_parts.entries.is_empty() {
                origin["media"] = Value::Array(media_parts.entries);
            }
            push_claude_event(
                events,
                next_event_index,
                json!({
                    "type": "user",
                    "timestamp": created_at,
                    "uuid": uuid,
                    "message": {
                        "role": "user",
                        "content": [{
                            "type": "tool_result",
                            "tool_use_id": tool_id,
                            "content": result_text,
                            "is_error": is_error,
                        }],
                    },
                    "antigravity": origin,
                }),
            );
        }
        "ERROR_MESSAGE" => {
            let err_text = pick_non_empty(&[
                obj.get("error").and_then(Value::as_str).unwrap_or(""),
                obj.get("content").and_then(Value::as_str).unwrap_or(""),
            ])
            .unwrap_or_else(|| "未知错误".to_string());
            let uuid = next_uuid();
            let idx = *next_event_index;
            *next_event_index += 1;
            events.push(PreviewEvent {
                index: idx,
                timestamp: created_at.to_string(),
                role: "other".into(),
                kind: "turn_error".into(),
                text_summary: truncate_summary(&err_text, 200),
                raw: json!({
                    "type": "turn_error",
                    "timestamp": created_at,
                    "uuid": uuid,
                    "error": obj.get("error").cloned().unwrap_or(Value::Null),
                    "content": obj.get("content").cloned().unwrap_or(Value::Null),
                    "antigravity": {
                        "store": store,
                        "step_index": step_index,
                        "step_type": step_type,
                    },
                }),
            });
        }
        "CHECKPOINT" | "SYSTEM_MESSAGE" => {
            let raw_content = obj.get("content").and_then(Value::as_str).unwrap_or("");
            let media_parts = extract_media_parts(obj.get("media"));
            let text =
                append_attachment_markers(raw_content.to_string(), &media_parts.non_image_markers);
            let kind = if step_type == "CHECKPOINT" {
                "checkpoint"
            } else {
                "system_message"
            };
            let uuid = next_uuid();
            let mut origin = json!({
                "store": store,
                "step_index": step_index,
                "step_type": step_type,
            });
            if !media_parts.entries.is_empty() {
                origin["media"] = Value::Array(media_parts.entries);
            }
            let mut content_blocks = Vec::new();
            if !text.is_empty() {
                content_blocks.push(json!({ "type": "text", "text": text }));
            }
            content_blocks.extend(media_parts.image_blocks);
            push_claude_event(
                events,
                next_event_index,
                json!({
                    "type": kind,
                    "timestamp": created_at,
                    "uuid": uuid,
                    "isMeta": true,
                    "content": text,
                    "message": {
                        "role": "system",
                        "content": content_blocks,
                    },
                    "antigravity": origin,
                }),
            );
        }
        other => {
            let content = obj.get("content").and_then(Value::as_str).unwrap_or("");
            let uuid = next_uuid();
            push_claude_event(
                events,
                next_event_index,
                json!({
                    "type": if other.is_empty() { "unknown" } else { other },
                    "timestamp": created_at,
                    "uuid": uuid,
                    "isMeta": true,
                    "content": content,
                    "antigravity": {
                        "store": store,
                        "step_index": step_index,
                        "step_type": step_type,
                    },
                }),
            );
        }
    }
}

fn push_claude_event(events: &mut Vec<PreviewEvent>, next_event_index: &mut usize, raw: Value) {
    if let Some(event) = crate::claude_sessions::classify_preview(*next_event_index, raw) {
        *next_event_index += 1;
        events.push(event);
    }
}

fn combine_content_and_error(content: &str, error: Option<&str>) -> String {
    let trimmed = content.trim();
    let Some(err) = error else {
        return content.to_string();
    };
    if trimmed.is_empty() {
        return format!("Error: {err}");
    }
    if trimmed.contains(err) {
        return content.to_string();
    }
    format!("{trimmed}\n\nError: {err}")
}

fn is_raw_text_arg_key(tool_name: &str, key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "content"
            | "target"
            | "replacement"
            | "targetcontent"
            | "replacementcontent"
            | "codecontent"
            | "commandline"
            | "command"
            | "cmd"
            | "text"
            | "message"
            | "prompt"
            | "brief"
            | "summary"
            | "query"
            | "body"
            | "input"
            | "patch"
            | "old_string"
            | "new_string"
            | "oldstring"
            | "newstring"
            | "diff"
            | "script"
            | "code"
            | "stdout"
            | "stderr"
            | "output"
            | "description"
            | "reason"
    ) {
        return true;
    }
    matches!(
        tool_name.to_ascii_lowercase().as_str(),
        "write_file"
            | "edit_file"
            | "write_to_file"
            | "replace_file_content"
            | "multi_replace_file_content"
    ) && matches!(lower.as_str(), "data" | "value" | "contents")
}

fn normalize_tool_args(tool_name: &str, args: Option<&Value>) -> Value {
    let Some(Value::Object(map)) = args else {
        return args.cloned().unwrap_or(Value::Null);
    };
    let mut out = serde_json::Map::with_capacity(map.len());
    for (key, value) in map {
        let normalized = match value {
            Value::String(raw) if !is_raw_text_arg_key(tool_name, key) => {
                match serde_json::from_str::<Value>(raw) {
                    Ok(Value::Null) => value.clone(),
                    Ok(parsed) => parsed,
                    Err(_) => value.clone(),
                }
            }
            other => other.clone(),
        };
        out.insert(key.clone(), normalized);
    }
    Value::Object(out)
}

struct MediaParts {
    entries: Vec<Value>,
    image_blocks: Vec<Value>,
    non_image_markers: Vec<String>,
}

fn extract_media_parts(media: Option<&Value>) -> MediaParts {
    let mut parts = MediaParts {
        entries: Vec::new(),
        image_blocks: Vec::new(),
        non_image_markers: Vec::new(),
    };
    let Some(Value::Array(items)) = media else {
        return parts;
    };
    for item in items {
        let raw_mime = item
            .get("mime_type")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let Some(uri) = item
            .get("uri")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let local_path = if uri.len() >= 7 && uri[..7].eq_ignore_ascii_case("file://") {
            file_uri_to_local_path(uri).unwrap_or_else(|| uri.to_string())
        } else {
            paths::strip_verbatim(uri)
        };
        let name = paths::basename_display(&local_path);
        let is_image = raw_mime.starts_with("image/")
            || ((raw_mime.is_empty() || raw_mime == "application/octet-stream")
                && has_image_extension(&local_path));
        let mime = if is_image {
            if raw_mime.starts_with("image/") {
                raw_mime.to_string()
            } else {
                infer_mime_from_extension(&local_path).to_string()
            }
        } else if !raw_mime.is_empty() && raw_mime != "application/octet-stream" {
            raw_mime.to_string()
        } else {
            infer_mime_from_extension(&local_path).to_string()
        };

        parts.entries.push(json!({
            "name": name,
            "path": local_path,
            "mime_type": mime,
        }));
        if is_image {
            parts.image_blocks.push(json!({
                "type": "image",
                "source": {
                    "type": "local_file",
                    "media_type": mime,
                    "path": local_path,
                    "name": name,
                },
            }));
        } else {
            parts
                .non_image_markers
                .push(format!("[附件: {mime} · {name}]"));
        }
    }
    parts
}

fn append_attachment_markers(mut base: String, markers: &[String]) -> String {
    if markers.is_empty() {
        return base;
    }
    let joined = markers.join("\n");
    if base.trim().is_empty() {
        joined
    } else {
        base.push_str("\n\n");
        base.push_str(&joined);
        base
    }
}

fn infer_mime_from_extension(path: &str) -> &'static str {
    let lower = path.to_ascii_lowercase();
    if lower.ends_with(".png") {
        "image/png"
    } else if lower.ends_with(".jpg") || lower.ends_with(".jpeg") {
        "image/jpeg"
    } else if lower.ends_with(".gif") {
        "image/gif"
    } else if lower.ends_with(".webp") {
        "image/webp"
    } else if lower.ends_with(".mp4") {
        "video/mp4"
    } else if lower.ends_with(".webm") {
        "video/webm"
    } else if lower.ends_with(".pdf") {
        "application/pdf"
    } else if lower.ends_with(".md") || lower.ends_with(".markdown") {
        "text/markdown"
    } else if lower.ends_with(".zip") {
        "application/zip"
    } else {
        "application/octet-stream"
    }
}

fn has_image_extension(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    lower.ends_with(".png")
        || lower.ends_with(".jpg")
        || lower.ends_with(".jpeg")
        || lower.ends_with(".gif")
        || lower.ends_with(".webp")
}

/// 剥离 Antigravity CLI 注入的 `<USER_REQUEST>` / `<ADDITIONAL_METADATA>` / `<USER_SETTINGS_CHANGE>` 外壳。
pub(crate) fn unwrap_user_request(text: &str) -> String {
    let normalized = text.replace("\r\n", "\n");
    if let Some(start) = normalized.find("<USER_REQUEST>") {
        let after_start = &normalized[start + "<USER_REQUEST>".len()..];
        let search_limit = after_start
            .find("<ADDITIONAL_METADATA>")
            .or_else(|| after_start.find("<USER_SETTINGS_CHANGE>"))
            .unwrap_or(after_start.len());
        if let Some(end) = after_start[..search_limit].rfind("</USER_REQUEST>") {
            let inner = after_start[..end].trim();
            if !inner.is_empty() {
                return inner.to_string();
            }
        }
    }
    let mut cleaned = strip_xml_block(&normalized, "ADDITIONAL_METADATA");
    cleaned = strip_xml_block(&cleaned, "USER_SETTINGS_CHANGE");
    cleaned.trim().to_string()
}

fn strip_xml_block(text: &str, tag: &str) -> String {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let mut out = text.to_string();
    while let Some(start) = out.find(&open) {
        if let Some(end_rel) = out[start..].find(&close) {
            let end = start + end_rel + close.len();
            out.replace_range(start..end, "");
        } else {
            out.truncate(start);
            break;
        }
    }
    out
}

// ---------------------------------------------------------------------------
// URI、时间、定位符与只读 SQLite 工具
// ---------------------------------------------------------------------------

fn parse_workspace_uris(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(Value::Array(items)) = serde_json::from_str::<Value>(trimmed) {
        for item in items {
            if let Some(uri) = item.as_str() {
                if let Some(path) = file_uri_to_local_path(uri) {
                    return Some(path);
                }
            }
        }
    }
    file_uri_to_local_path(trimmed)
}

/// 把 `file:///f%3A/hanweb/%E5%AE%81%E6%B3%A2` 正确解码为 UTF-8 本地路径。
///
/// 必须先按字节还原百分号编码再做 UTF-8 解码，不能按单字节 `char` 拼接；
/// 同时清理 Windows 驱动器号前的 `/`。
pub(crate) fn file_uri_to_local_path(uri: &str) -> Option<String> {
    let trimmed = uri.trim();
    if trimmed.len() < 7 || !trimmed[..7].eq_ignore_ascii_case("file://") {
        return None;
    }
    let mut rest = &trimmed[7..];
    let has_host = !rest.starts_with('/');
    if !has_host {
        // `file:///path` -> rest starts with `/`
    } else if rest.len() >= 10 && rest[..10].eq_ignore_ascii_case("localhost/") {
        rest = &rest[9..];
    }

    let mut raw_bytes = Vec::with_capacity(rest.len());
    let src = rest.as_bytes();
    let mut idx = 0usize;
    while idx < src.len() {
        if src[idx] == b'%' && idx + 2 < src.len() {
            if let Ok(hex_str) = std::str::from_utf8(&src[idx + 1..idx + 3]) {
                if let Ok(byte) = u8::from_str_radix(hex_str, 16) {
                    raw_bytes.push(byte);
                    idx += 3;
                    continue;
                }
            }
        }
        raw_bytes.push(src[idx]);
        idx += 1;
    }
    let mut decoded = String::from_utf8_lossy(&raw_bytes).into_owned();
    if has_host && !decoded.starts_with("//") {
        decoded = format!("//{decoded}");
    }
    let bytes = decoded.as_bytes();
    if bytes.len() >= 3 && bytes[0] == b'/' && bytes[1].is_ascii_alphabetic() && bytes[2] == b':' {
        decoded.remove(0);
    }
    #[cfg(windows)]
    {
        let b = decoded.as_bytes();
        let is_drive = b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':';
        let is_unc = decoded.starts_with("//");
        if is_drive || is_unc {
            decoded = decoded.replace('/', "\\");
        }
    }
    let cleaned = paths::strip_verbatim(&decoded);
    (!cleaned.trim().is_empty()).then_some(cleaned)
}

/// 解析 Go `time.Time` 字符串（如 `2026-11-27 03:49:29.2010986+00:00`）与标准 RFC 3339。
pub(crate) fn parse_timestamp_ms(raw: &str) -> Option<i64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.bytes().all(|b| b.is_ascii_digit()) {
        if let Ok(num) = trimmed.parse::<i64>() {
            if num <= 0 {
                return None;
            }
            return Some(if num >= 1_000_000_000_000_000 {
                num / 1_000_000
            } else if num >= 1_000_000_000_000 {
                num
            } else {
                num * 1000
            });
        }
    }
    let mut normalized = trimmed.to_string();
    let bytes = normalized.as_bytes();
    if bytes.len() >= 19 && bytes[10] == b' ' {
        // Go `2006-01-02 15:04:05.999999999+00:00` 可能是空格分隔，归一化成 `T`
        unsafe {
            normalized.as_bytes_mut()[10] = b'T';
        }
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(&normalized) {
        let millis = dt.timestamp_millis();
        return (millis > 0).then_some(millis);
    }
    for fmt in [
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S",
    ] {
        if let Ok(naive) = NaiveDateTime::parse_from_str(trimmed, fmt) {
            let millis = naive.and_utc().timestamp_millis();
            return (millis > 0).then_some(millis);
        }
    }
    None
}

fn timestamp_from_millis(millis: i64) -> Option<String> {
    DateTime::<Utc>::from_timestamp_millis(millis)
        .map(|value| value.to_rfc3339_opts(SecondsFormat::Millis, true))
}

fn modified_millis(meta: &fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|delta| delta.as_millis() as i64)
        .unwrap_or(0)
}

fn pick_non_empty(candidates: &[&str]) -> Option<String> {
    candidates
        .iter()
        .map(|value| value.trim())
        .find(|value| !value.is_empty())
        .map(str::to_string)
}

fn truncate_title(text: &str) -> String {
    let single_line: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    truncate_summary(&single_line, TITLE_MAX_CHARS)
}

fn truncate_summary(text: &str, max_chars: usize) -> String {
    let trimmed = text.trim();
    if trimmed.chars().count() <= max_chars {
        return trimmed.to_string();
    }
    let mut out: String = trimmed.chars().take(max_chars).collect();
    out.push('…');
    out
}

pub(crate) fn encode_locator(locator: &SessionLocator) -> AppResult<String> {
    let raw = serde_json::to_vec(locator)?;
    Ok(format!("{LOCATOR_PREFIX}{}", URL_SAFE_NO_PAD.encode(raw)))
}

pub(crate) fn decode_locator_raw(value: &str) -> AppResult<SessionLocator> {
    let encoded = value
        .strip_prefix(LOCATOR_PREFIX)
        .ok_or_else(|| AppError::Path("Antigravity 会话定位符格式无效".into()))?;
    let raw = URL_SAFE_NO_PAD
        .decode(encoded)
        .map_err(|error| AppError::Path(format!("Antigravity 会话定位符无法解码: {error}")))?;
    let locator: SessionLocator = serde_json::from_slice(&raw)?;
    if locator.session.trim().is_empty() {
        return Err(AppError::Path("Antigravity 会话定位符缺少会话 id".into()));
    }
    Ok(locator)
}

/// 从 `antigravity:` 定位符解析出适合“打开目录/定位文件”的本地真实路径（优先 `brain/<session>` 目录，
/// 回退 `transcript_full.jsonl` 所在目录或根目录）。
pub(crate) fn decode_locator_path_for_reveal(value: &str) -> Option<PathBuf> {
    let locator = decode_locator_raw(value).ok()?;
    let root = PathBuf::from(&locator.root);
    let brain_session = root.join("brain").join(&locator.session);
    if brain_session.is_dir() {
        return Some(brain_session);
    }
    let transcript = PathBuf::from(&locator.transcript);
    if let Some(parent) = transcript.parent().filter(|p| p.is_dir()) {
        return Some(parent.to_path_buf());
    }
    root.is_dir().then_some(root)
}

/// 从真实 `transcript_full.jsonl` / `transcript.jsonl` 文件路径构造 `SessionLocator`。
pub(crate) fn locator_from_transcript_path(path: &Path) -> AppResult<SessionLocator> {
    let cleaned = PathBuf::from(paths::strip_verbatim(&path.to_string_lossy()));
    if !cleaned.is_file() {
        return Err(AppError::Path(format!(
            "Antigravity 会话日志不存在: {}",
            cleaned.display()
        )));
    }
    let ext = cleaned.extension().and_then(|e| e.to_str()).unwrap_or("");
    if !ext.eq_ignore_ascii_case("jsonl") {
        return Err(AppError::Path("Antigravity 会话定位符格式无效".into()));
    }
    // 典型布局：<root>/brain/<session>/.system_generated/logs/transcript_full.jsonl
    let mut session = String::new();
    let mut root = cleaned.parent().map(Path::to_path_buf).unwrap_or_default();
    let components: Vec<_> = cleaned.ancestors().collect();
    for (idx, ancestor) in components.iter().enumerate() {
        if ancestor.file_name().and_then(|n| n.to_str()) == Some("brain") && idx > 0 {
            if let Some(session_name) = components[idx - 1].file_name().and_then(|n| n.to_str()) {
                session = session_name.to_string();
            }
            if let Some(parent) = ancestor.parent() {
                root = parent.to_path_buf();
            }
            break;
        }
    }
    if session.trim().is_empty() {
        session = cleaned
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("antigravity-session")
            .to_string();
    }
    let store = if root
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case("antigravity-cli"))
    {
        "cli"
    } else {
        "app"
    };
    Ok(SessionLocator {
        store: store.to_string(),
        root: root.to_string_lossy().into_owned(),
        transcript: cleaned.to_string_lossy().into_owned(),
        session,
    })
}

pub(crate) fn decode_locator(value: &str) -> AppResult<SessionLocator> {
    if value.starts_with(LOCATOR_PREFIX) {
        let locator = decode_locator_raw(value)?;
        if !Path::new(&locator.transcript).is_file() {
            return Err(AppError::Path(format!(
                "Antigravity 会话日志不存在: {}",
                locator.transcript
            )));
        }
        return Ok(locator);
    }
    let path = Path::new(value.trim());
    if path.is_file() {
        if path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
        {
            if let Some(locator) = locator_from_snapshot_path(path)? {
                return Ok(locator);
            }
        }
        return locator_from_transcript_path(path);
    }
    Err(AppError::Path("Antigravity 会话定位符格式无效".into()))
}

fn locator_from_snapshot_path(path: &Path) -> AppResult<Option<SessionLocator>> {
    let sessions_dir = match path.parent() {
        Some(parent) if parent.file_name().and_then(|n| n.to_str()) == Some("sessions") => parent,
        _ => return Ok(None),
    };
    let provider_dir = match sessions_dir.parent() {
        Some(parent) if parent.file_name().and_then(|n| n.to_str()) == Some("antigravity") => {
            parent
        }
        _ => return Ok(None),
    };
    let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
        return Ok(None);
    };
    if !is_safe_id(stem) {
        return Ok(None);
    }
    let snapshot = crate::antigravity_transfer::read_snapshot(path, stem)?;
    let logs = provider_dir
        .join("assets")
        .join(paths::sanitize_slug(&snapshot.session_id))
        .join("brain")
        .join(".system_generated")
        .join("logs");
    let full = logs.join("transcript_full.jsonl");
    let compact = logs.join("transcript.jsonl");
    let transcript = if full.is_file() {
        full
    } else if compact.is_file() {
        compact
    } else {
        return Err(AppError::NotFound(format!(
            "备份的 Antigravity 会话缺少对话日志: {}",
            snapshot.session_id
        )));
    };
    Ok(Some(SessionLocator {
        store: snapshot.store,
        root: provider_dir.to_string_lossy().into_owned(),
        transcript: transcript.to_string_lossy().into_owned(),
        session: snapshot.session_id,
    }))
}

fn open_readonly(path: &Path) -> AppResult<crate::state_db::ReadOnlyConnection> {
    if !path.is_file() {
        return Err(AppError::NotFound(format!(
            "Antigravity 数据库不存在: {}",
            path.to_string_lossy()
        )));
    }
    let connection = crate::state_db::open_ro_probe_at(path)?;
    connection.busy_timeout(SQLITE_BUSY_TIMEOUT)?;
    Ok(connection)
}

fn table_exists(connection: &Connection, table: &str) -> bool {
    connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
            [table],
            |row| row.get::<_, bool>(0),
        )
        .unwrap_or(false)
}

fn table_columns(connection: &Connection, table: &str) -> HashSet<String> {
    let mut cols = HashSet::new();
    let Ok(mut stmt) = connection.prepare(&format!("PRAGMA table_info({table})")) else {
        return cols;
    };
    let Ok(rows) = stmt.query_map([], |row| row.get::<_, String>(1)) else {
        return cols;
    };
    for name in rows.flatten() {
        cols.insert(name);
    }
    cols
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQUENCE: AtomicU64 = AtomicU64::new(0);

    struct TestDir(PathBuf);

    impl TestDir {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "cc-sessions-antigravity-{name}-{}-{}",
                std::process::id(),
                SEQUENCE.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&path).expect("create test root");
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn write_transcript(root: &Path, id: &str, lines: &[Value], compact_only: bool) -> PathBuf {
        let dir = root
            .join("brain")
            .join(id)
            .join(".system_generated")
            .join("logs");
        fs::create_dir_all(&dir).expect("create logs dir");
        let name = if compact_only {
            "transcript.jsonl"
        } else {
            "transcript_full.jsonl"
        };
        let file = dir.join(name);
        let body = lines
            .iter()
            .map(|value| serde_json::to_string(value).unwrap())
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(&file, format!("{body}\n")).expect("write transcript");
        file
    }

    fn create_summaries_db(root: &Path, rows: &[(&str, &str, &str, i64, &str, &str, &str, &str)]) {
        let db = root.join("conversation_summaries.db");
        let conn = Connection::open(db).expect("create summaries db");
        conn.execute(
            "CREATE TABLE conversation_summaries (
                conversation_id TEXT PRIMARY KEY,
                title TEXT NOT NULL DEFAULT '',
                preview TEXT NOT NULL DEFAULT '',
                step_count INTEGER NOT NULL DEFAULT 0,
                last_modified_time DATETIME NOT NULL,
                workspace_uris TEXT NOT NULL DEFAULT '',
                parent_conversation_id TEXT NOT NULL DEFAULT '',
                agent_name TEXT NOT NULL DEFAULT '',
                last_user_input_time DATETIME NOT NULL DEFAULT ''
            )",
            [],
        )
        .expect("create table");
        for &(id, title, preview, steps, mod_time, uris, parent, agent) in rows {
            conn.execute(
                "INSERT INTO conversation_summaries
                 (conversation_id, title, preview, step_count, last_modified_time, workspace_uris, parent_conversation_id, agent_name, last_user_input_time)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?5)",
                rusqlite::params![id, title, preview, steps, mod_time, uris, parent, agent],
            )
            .expect("insert summary");
        }
    }

    #[test]
    fn parses_go_timestamps_and_utf8_file_uris() {
        let ts = parse_timestamp_ms("2026-11-27 03:49:29.2010986+00:00").expect("go timestamp");
        assert_eq!(ts / 1000, 1795751369);
        assert_eq!(
            parse_timestamp_ms("2026-11-25T01:58:11Z").expect("rfc3339"),
            1795571891000
        );

        let decoded = file_uri_to_local_path(
            "file:///f%3A/hanweb/project/%E5%AE%81%E6%B3%A2%E4%BC%81%E4%B8%9A/app",
        )
        .expect("utf8 file uri");
        #[cfg(windows)]
        assert_eq!(decoded, r"f:\hanweb\project\宁波企业\app");
        #[cfg(not(windows))]
        assert_eq!(decoded, "f:/hanweb/project/宁波企业/app");
    }

    #[test]
    fn lists_cli_and_app_stores_deduplicating_same_dir_and_ids() {
        let tmp = TestDir::new("dual-store");
        let cli_dir = tmp.path().join("antigravity-cli");
        let app_dir = tmp.path().join("antigravity");
        fs::create_dir_all(&cli_dir).unwrap();
        fs::create_dir_all(&app_dir).unwrap();

        let shared_id = "11111111-1111-1111-1111-111111111111";
        let cli_only_id = "22222222-2222-2222-2222-222222222222";
        let app_only_id = "33333333-3333-3333-3333-333333333333";
        let legacy_pb_id = "44444444-4444-4444-4444-444444444444";

        write_transcript(
            &cli_dir,
            shared_id,
            &[
                json!({"step_index": 0, "type": "USER_INPUT", "created_at": "2026-11-27T01:00:00Z", "content": "<USER_REQUEST>\ncli prompt\n</USER_REQUEST>"}),
                json!({"step_index": 1, "type": "PLANNER_RESPONSE", "created_at": "2026-11-27T01:00:05Z", "model": "gemini-4-neon-xhigh", "input_tokens": 100, "cache_read_tokens": 50, "output_tokens": 25, "content": "done"}),
            ],
            false,
        );
        write_transcript(
            &cli_dir,
            cli_only_id,
            &[
                json!({"step_index": 0, "type": "USER_INPUT", "created_at": "2026-11-26T01:00:00Z", "content": "<USER_REQUEST>\ncli subagent\n</USER_REQUEST>"}),
            ],
            false,
        );
        create_summaries_db(
            &cli_dir,
            &[
                (
                    shared_id,
                    "Shared CLI",
                    "Shared CLI",
                    2,
                    "2026-11-27 01:00:10.000000+00:00",
                    r#"["file:///tmp/cli-proj"]"#,
                    "",
                    "",
                ),
                (
                    cli_only_id,
                    "Subagent Task",
                    "",
                    1,
                    "2026-11-26 01:00:00+00:00",
                    r#"["file:///tmp/cli-proj"]"#,
                    shared_id,
                    "Researcher",
                ),
            ],
        );

        // App dir has older copy of shared_id, unique app_only_id, and legacy .pb-only row without transcript
        write_transcript(
            &app_dir,
            shared_id,
            &[
                json!({"step_index": 0, "type": "USER_INPUT", "created_at": "2026-11-25T01:00:00Z", "content": "old app"}),
            ],
            false,
        );
        write_transcript(
            &app_dir,
            app_only_id,
            &[
                json!({"step_index": 0, "type": "USER_INPUT", "created_at": "2026-11-27T02:00:00Z", "content": "<USER_REQUEST>\napp task\n</USER_REQUEST>"}),
            ],
            true,
        );
        create_summaries_db(
            &app_dir,
            &[
                (
                    shared_id,
                    "Older App Copy",
                    "",
                    1,
                    "2026-11-25 01:00:00+00:00",
                    r#"["file:///tmp/app-proj"]"#,
                    "",
                    "",
                ),
                (
                    app_only_id,
                    "",
                    "",
                    1,
                    "2026-11-27 02:00:00+00:00",
                    r#"["file:///tmp/app-only"]"#,
                    "",
                    "",
                ),
                (
                    legacy_pb_id,
                    "Legacy PB Only",
                    "",
                    4,
                    "2026-11-20 01:00:00+00:00",
                    r#"["file:///tmp/legacy"]"#,
                    "",
                    "",
                ),
            ],
        );
        fs::create_dir_all(app_dir.join("annotations")).unwrap();
        fs::write(
            app_dir
                .join("annotations")
                .join(format!("{app_only_id}.pbtxt")),
            "title:\"Annotated App Title\" archived:true\n",
        )
        .unwrap();

        let list = list_sessions(&cli_dir, &app_dir).expect("list sessions");
        assert_eq!(list.len(), 3);
        assert_eq!(
            validate_data_dir(&cli_dir, &app_dir).unwrap(),
            list.len() as u32
        );

        let app_item = list.iter().find(|s| s.id == app_only_id).unwrap();
        assert_eq!(app_item.title, "Annotated App Title");
        assert!(app_item.archived);
        assert_eq!(app_item.resume_command, "");
        assert_eq!(app_item.source.as_deref(), Some("app"));
        assert!(app_item.agent_nickname.is_none());

        let shared_item = list.iter().find(|s| s.id == shared_id).unwrap();
        assert_eq!(shared_item.title, "Shared CLI");
        assert_eq!(
            shared_item.updated_at,
            parse_timestamp_ms("2026-11-27 01:00:10.000000+00:00").unwrap() / 1000
        );
        assert_eq!(shared_item.tokens_used, 175);
        assert_eq!(shared_item.model.as_deref(), Some("gemini-4-neon-xhigh"));
        assert_eq!(
            shared_item.resume_command,
            format!("agy --resume {shared_id}")
        );
        assert_eq!(shared_item.source.as_deref(), Some("cli"));
        assert!(shared_item.agent_nickname.is_none());

        let subagent_item = list.iter().find(|s| s.id == cli_only_id).unwrap();
        assert_eq!(
            subagent_item.source.as_deref(),
            Some(format!("parent:{shared_id}").as_str())
        );
        assert_eq!(subagent_item.agent_nickname.as_deref(), Some("Researcher"));
        assert_eq!(subagent_item.resume_command, "");

        // Passing the same directory for both cli_dir and app_dir must not duplicate or fail
        let same_list = list_sessions(&cli_dir, &cli_dir).unwrap();
        assert_eq!(same_list.len(), 2);
    }

    #[test]
    fn falls_back_to_brain_and_last_conversations_without_summaries_db() {
        let tmp = TestDir::new("brain-fallback");
        let cli_dir = tmp.path().join("antigravity-cli");
        let app_dir = tmp.path().join("antigravity");
        let id = "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa";
        write_transcript(
            &cli_dir,
            id,
            &[
                json!({"step_index": 0, "type": "USER_INPUT", "created_at": "2026-11-27T01:00:00Z", "content": "<USER_REQUEST>\nhello fallback\n</USER_REQUEST>"}),
            ],
            false,
        );
        fs::create_dir_all(cli_dir.join("cache")).unwrap();
        fs::write(
            cli_dir.join("cache").join("last_conversations.json"),
            json!({ "/work/my-repo": id }).to_string(),
        )
        .unwrap();

        let list = list_sessions(&cli_dir, &app_dir).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].cwd, "/work/my-repo");
        assert_eq!(list[0].title, "hello fallback");
        assert_eq!(list[0].first_user_message, "hello fallback");
    }

    #[test]
    fn streams_preview_events_timeline_and_meta() {
        let tmp = TestDir::new("preview");
        let cli_dir = tmp.path().join("antigravity-cli");
        let app_dir = tmp.path().join("antigravity");
        let id = "bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb";
        write_transcript(
            &cli_dir,
            id,
            &[
                json!({
                    "step_index": 0,
                    "type": "USER_INPUT",
                    "created_at": "2026-11-27T01:00:00Z",
                    "content": "<USER_REQUEST>\ncheck image\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nmeta\n</ADDITIONAL_METADATA>",
                    "media": [{"mime_type": "image/png", "uri": "C:/tmp/shot.png"}]
                }),
                json!({
                    "step_index": 1,
                    "type": "PLANNER_RESPONSE",
                    "created_at": "2026-11-27T01:00:01Z",
                    "model": "gemini-4-neon-xhigh",
                    "thinking": "let me read",
                    "tool_calls": [{"name": "read_file", "args": {"Path": "\"/work/a.rs\"", "StartLine": "1"}}]
                }),
                json!({
                    "step_index": 2,
                    "type": "GENERIC",
                    "status": "ERROR",
                    "error": "file not found",
                    "created_at": "2026-11-27T01:00:02Z",
                    "content": "read failed"
                }),
                json!({
                    "step_index": 3,
                    "type": "CHECKPOINT",
                    "created_at": "2026-11-27T01:00:03Z",
                    "content": "compacted"
                }),
                json!({
                    "step_index": 4,
                    "type": "PLANNER_RESPONSE",
                    "created_at": "2026-11-27T01:00:04Z",
                    "model": "gemini-4-neon-xhigh",
                    "content": "Here is the answer."
                }),
                json!({
                    "step_index": 5,
                    "type": "ERROR_MESSAGE",
                    "created_at": "2026-11-27T01:00:05Z",
                    "error": "stream interrupted"
                }),
            ],
            false,
        );

        let list = list_sessions(&cli_dir, &app_dir).unwrap();
        let locator = &list[0].rollout_path;
        let events = preview_range(locator, 0, 50).unwrap();
        assert_eq!(events.len(), 7);
        assert_eq!(events[0].role, "user");
        assert_eq!(events[0].text_summary, "check image\n[Image]");
        assert_eq!(
            events[0].raw["antigravity"]["media"][0]["path"],
            "C:/tmp/shot.png"
        );
        assert_eq!(events[1].role, "reasoning");
        assert_eq!(events[2].role, "tool_call");
        assert_eq!(
            events[2].raw["message"]["content"][0]["input"]["StartLine"],
            1
        );
        assert_eq!(events[3].role, "tool_result");
        assert_eq!(events[3].raw["message"]["content"][0]["is_error"], true);
        assert_eq!(
            events[3].raw["message"]["content"][0]["tool_use_id"],
            events[2].raw["message"]["content"][0]["id"]
        );
        assert_eq!(events[4].role, "meta");
        assert_eq!(events[4].text_summary, "compacted");
        assert_eq!(events[5].role, "assistant");
        assert_eq!(events[6].kind, "turn_error");

        let page = preview_range(locator, 2, 2).unwrap();
        assert_eq!(page.len(), 2);
        assert_eq!(page[0].role, "tool_call");
        assert_eq!(page[1].role, "tool_result");

        let prompts = preview_user_prompts(locator).unwrap();
        assert_eq!(prompts.prompts.len(), 1);
        assert_eq!(prompts.prompts[0].text, "check image");
        assert_eq!(
            prompts.prompts[0].response.as_ref().unwrap().text,
            "Here is the answer."
        );

        let meta = preview_meta(locator).unwrap();
        assert_eq!(meta.originator.as_deref(), Some("Antigravity CLI"));
        assert_eq!(meta.model_provider.as_deref(), Some("gemini-4-neon-xhigh"));
        assert_eq!(meta.source.as_deref(), Some("transcript_full.jsonl"));
    }

    #[test]
    fn skips_large_generic_lines_and_keeps_full_stats_scan() {
        let tmp = TestDir::new("large-generic-stats");
        let cli_dir = tmp.path().join("antigravity-cli");
        let app_dir = tmp.path().join("antigravity");
        let id = "cccccccc-cccc-cccc-cccc-cccccccccccc";
        let huge_output = "x".repeat(256 * 1024);
        let transcript = cli_dir
            .join("brain")
            .join(id)
            .join(".system_generated")
            .join("logs")
            .join("transcript_full.jsonl");
        fs::create_dir_all(transcript.parent().unwrap()).unwrap();
        let lines = [
            serde_json::to_string(&json!({
                "step_index": 0,
                "type": "USER_INPUT",
                "created_at": "2026-11-27T01:00:00Z",
                "content": "<USER_REQUEST>\nfast path\n</USER_REQUEST>"
            }))
            .unwrap(),
            serde_json::to_string(&json!({
                "step_index": 1,
                "type": "GENERIC",
                "created_at": "2026-11-27T01:00:01Z",
                "content": huge_output
            }))
            .unwrap(),
            serde_json::to_string(&json!({
                "step_index": 2,
                "type": "PLANNER_RESPONSE",
                "created_at": "2026-11-27T01:00:05Z",
                "model": "gemini-4-neon-xhigh",
                "input_tokens": 120,
                "cache_read_tokens": 30,
                "output_tokens": 50,
                "content": "done"
            }))
            .unwrap(),
        ];
        fs::write(&transcript, format!("{}\n", lines.join("\n"))).unwrap();

        let scanned = scan_transcript_file(&transcript, true).unwrap();
        assert_eq!(scanned.first_user_message, "fast path");
        assert_eq!(scanned.model.as_deref(), Some("gemini-4-neon-xhigh"));
        assert_eq!(scanned.tokens_used, 200);
        assert_eq!(
            scanned.created_at_ms,
            parse_timestamp_ms("2026-11-27T01:00:00Z").unwrap()
        );
        assert_eq!(
            scanned.last_event_ms,
            parse_timestamp_ms("2026-11-27T01:00:05Z").unwrap()
        );

        let stats_list = list_sessions_for_stats(&cli_dir, &app_dir).unwrap();
        assert_eq!(stats_list.len(), 1);
        assert_eq!(stats_list[0].tokens_used, 200);
        assert_eq!(stats_list[0].model.as_deref(), Some("gemini-4-neon-xhigh"));
    }

    #[test]
    fn head_scan_breaks_at_max_lines_for_subagent_without_user_input() {
        let tmp = TestDir::new("subagent-head-scan");
        let id = "dddddddd-dddd-dddd-dddd-dddddddddddd";
        let mut lines = vec![
            json!({
                "step_index": 0,
                "type": "SYSTEM_MESSAGE",
                "created_at": "2026-12-01T00:00:00Z",
                "content": "Inspect dashboard layout and report issues"
            }),
            json!({
                "step_index": 1,
                "type": "PLANNER_RESPONSE",
                "created_at": "2026-12-01T00:00:01Z",
                "model": "gemini-4-hydrogen-high",
                "input_tokens": 50
            }),
        ];
        for i in 2..50 {
            lines.push(json!({
                "step_index": i,
                "type": "GENERIC",
                "created_at": "2026-12-01T00:00:02Z",
                "content": "intermediate output"
            }));
        }
        lines.push(json!({
            "step_index": 50,
            "type": "PLANNER_RESPONSE",
            "created_at": "2026-12-01T00:05:00Z",
            "model": "gemini-4-late-model",
            "input_tokens": 999
        }));
        let transcript = write_transcript(tmp.path(), id, &lines, false);

        let head = scan_transcript_file(&transcript, false).unwrap();
        assert!(!head.complete);
        assert_eq!(head.model.as_deref(), Some("gemini-4-hydrogen-high"));
        assert_eq!(head.tokens_used, 0);
        assert!(head
            .first_system_message
            .contains("Inspect dashboard layout"));

        let full = scan_transcript_file(&transcript, true).unwrap();
        assert!(full.complete);
        assert_eq!(full.model.as_deref(), Some("gemini-4-late-model"));
        assert_eq!(full.tokens_used, 1049);
    }

    #[test]
    fn preserves_json_string_tool_args_planner_errors_and_media_attachments() {
        let tmp = TestDir::new("args-errors-media");
        let cli_dir = tmp.path().join("antigravity-cli");
        let app_dir = tmp.path().join("antigravity");
        let id = "eeeeeeee-eeee-eeee-eeee-eeeeeeeeeeee";
        let pkg_json = r#"{"name":"cc-sessions","version":"0.7.7"}"#;
        let full_path = write_transcript(
            &cli_dir,
            id,
            &[
                json!({
                    "step_index": 0,
                    "type": "SYSTEM_MESSAGE",
                    "created_at": "2026-12-01T00:00:00Z",
                    "content": "System instructions",
                    "media": [
                        {"mime_type": "image/png", "uri": "C:/tmp/sys.png"},
                        {"mime_type": "video/mp4", "uri": "C:/tmp/demo.mp4"}
                    ]
                }),
                json!({
                    "step_index": 1,
                    "type": "USER_INPUT",
                    "created_at": "2026-12-01T00:00:01Z",
                    "content": "<USER_REQUEST>\nwrite package.json\n</USER_REQUEST>",
                    "media": [{"mime_type": "application/pdf", "uri": "C:/tmp/spec.pdf"}]
                }),
                json!({
                    "step_index": 2,
                    "type": "PLANNER_RESPONSE",
                    "created_at": "2026-12-01T00:00:02Z",
                    "model": "gemini-4-neon-xhigh",
                    "input_tokens": 300,
                    "tool_calls": [
                        {"name": "write_file", "args": {"Path": "/work/package.json", "Content": pkg_json}},
                        {"name": "edit_file", "args": {"Path": "/work/package.json", "Target": pkg_json, "Replacement": r#"{"name":"updated"}"#}}
                    ],
                    "status": "ERROR",
                    "error": "rate limit exceeded"
                }),
                json!({
                    "step_index": 3,
                    "type": "GENERIC",
                    "created_at": "2026-12-01T00:00:03Z",
                    "content": "screenshot captured",
                    "media": [
                        {"mime_type": "image/webp", "uri": "C:/tmp/shot.webp"},
                        {"mime_type": "application/zip", "uri": "C:/tmp/archive.zip"}
                    ]
                }),
            ],
            false,
        );
        // Also create compact transcript.jsonl sibling and verify meta scan prefers it
        let compact_path = write_transcript(
            &cli_dir,
            id,
            &[
                json!({"step_index": 0, "type": "USER_INPUT", "created_at": "2026-12-01T00:00:01Z", "content": "write package.json"}),
                json!({"step_index": 1, "type": "PLANNER_RESPONSE", "created_at": "2026-12-01T00:00:02Z", "model": "gemini-4-neon-xhigh", "input_tokens": 300}),
            ],
            true,
        );
        assert_eq!(resolve_meta_transcript_path(&full_path), compact_path);

        let list = list_sessions(&cli_dir, &app_dir).unwrap();
        let events = preview_range(&list[0].rollout_path, 0, 50).unwrap();

        // Event 0: SYSTEM_MESSAGE with image content block, antigravity.media, and non-image marker
        assert_eq!(events[0].role, "meta");
        assert_eq!(events[0].kind, "system_message");
        assert_eq!(events[0].raw["message"]["role"], "system");
        assert!(events[0].raw["content"]
            .as_str()
            .unwrap()
            .contains("[附件: video/mp4 · demo.mp4]"));
        assert_eq!(
            events[0].raw["antigravity"]["media"][0]["path"],
            "C:/tmp/sys.png"
        );
        assert_eq!(events[0].raw["message"]["content"][1]["type"], "image");

        // Event 1: USER_INPUT with PDF attachment marker
        assert_eq!(events[1].role, "user");
        assert!(events[1].raw["message"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("[附件: application/pdf · spec.pdf]"));

        // Event 2 & 3: write_file.Content & edit_file.Target stay strings (not parsed into objects)
        assert_eq!(
            events[2].raw["message"]["content"][0]["input"]["Content"],
            Value::String(pkg_json.into())
        );
        assert_eq!(
            events[3].raw["message"]["content"][0]["input"]["Target"],
            Value::String(pkg_json.into())
        );

        // Event 4: PLANNER_RESPONSE.error emitted as turn_error
        assert_eq!(events[4].kind, "turn_error");
        assert_eq!(events[4].raw["error"], "rate limit exceeded");

        // Event 5: GENERIC tool_result retains image in antigravity.media and zip marker
        assert_eq!(events[5].role, "tool_result");
        assert_eq!(
            events[5].raw["antigravity"]["media"][0]["path"],
            "C:/tmp/shot.webp"
        );
        assert!(events[5].raw["message"]["content"][0]["content"]
            .as_str()
            .unwrap()
            .contains("[附件: application/zip · archive.zip]"));
    }

    #[test]
    fn handles_go_zero_time_source_columns_and_subagent_fallback_titles() {
        assert!(parse_timestamp_ms("0001-01-01 00:00:00+00:00").is_none());
        assert!(parse_timestamp_ms("1970-01-01T00:00:00Z").is_none());

        let tmp = TestDir::new("source-and-subagent-title");
        let cli_dir = tmp.path().join("empty-cli");
        let app_dir = tmp.path().join("antigravity");
        fs::create_dir_all(&app_dir).unwrap();

        let cli_in_app_db_id = "12121212-1212-1212-1212-121212121212";
        let subagent_id = "34343434-3434-3434-3434-343434343434";

        write_transcript(
            &app_dir,
            cli_in_app_db_id,
            &[json!({
                "step_index": 0,
                "type": "USER_INPUT",
                "created_at": "2026-12-01T01:00:00Z",
                "content": "cli session synced in app db"
            })],
            false,
        );
        write_transcript(
            &app_dir,
            subagent_id,
            &[json!({
                "step_index": 0,
                "type": "SYSTEM_MESSAGE",
                "created_at": "2026-12-01T02:00:00Z",
                "content": "<SYSTEM_MESSAGE>\nVerify mobile drawer layout\nSecond detail line"
            })],
            false,
        );

        let conn = Connection::open(app_dir.join("conversation_summaries.db")).unwrap();
        conn.execute(
            "CREATE TABLE conversation_summaries (
                conversation_id TEXT PRIMARY KEY,
                title TEXT NOT NULL DEFAULT '',
                preview TEXT NOT NULL DEFAULT '',
                step_count INTEGER NOT NULL DEFAULT 0,
                last_modified_time DATETIME NOT NULL,
                last_user_input_time DATETIME NOT NULL DEFAULT '',
                workspace_uris TEXT NOT NULL DEFAULT '',
                parent_conversation_id TEXT NOT NULL DEFAULT '',
                agent_name TEXT NOT NULL DEFAULT '',
                source TEXT NOT NULL DEFAULT '',
                app_data_dir TEXT NOT NULL DEFAULT ''
            )",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO conversation_summaries VALUES (?1, 'CLI via App DB', '', 3, '2026-12-01 01:00:00+00:00', '2026-12-01 01:00:00+00:00', '[\"file:///tmp/p\"]', '', '', 'CORTEX_TRAJECTORY_SOURCE_CLI', 'antigravity-cli')",
            [cli_in_app_db_id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO conversation_summaries VALUES (?1, '', '', 7, '2026-12-01 02:00:00+00:00', '0001-01-01 00:00:00+00:00', '[\"file:///tmp/p\"]', ?2, 'browser', '', 'antigravity')",
            [subagent_id, cli_in_app_db_id],
        )
        .unwrap();
        drop(conn);

        // Even though cli_dir does not exist, app_dir sessions load cleanly
        let list = list_sessions(&cli_dir, &app_dir).unwrap();
        assert_eq!(list.len(), 2);

        let cli_item = list.iter().find(|s| s.id == cli_in_app_db_id).unwrap();
        assert_eq!(cli_item.source.as_deref(), Some("cli"));
        assert_eq!(
            cli_item.resume_command,
            format!("agy --resume {cli_in_app_db_id}")
        );
        assert_eq!(cli_item.logs_count, 3);

        let sub = list.iter().find(|s| s.id == subagent_id).unwrap();
        assert_eq!(
            sub.source.as_deref(),
            Some(format!("parent:{cli_in_app_db_id}").as_str())
        );
        assert_eq!(sub.agent_nickname.as_deref(), Some("browser"));
        assert_eq!(sub.title, "browser: Verify mobile drawer layout");
        assert_eq!(sub.resume_command, "");
        assert!(sub.updated_at > 0);
    }

    #[test]
    fn cleans_system_message_boilerplate_and_swarm_prefixes_for_subagent_titles() {
        let tmp = TestDir::new("subagent-boilerplate-cleanup");
        let cli_dir = tmp.path().join("empty-cli");
        let app_dir = tmp.path().join("antigravity");
        fs::create_dir_all(&app_dir).unwrap();

        let parent_id = "10101010-1010-1010-1010-101010101010";
        let swarm_worker_id = "20202020-2020-2020-2020-202020202020";
        let browser_worker_id = "30303030-3030-3030-3030-303030303030";
        let ping_only_id = "40404040-4040-4040-4040-404040404040";

        write_transcript(
            &app_dir,
            parent_id,
            &[json!({
                "step_index": 0,
                "type": "USER_INPUT",
                "created_at": "2026-12-15T02:00:00Z",
                "content": "主会话任务"
            })],
            false,
        );
        // Swarm worker: line 0 is pure [swarm] ping, line 1 carries the real assignment brief
        write_transcript(
            &app_dir,
            swarm_worker_id,
            &[
                json!({
                    "step_index": 0,
                    "type": "SYSTEM_MESSAGE",
                    "created_at": "2026-12-15T02:01:55Z",
                    "content": "The following is a <SYSTEM_MESSAGE> not actually sent by the user. It is provided by the system as important information to pay attention to.\n\n<SYSTEM_MESSAGE>\n[Message] timestamp=2026-12-15T02:01:55Z sender=system priority=MESSAGE_PRIORITY_HIGH content=[swarm] new board message #25\n</SYSTEM_MESSAGE>"
                }),
                json!({
                    "step_index": 1,
                    "type": "SYSTEM_MESSAGE",
                    "created_at": "2026-12-15T02:01:55Z",
                    "content": "The following is a <SYSTEM_MESSAGE> not actually sent by the user. It is provided by the system as important information to pay attention to.\n\n<SYSTEM_MESSAGE>\n[Message] timestamp=2026-12-15T02:01:55Z sender=parent priority=MESSAGE_PRIORITY_HIGH content=You have just started. Your assignment (recorded on the board as #25 for @integrator-verifier):\n\n@integrator-verifier 你是集成与全量验证负责人，请按顺序合入提交。\n</SYSTEM_MESSAGE>"
                }),
            ],
            false,
        );
        // Regular subagent: direct [Message] ... content=<task>
        write_transcript(
            &app_dir,
            browser_worker_id,
            &[json!({
                "step_index": 0,
                "type": "SYSTEM_MESSAGE",
                "created_at": "2026-12-15T03:01:30Z",
                "content": "The following is a <SYSTEM_MESSAGE> not actually sent by the user. It is provided by the system as important information to pay attention to.\n\n<SYSTEM_MESSAGE>\n[Message] timestamp=2026-12-15T03:01:30Z sender=parent priority=MESSAGE_PRIORITY_HIGH content=Perform a thorough visual walkthrough of the WebUI\n</SYSTEM_MESSAGE>"
            })],
            false,
        );
        // Ping-only subagent: should fall back cleanly to agent_name without [swarm] noise
        write_transcript(
            &app_dir,
            ping_only_id,
            &[json!({
                "step_index": 0,
                "type": "SYSTEM_MESSAGE",
                "created_at": "2026-12-15T03:02:00Z",
                "content": "The following is a <SYSTEM_MESSAGE> not actually sent by the user.\n<SYSTEM_MESSAGE>\n[Message] timestamp=2026-12-15T03:02:00Z sender=system content=[swarm] new board message #9\n</SYSTEM_MESSAGE>"
            })],
            false,
        );

        let conn = Connection::open(app_dir.join("conversation_summaries.db")).unwrap();
        conn.execute(
            "CREATE TABLE conversation_summaries (
                conversation_id TEXT PRIMARY KEY,
                title TEXT NOT NULL DEFAULT '',
                preview TEXT NOT NULL DEFAULT '',
                step_count INTEGER NOT NULL DEFAULT 0,
                last_modified_time DATETIME NOT NULL,
                last_user_input_time DATETIME NOT NULL DEFAULT '',
                workspace_uris TEXT NOT NULL DEFAULT '',
                parent_conversation_id TEXT NOT NULL DEFAULT '',
                agent_name TEXT NOT NULL DEFAULT '',
                source TEXT NOT NULL DEFAULT '',
                app_data_dir TEXT NOT NULL DEFAULT ''
            )",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO conversation_summaries VALUES (?1, 'Main Session', '', 5, '2026-12-15 02:00:00+00:00', '', '[\"file:///tmp/p\"]', '', '', '', 'antigravity')",
            [parent_id],
        )
        .unwrap();
        for (id, agent) in [
            (swarm_worker_id, "integrator-verifier"),
            (browser_worker_id, "browser"),
            (ping_only_id, "idle-worker"),
        ] {
            conn.execute(
                "INSERT INTO conversation_summaries VALUES (?1, '', '', 3, '2026-12-15 03:05:00+00:00', '', '[\"file:///tmp/p\"]', ?2, ?3, '', 'antigravity')",
                [id, parent_id, agent],
            )
            .unwrap();
        }
        drop(conn);

        let list = list_sessions(&cli_dir, &app_dir).unwrap();
        let swarm_item = list.iter().find(|s| s.id == swarm_worker_id).unwrap();
        assert_eq!(
            swarm_item.title,
            "integrator-verifier: 你是集成与全量验证负责人，请按顺序合入提交。"
        );
        let browser_item = list.iter().find(|s| s.id == browser_worker_id).unwrap();
        assert_eq!(
            browser_item.title,
            "browser: Perform a thorough visual walkthrough of the WebUI"
        );
        let ping_item = list.iter().find(|s| s.id == ping_only_id).unwrap();
        assert_eq!(ping_item.title, "idle-worker");
    }

    #[test]
    fn paged_preview_range_matches_full_stream_across_checkpoints() {
        let tmp = TestDir::new("paged-checkpoints");
        let id = "56565656-5656-5656-5656-565656565656";
        let mut lines = Vec::new();
        for turn in 0..120 {
            lines.push(json!({
                "step_index": turn * 3,
                "type": "USER_INPUT",
                "created_at": "2026-12-01T00:00:00Z",
                "content": format!("turn {turn}")
            }));
            lines.push(json!({
                "step_index": turn * 3 + 1,
                "type": "PLANNER_RESPONSE",
                "created_at": "2026-12-01T00:00:01Z",
                "thinking": format!("think {turn}"),
                "content": format!("reply {turn}"),
                "tool_calls": [{"name": "read_file", "args": {"Path": "/tmp/x"}}]
            }));
            lines.push(json!({
                "step_index": turn * 3 + 2,
                "type": "GENERIC",
                "created_at": "2026-12-01T00:00:02Z",
                "content": format!("output {turn}")
            }));
        }
        let transcript = write_transcript(tmp.path(), id, &lines, false);
        let locator = encode_locator(&SessionLocator {
            store: "app".into(),
            root: tmp.path().to_string_lossy().into_owned(),
            transcript: transcript.to_string_lossy().into_owned(),
            session: id.into(),
        })
        .unwrap();

        let full = load_preview_events_from_locator(&locator).unwrap();
        assert_eq!(full.len(), 600); // 120 * (user + thinking + text + tool_call + tool_result)

        for page_size in [13usize, 137usize] {
            let mut collected = Vec::new();
            let mut offset = 0;
            loop {
                let page = preview_range(&locator, offset, page_size).unwrap();
                if page.is_empty() {
                    break;
                }
                offset += page.len();
                collected.extend(page);
            }
            assert_eq!(collected.len(), full.len());
            for (got, expected) in collected.iter().zip(full.iter()) {
                assert_eq!(got.index, expected.index);
                assert_eq!(got.role, expected.role);
                assert_eq!(got.kind, expected.kind);
                assert_eq!(got.raw, expected.raw);
            }
        }
    }

    #[test]
    fn validate_single_dir_and_plain_transcript_locator_work_independently() {
        let tmp = TestDir::new("single-dir-validate");
        let missing = tmp.path().join("does-not-exist");
        assert_eq!(validate_single_dir(&missing).unwrap(), (false, false, 0));

        let empty = tmp.path().join("empty");
        fs::create_dir_all(&empty).unwrap();
        assert_eq!(validate_single_dir(&empty).unwrap(), (false, false, 0));

        let store = tmp.path().join("store");
        let id = "78787878-7878-7878-7878-787878787878";
        let transcript = write_transcript(
            &store,
            id,
            &[
                json!({"step_index": 0, "type": "USER_INPUT", "created_at": "2026-12-01T00:00:00Z", "content": "hi"}),
            ],
            false,
        );
        assert_eq!(validate_single_dir(&store).unwrap(), (true, false, 1));

        // Direct transcript path decoding
        let decoded = decode_locator(&transcript.to_string_lossy()).unwrap();
        assert_eq!(decoded.session, id);
        let encoded = encode_locator(&decoded).unwrap();
        let reveal_path = decode_locator_path_for_reveal(&encoded).unwrap();
        assert_eq!(reveal_path, store.join("brain").join(id));
    }
}
