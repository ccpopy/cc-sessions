use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use rusqlite::{params, OptionalExtension};

use crate::atomic_file;
use crate::error::{ensure_not_cancelled, AppError, AppResult};
use crate::family;
use crate::history;
use crate::logs_db;
use crate::models::{
    ArchiveOrigin, DeleteResult, DeleteTarget, MoveSessionCwdReport, ProjectGroup, ProviderDirs,
    SessionSummary,
};
use crate::paths;
use crate::provenance;
use crate::state_db;

pub(crate) mod codex_delete;

#[cfg(test)]
pub(crate) use codex_delete::delete_codex_artifacts;
use codex_delete::delete_codex_artifacts_batch_with_family_store;

fn provider_or_codex(provider: Option<String>) -> String {
    provider.unwrap_or_else(|| "codex".to_string())
}

/// Codex App 的显式会话名以新版 threads.name 为准；没有显式名称时，活跃会话
/// 再以 session_index.jsonl 的 thread_name 为准。
///
/// state_5.sqlite 的 threads.title 可能仍停留在首条用户消息，即使 Codex App 已经
/// 为会话生成了简短标题。索引不是核心数据库，单行损坏时跳过该行并回退数据库
/// 标题，避免因为可选缓存损坏导致整个会话列表不可用。
fn read_session_index_titles(
    codex_dir: &Path,
    cancel: Option<&AtomicBool>,
) -> AppResult<HashMap<String, String>> {
    let path = paths::session_index_path(codex_dir);
    let mut titles = HashMap::new();
    ensure_not_cancelled(cancel)?;
    if !path.is_file() {
        return Ok(titles);
    }

    for line in BufReader::new(File::open(path)?).lines() {
        ensure_not_cancelled(cancel)?;
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&line) else {
            continue;
        };
        let Some(id) = value
            .get("id")
            .or_else(|| value.get("session_id"))
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
        else {
            continue;
        };
        let Some(thread_name) = value
            .get("thread_name")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|title| !title.is_empty())
        else {
            continue;
        };
        // 如果存在重复记录，后出现的记录代表较新的标题。
        titles.insert(id.to_string(), thread_name.to_string());
    }
    Ok(titles)
}

/// 返回 Codex 当前对外展示的会话标题：显式 name 优先，活跃索引其次，title 兜底。
pub(crate) fn codex_display_title(codex_dir: &Path, id: &str) -> AppResult<Option<String>> {
    let index_title = read_session_index_titles(codex_dir, None)?.remove(id);
    if !paths::state_db_path(codex_dir)?.is_file() {
        return Ok(index_title);
    }
    let state = state_db::open_ro(codex_dir)?;
    let has_name = crate::repair::threads_table_columns(&state)?
        .iter()
        .any(|column| column == "name");
    let name_column = if has_name { "COALESCE(name,'')" } else { "''" };
    let sql = format!(
        "SELECT COALESCE(title,''), {name_column}, COALESCE(first_user_message,''), COALESCE(archived,0)
         FROM threads WHERE id = ?1"
    );
    let row = state
        .query_row(&sql, [id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i64>(3)?,
            ))
        })
        .optional()?;
    Ok(match row {
        Some((database_title, database_name, first_user_message, archived)) => {
            Some(select_codex_title(
                index_title.as_deref(),
                &database_name,
                database_title,
                &first_user_message,
                archived != 0,
            ))
        }
        None => index_title,
    })
}

fn select_codex_title(
    index_title: Option<&str>,
    database_name: &str,
    database_title: String,
    first_user_message: &str,
    archived: bool,
) -> String {
    if !database_name.trim().is_empty() {
        return database_name.to_string();
    }
    if archived {
        return database_title;
    }

    let database_trimmed = database_title.trim();
    let first_trimmed = first_user_message.trim();
    let index_is_prompt_only = index_title.is_some_and(|title| title.trim() == first_trimmed);
    if !database_trimmed.is_empty() && database_trimmed != first_trimmed && index_is_prompt_only {
        // 旧版互转会把生成标题写入 threads，却把首条提问写入 session_index。
        // 只在这个明确特征下恢复数据库标题，其他活跃会话仍以官方索引为准。
        return database_title;
    }

    index_title.map(String::from).unwrap_or(database_title)
}

fn codex_activity_time_sql(columns: &[String]) -> String {
    let mut sources = Vec::new();
    for (column, multiplier) in [
        ("recency_at_ms", 1),
        ("recency_at", 1000),
        ("updated_at_ms", 1),
    ] {
        if columns.iter().any(|name| name == column) {
            sources.push(format!(
                "CASE WHEN {column} > 0 THEN {column} * {multiplier} END"
            ));
        }
    }
    sources.push("updated_at * 1000".into());
    sources.push("0".into());
    format!("COALESCE({})", sources.join(", "))
}

fn query_summaries(
    codex_dir: &Path,
    where_clause: &str,
    params: &[&dyn rusqlite::ToSql],
    cancel: Option<&AtomicBool>,
) -> AppResult<Vec<SessionSummary>> {
    ensure_not_cancelled(cancel)?;
    let state = state_db::open_ro(codex_dir)?;
    let logs_conn = cancel
        .is_none()
        .then(|| logs_db::open_ro(codex_dir).ok())
        .flatten();
    let index_titles = read_session_index_titles(codex_dir, cancel)?;
    ensure_not_cancelled(cancel)?;
    let columns = crate::repair::threads_table_columns(&state)?;
    let has_name = columns.iter().any(|column| column == "name");
    let name_column = if has_name { "COALESCE(name,'')" } else { "''" };
    let activity_column = codex_activity_time_sql(&columns);

    let sql = format!(
        "SELECT id, rollout_path, cwd, COALESCE(title,''), {name_column}, COALESCE(first_user_message,''), model, reasoning_effort,
                COALESCE(tokens_used,0), created_at, updated_at, COALESCE(archived,0),
                git_branch, source, agent_nickname, agent_role, {activity_column} AS activity_at_ms
         FROM threads
         {where_clause}
         ORDER BY activity_at_ms DESC, id DESC"
    );
    let mut stmt = state.prepare(&sql)?;
    let mut rows = stmt.query(params)?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        ensure_not_cancelled(cancel)?;
        let id: String = row.get(0)?;
        let rollout_path_raw: String = row.get(1)?;
        let cwd_raw: String = row.get(2)?;
        let database_title: String = row.get(3)?;
        let database_name: String = row.get(4)?;
        let first_user_message: String = row.get(5)?;
        let model: Option<String> = row.get(6)?;
        let reasoning_effort: Option<String> = row.get(7)?;
        let tokens_used: i64 = row.get(8)?;
        let created_at: i64 = row.get(9)?;
        let updated_at: i64 = row.get(10)?;
        let archived: i64 = row.get(11)?;
        let git_branch: Option<String> = row.get(12)?;
        let source: Option<String> = row.get(13)?;
        let agent_nickname: Option<String> = row.get(14)?;
        let agent_role: Option<String> = row.get(15)?;
        let activity_at_ms: i64 = row.get(16)?;

        let recorded = paths::host_path_from_codex_record(codex_dir, &rollout_path_raw);
        let rollout_path = crate::rollout_io::resolve(&recorded)
            .unwrap_or(recorded)
            .to_string_lossy()
            .into_owned();
        let cwd = paths::host_path_string_from_codex_record(codex_dir, &cwd_raw);
        let cwd_display = paths::basename_display(&cwd);
        let rollout_bytes = fs::metadata(&rollout_path).map(|m| m.len()).unwrap_or(0);
        let resume_command = crate::fs_ops::session_resume_command("codex", &id);
        let title = select_codex_title(
            index_titles.get(&id).map(String::as_str),
            &database_name,
            database_title,
            &first_user_message,
            archived != 0,
        );
        out.push(SessionSummary {
            provider: "codex".into(),
            id,
            resume_command,
            rollout_path,
            cwd,
            cwd_display,
            title,
            first_user_message,
            model,
            reasoning_effort,
            source,
            agent_nickname,
            agent_role,
            conversion_origin: None,
            tokens_used,
            created_at,
            updated_at,
            activity_at_ms: Some(activity_at_ms),
            archived: archived != 0,
            git_branch,
            rollout_bytes,
            logs_count: 0,
            has_backup: false,
        });
    }

    // 补充 logs_count（批量预查，避免 N+1）
    // NOTE: 在 SQL 层过滤 NULL / 空 thread_id，避免 `r.get::<_, String>(0)` 在 NULL 上报
    // "Invalid column type Null"。某些历史数据里 logs.thread_id 存在 NULL 值。
    for s in out.iter_mut() {
        ensure_not_cancelled(cancel)?;
        if s.tokens_used <= 0 {
            s.tokens_used = rollout_token_total(&s.rollout_path, cancel)?;
        }
    }
    if let Some(conn) = logs_conn {
        ensure_not_cancelled(cancel)?;
        let mut counts: HashMap<String, i64> = HashMap::new();
        let mut stmt = conn.prepare(
            "SELECT thread_id, COUNT(*) FROM logs \
             WHERE thread_id IS NOT NULL AND thread_id != '' \
             GROUP BY thread_id",
        )?;
        let iter = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
        for it in iter {
            ensure_not_cancelled(cancel)?;
            let (id, count) = it?;
            counts.insert(id, count);
        }
        for s in out.iter_mut() {
            if let Some(c) = counts.get(&s.id) {
                s.logs_count = *c;
            }
        }
    }
    Ok(out)
}

fn rollout_token_total(rollout_path: &str, cancel: Option<&AtomicBool>) -> AppResult<i64> {
    let cleaned = paths::strip_verbatim(rollout_path);
    let result = match cancel {
        Some(cancel) => {
            crate::rollout::read_rollout_token_total_cancellable(Path::new(&cleaned), cancel)
        }
        None => crate::rollout::read_rollout_token_total(Path::new(&cleaned)),
    };
    match result {
        Err(AppError::Cancelled) => Err(AppError::Cancelled),
        Ok(total) => Ok(total),
        Err(_) => Ok(0),
    }
}

pub fn list_sessions(
    provider: Option<String>,
    codex_dir: String,
    claude_dir: Option<String>,
) -> AppResult<Vec<SessionSummary>> {
    list_sessions_with_dirs(
        provider,
        ProviderDirs {
            codex_dir,
            claude_dir,
            ..ProviderDirs::default()
        },
    )
}

pub fn list_sessions_with_opencode(
    provider: Option<String>,
    codex_dir: String,
    claude_dir: Option<String>,
    opencode_dir: Option<String>,
) -> AppResult<Vec<SessionSummary>> {
    list_sessions_with_dirs(
        provider,
        ProviderDirs {
            codex_dir,
            claude_dir,
            opencode_dir,
            ..ProviderDirs::default()
        },
    )
}

pub fn list_sessions_with_dirs(
    provider: Option<String>,
    dirs: ProviderDirs,
) -> AppResult<Vec<SessionSummary>> {
    list_sessions_impl(provider, dirs, None)
}

pub fn list_sessions_cancellable(
    provider: Option<String>,
    codex_dir: String,
    claude_dir: Option<String>,
    cancel: &AtomicBool,
) -> AppResult<Vec<SessionSummary>> {
    list_sessions_impl(
        provider,
        ProviderDirs {
            codex_dir,
            claude_dir,
            ..ProviderDirs::default()
        },
        Some(cancel),
    )
}

pub fn list_sessions_cancellable_with_dirs(
    provider: Option<String>,
    dirs: ProviderDirs,
    cancel: &AtomicBool,
) -> AppResult<Vec<SessionSummary>> {
    list_sessions_impl(provider, dirs, Some(cancel))
}

fn list_sessions_impl(
    provider: Option<String>,
    dirs: ProviderDirs,
    cancel: Option<&AtomicBool>,
) -> AppResult<Vec<SessionSummary>> {
    let _measurement = crate::operation_metrics::Measurement::for_source(
        "session_list",
        provider.as_deref().unwrap_or("codex"),
    );
    ensure_not_cancelled(cancel)?;
    let codex = dirs.codex_path();
    let result = match provider_or_codex(provider).as_str() {
        "codex" => {
            let mut list = query_summaries(&codex, "", &[], cancel)?;
            ensure_not_cancelled(cancel)?;
            // 官方 Codex app 归档会把 rollout 移到 archived_sessions/；
            // threads 记录缺失或漂移时，从归档目录补扫，保证归档会话可见。
            let extra = supplement_archived_summaries(&codex, &list, cancel)?;
            if !extra.is_empty() {
                list.extend(extra);
            }
            list.sort_by(SessionSummary::compare_activity_desc);
            ensure_not_cancelled(cancel)?;
            provenance::annotate_sessions(&codex, &mut list);
            Ok(list)
        }
        "claude" => {
            let p = dirs.claude_path();
            let mut list = match cancel {
                Some(cancel) => crate::claude_sessions::scan_sessions_cancellable(&p, cancel)?,
                None => crate::claude_sessions::scan_sessions(&p)?,
            };
            ensure_not_cancelled(cancel)?;
            provenance::annotate_sessions(&codex, &mut list);
            Ok(list)
        }
        "opencode" => {
            let mut list = crate::opencode_sessions::list_sessions(&dirs.opencode_path())?;
            provenance::annotate_sessions(&codex, &mut list);
            Ok(list)
        }
        "cursor" => {
            let mut list = crate::cursor_sessions::list_sessions(
                &dirs.cursor_path(),
                &dirs.cursor_agent_path(),
            )?;
            ensure_not_cancelled(cancel)?;
            provenance::annotate_sessions(&codex, &mut list);
            Ok(list)
        }
        "antigravity" => {
            let mut list = crate::antigravity_sessions::list_sessions(
                &dirs.antigravity_path(),
                &dirs.antigravity_app_path(),
            )?;
            ensure_not_cancelled(cancel)?;
            provenance::annotate_sessions(&codex, &mut list);
            Ok(list)
        }
        other => Err(AppError::Other(format!("不支持的 provider: {other}"))),
    };
    if let Ok(sessions) = &result {
        _measurement.response(sessions);
    }
    result
}

/// 扫描 archived_sessions/ 下 threads 表没有覆盖的 rollout，合成归档态摘要。
fn supplement_archived_summaries(
    codex_dir: &Path,
    existing: &[SessionSummary],
    cancel: Option<&AtomicBool>,
) -> AppResult<Vec<SessionSummary>> {
    let known_names: std::collections::HashSet<String> = existing
        .iter()
        .filter_map(|s| {
            crate::rollout_io::plain_file_name(Path::new(&s.rollout_path)).map(str::to_owned)
        })
        .collect();
    let mut out = Vec::new();
    let archived_rollouts = match cancel {
        Some(cancel) => crate::family::scan_archived_rollouts_cancellable(codex_dir, cancel)?,
        None => crate::family::scan_archived_rollouts(codex_dir)?,
    };
    for p in archived_rollouts {
        ensure_not_cancelled(cancel)?;
        let Some(name) = crate::rollout_io::plain_file_name(&p) else {
            continue;
        };
        if known_names.contains(name) {
            continue;
        }
        let brief = match cancel {
            Some(cancel) => crate::repair::read_rollout_brief_cancellable(codex_dir, &p, cancel)?,
            None => crate::repair::read_rollout_brief(codex_dir, &p)?,
        };
        let Some(brief) = brief else {
            continue;
        };
        if existing.iter().any(|s| s.id == brief.id) {
            continue;
        }
        let cwd = brief.cwd.clone().unwrap_or_default();
        let cwd_display = paths::basename_display(&cwd);
        let title: String = brief.first_user_message.chars().take(80).collect();
        out.push(SessionSummary {
            provider: "codex".into(),
            resume_command: crate::fs_ops::session_resume_command("codex", &brief.id),
            id: brief.id.clone(),
            rollout_path: p.to_string_lossy().into_owned(),
            cwd,
            cwd_display,
            title,
            first_user_message: brief.first_user_message.clone(),
            model: brief.model.clone(),
            reasoning_effort: brief.reasoning_effort.clone(),
            source: brief.source.clone(),
            agent_nickname: None,
            agent_role: None,
            conversion_origin: None,
            tokens_used: brief.tokens_used,
            created_at: brief.created_at_ms / 1000,
            updated_at: brief.updated_at_ms / 1000,
            activity_at_ms: (brief.updated_at_ms > 0).then_some(brief.updated_at_ms),
            archived: true,
            git_branch: None,
            rollout_bytes: fs::metadata(&p)?.len(),
            logs_count: 0,
            has_backup: false,
        });
    }
    Ok(out)
}

pub fn group_sessions_by_project(
    provider: Option<String>,
    codex_dir: String,
    claude_dir: Option<String>,
) -> AppResult<Vec<ProjectGroup>> {
    group_sessions_by_project_with_dirs(
        provider,
        ProviderDirs {
            codex_dir,
            claude_dir,
            ..ProviderDirs::default()
        },
    )
}

pub fn group_sessions_by_project_with_dirs(
    provider: Option<String>,
    dirs: ProviderDirs,
) -> AppResult<Vec<ProjectGroup>> {
    let list = list_sessions_with_dirs(provider, dirs)?;
    let mut groups: HashMap<String, ProjectGroup> = HashMap::new();
    for s in list {
        let key = s.cwd.clone();
        let disp = s.cwd_display.clone();
        let tokens = s.tokens_used;
        let updated = s.updated_at;
        let g = groups.entry(key.clone()).or_insert(ProjectGroup {
            cwd: key,
            cwd_display: disp,
            sessions: Vec::new(),
            latest_updated_at: 0,
            latest_activity_at_ms: 0,
            total_tokens: 0,
        });
        g.latest_updated_at = g.latest_updated_at.max(updated);
        g.latest_activity_at_ms = g.latest_activity_at_ms.max(s.last_activity_at_ms());
        g.total_tokens += tokens;
        g.sessions.push(s);
    }
    let mut out: Vec<ProjectGroup> = groups.into_values().collect();
    out.sort_by_key(|g| std::cmp::Reverse(g.latest_activity_at_ms));
    Ok(out)
}

pub fn search_sessions(
    provider: Option<String>,
    codex_dir: String,
    claude_dir: Option<String>,
    query: String,
) -> AppResult<Vec<SessionSummary>> {
    search_sessions_with_dirs(
        provider,
        ProviderDirs {
            codex_dir,
            claude_dir,
            ..ProviderDirs::default()
        },
        query,
    )
}

pub fn search_sessions_with_dirs(
    provider: Option<String>,
    dirs: ProviderDirs,
    query: String,
) -> AppResult<Vec<SessionSummary>> {
    let q = query.trim();
    if q.is_empty() {
        return list_sessions_with_dirs(provider, dirs);
    }
    let all = list_sessions_with_dirs(provider, dirs)?;
    let low = q.to_lowercase();

    // 前缀/过滤：id: cwd: model: archived:
    let (key, val) = if let Some((k, v)) = q.split_once(':') {
        let key = k.trim().to_lowercase();
        if matches!(key.as_str(), "id" | "cwd" | "model" | "archived") {
            (Some(key), v.trim().to_lowercase())
        } else {
            (None, low.clone())
        }
    } else {
        (None, low.clone())
    };

    let hits: Vec<SessionSummary> = all
        .into_iter()
        .filter(|s| match key.as_deref() {
            Some("id") => s.id.to_lowercase().starts_with(&val),
            Some("cwd") => s.cwd.to_lowercase().contains(&val),
            Some("model") => s
                .model
                .as_deref()
                .map(|m| m.to_lowercase().contains(&val))
                .unwrap_or(false),
            Some("archived") => {
                let truthy = matches!(val.as_str(), "true" | "1" | "yes" | "on");
                s.archived == truthy
            }
            _ => {
                let id_hit = {
                    let hex_like = val.chars().all(|c| c.is_ascii_hexdigit() || c == '-');
                    hex_like && val.len() >= 4 && s.id.to_lowercase().starts_with(&val)
                };
                id_hit
                    || s.title.to_lowercase().contains(&val)
                    || s.first_user_message.to_lowercase().contains(&val)
                    || s.source
                        .as_deref()
                        .map(|x| x.to_lowercase().contains(&val))
                        .unwrap_or(false)
                    || s.agent_nickname
                        .as_deref()
                        .map(|x| x.to_lowercase().contains(&val))
                        .unwrap_or(false)
                    || s.agent_role
                        .as_deref()
                        .map(|x| x.to_lowercase().contains(&val))
                        .unwrap_or(false)
                    || s.conversion_origin
                        .as_ref()
                        .map(|origin| origin.source_provider.to_lowercase().contains(&val))
                        .unwrap_or(false)
                    || s.cwd.to_lowercase().contains(&val)
            }
        })
        .collect();
    Ok(hits)
}

pub fn session_is_subagent(session: &SessionSummary) -> bool {
    crate::repair::is_subagent_source(session.source.as_deref())
        || session
            .agent_nickname
            .as_deref()
            .is_some_and(|v| !v.trim().is_empty())
        || session
            .agent_role
            .as_deref()
            .is_some_and(|v| !v.trim().is_empty())
}

/// 按官方 Codex app 的归档语义执行：
/// - 归档：rollout 移入 `archived_sessions/`，threads 行 `archived=1`、
///   `archived_at` 置时间、`rollout_path` 指向新位置，并从 session_index 移除；
/// - 取消归档：rollout 按文件名日期移回 `sessions/YYYY/MM/DD/`，threads 行
///   复位，并补回 session_index 行。
pub fn set_archived_with_lock(
    provider: Option<String>,
    codex_dir: String,
    id: String,
    v: bool,
    lock: &family::FamilyLock,
) -> AppResult<()> {
    set_archived_with_dirs(provider, ProviderDirs::new(codex_dir), id, v, lock)
}

pub fn set_archived_with_dirs(
    provider: Option<String>,
    dirs: ProviderDirs,
    id: String,
    v: bool,
    lock: &family::FamilyLock,
) -> AppResult<()> {
    set_archived_with_locator(provider, dirs, id, None, v, lock)
}

pub fn set_archived_with_locator(
    provider: Option<String>,
    dirs: ProviderDirs,
    id: String,
    rollout_path: Option<String>,
    v: bool,
    lock: &family::FamilyLock,
) -> AppResult<()> {
    let provider = provider_or_codex(provider);
    if provider == "antigravity" {
        use crate::antigravity_sessions::metadata::{update, Change};
        return update(
            &dirs,
            &id,
            rollout_path.as_deref(),
            Change::Archived(v),
            lock,
        );
    }
    let roots = if provider == "cursor" {
        vec![dirs.cursor_path(), dirs.cursor_agent_path()]
    } else {
        vec![dirs.provider_path(&provider)?]
    };
    family::with_roots(lock, &roots, |_| match provider.as_str() {
        "codex" => set_archived_codex_locked(dirs.codex_dir, id, v),
        "opencode" => crate::opencode_sessions::set_archived(&dirs.opencode_path(), &id, v),
        "cursor" => crate::cursor_mutate::set_archived(&dirs, &id, v),
        "claude" => Err(AppError::Other("Claude 会话不支持归档".into())),
        other => Err(AppError::Other(format!("不支持的 provider: {other}"))),
    })
}

/// 重命名会话：新版写 threads.name，同时兼容更新旧版 threads.title。
///
/// 同一家族的全部分支一起改名——provider 切换会产生新 id，只改当前分支的话，
/// 切换后名称又会退回首条消息（用户反馈 #8）。返回实际更新的 threads 行数。
pub fn rename_session_with_lock(
    provider: Option<String>,
    codex_dir: String,
    id: String,
    title: String,
    lock: &family::FamilyLock,
) -> AppResult<u32> {
    rename_session_with_dirs(
        provider,
        ProviderDirs::new(codex_dir),
        id,
        None,
        title,
        lock,
    )
}

pub fn rename_session_with_dirs(
    provider: Option<String>,
    dirs: ProviderDirs,
    id: String,
    rollout_path: Option<String>,
    title: String,
    lock: &family::FamilyLock,
) -> AppResult<u32> {
    let provider = provider_or_codex(provider);
    let codex_dir = dirs.codex_dir.clone();
    if provider == "opencode" {
        return family::with_lock(lock, &dirs.opencode_path(), |_guard| {
            crate::opencode_sessions::rename_session(&dirs.opencode_path(), &id, &title)
        });
    }
    if provider == "cursor" {
        return family::with_roots(
            lock,
            &[dirs.cursor_path(), dirs.cursor_agent_path()],
            |_guard| crate::cursor_mutate::rename_session(&dirs, &id, &title),
        );
    }
    if provider == "claude" {
        let claude = dirs.claude_path();
        return family::with_lock(lock, &claude, |_guard| {
            crate::claude_transfer::rename_session(&claude, &id, rollout_path.as_deref(), &title)
        });
    }
    if !matches!(provider.as_str(), "codex" | "antigravity") {
        return Err(AppError::Other(format!("不支持的 provider: {provider}")));
    }
    let title = title.trim().to_string();
    if title.is_empty() {
        return Err(AppError::Other("会话名称不能为空".into()));
    }
    if title.chars().count() > 120 {
        return Err(AppError::Other("会话名称过长（最多 120 个字符）".into()));
    }
    if provider == "antigravity" {
        use crate::antigravity_sessions::metadata::{update, Change};
        update(
            &dirs,
            &id,
            rollout_path.as_deref(),
            Change::Title(&title),
            lock,
        )?;
        return Ok(1);
    }
    family::with_lock(lock, &PathBuf::from(&codex_dir), |_guard| {
        rename_session_locked(codex_dir, id, title)
    })
}

fn rename_session_locked(codex_dir: String, id: String, title: String) -> AppResult<u32> {
    let codex = PathBuf::from(&codex_dir);
    if !paths::state_db_path(&codex)?.is_file() {
        return Err(AppError::InvalidCodexDir(format!(
            "state_5.sqlite 不存在，无法重命名会话: {}",
            paths::state_db_path(&codex)?.to_string_lossy()
        )));
    }

    let mut store = family::load(&codex)?;
    let mut ids: Vec<String> = vec![id.clone()];
    let family_id = store.index.get(&id).cloned();
    if let Some(family_id) = family_id.as_ref() {
        if let Some(family) = store.families.get(family_id) {
            ids = family.chain.iter().map(|b| b.id.clone()).collect();
            if !ids.iter().any(|x| x == &id) {
                ids.push(id.clone());
            }
        }
    }

    let state = state_db::open(&codex)?;
    let has_name = crate::repair::threads_table_columns(&state)?
        .iter()
        .any(|column| column == "name");
    let now = chrono::Utc::now().timestamp();
    let mut renamed = 0u32;
    for sid in &ids {
        // 只更新 updated_at（秒），新 schema 的触发器会自动同步 updated_at_ms。
        // bump updated_at 是为了让官方 App 的水位线增量同步能拉到这次改名，
        // 否则要重启 App 才能看到新名字。
        let sql = if has_name {
            "UPDATE threads SET title = ?1, name = ?1, updated_at = ?2 WHERE id = ?3"
        } else {
            "UPDATE threads SET title = ?1, updated_at = ?2 WHERE id = ?3"
        };
        renamed += state.execute(sql, params![title, now, sid])? as u32;
    }
    if renamed == 0 {
        return Err(AppError::NotFound(format!("threads 中未找到会话 {id}")));
    }

    // session_index.jsonl：仅刷新已有条目的 thread_name（不给归档会话补条目）。
    let index_ids = crate::repair::read_session_index_ids(&codex)?;
    for sid in &ids {
        if index_ids.contains(sid) {
            crate::repair::append_index_line(&codex, sid, &title, Path::new(""))?;
        }
    }

    if let Some(family_id) = family_id {
        if let Some(family) = store.families.get_mut(&family_id) {
            family.title = title.clone();
            family.updated_at = chrono::Utc::now().to_rfc3339();
            family::save(&codex, &store)?;
        }
    }
    Ok(renamed)
}

// ========================= 移动工作目录 (move session cwd) =========================

fn rewrite_rollout_cwd(path: &Path, session_id: &str, new_cwd: &str) -> AppResult<bool> {
    crate::codex_rollout_cwd::rewrite_effective_cwd(path, session_id, new_cwd)
}

fn resolve_family_ids_for_move(
    store: &mut crate::models::FamilyStore,
    id: &str,
) -> AppResult<(Option<String>, Vec<String>)> {
    let family_id = family::resolve_family_id_for_mutation(store, id)?;
    let ids = match family_id.as_ref() {
        Some(family_id) => store
            .families
            .get(family_id)
            .ok_or_else(|| AppError::NotFound(format!("family: {family_id}")))?
            .chain
            .iter()
            .map(|branch| branch.id.clone())
            .collect(),
        None => vec![id.to_string()],
    };
    Ok((family_id, ids))
}

/// 定位会话的 rollout 文件路径。
/// 优先 threads 记录，缺失/漂移时按文件名兜底。
fn locate_session_rollout(codex: &Path, id: &str) -> AppResult<PathBuf> {
    let state = state_db::open(codex)?;
    let db_path: Option<String> = match state.query_row(
        "SELECT rollout_path FROM threads WHERE id = ?",
        [id],
        |row| row.get(0),
    ) {
        Ok(path) => Some(path),
        Err(rusqlite::Error::QueryReturnedNoRows) => None,
        Err(error) => return Err(error.into()),
    };
    let mut current: Option<PathBuf> = db_path
        .as_ref()
        .map(|raw| {
            PathBuf::from(paths::strip_verbatim(
                &paths::host_path_string_from_codex_record(codex, raw),
            ))
        })
        .map(|path| crate::rollout_io::resolve(&path).unwrap_or(path))
        .filter(|p| p.is_file());
    let mut discovered = rollout_files_by_id(codex, id)?;
    if discovered.len() > 1 {
        return Err(AppError::Other(format!(
            "发现 {} 个同 ID Codex rollout，无法安全移动 cwd，请先修复重复文件: {id}",
            discovered.len()
        )));
    }
    if current.is_none() {
        current = discovered.pop();
    }
    let Some(current) = current else {
        return Err(AppError::NotFound(format!(
            "找不到会话 {id} 的 rollout 文件"
        )));
    };
    validate_codex_rollout_path(codex, &current, id)?;
    Ok(current)
}

fn normalize_move_target_cwd(codex: &Path, target_cwd: &str) -> AppResult<(PathBuf, String)> {
    if target_cwd.chars().any(char::is_control) {
        return Err(AppError::Path("工作目录路径不能包含控制字符".into()));
    }
    let host_path = paths::host_path_from_codex_record(codex, target_cwd);
    if !host_path.is_absolute() {
        return Err(AppError::Path(format!(
            "工作目录必须是绝对路径: {}",
            host_path.to_string_lossy()
        )));
    }
    let canonical = host_path.canonicalize().map_err(|error| {
        AppError::NotFound(format!(
            "工作目录不存在或无法访问: {} ({error})",
            host_path.to_string_lossy()
        ))
    })?;
    if !canonical.is_dir() {
        return Err(AppError::Path(format!(
            "目标工作目录不是文件夹: {}",
            canonical.to_string_lossy()
        )));
    }
    let record_path = paths::codex_record_path_from_host(codex, &canonical)?;
    Ok((canonical, record_path))
}

fn rollout_is_archived(codex: &Path, rollout: &Path) -> bool {
    let archived_root = PathBuf::from(paths::strip_verbatim(
        &paths::archived_sessions_dir(codex).to_string_lossy(),
    ));
    let rollout = PathBuf::from(paths::strip_verbatim(&rollout.to_string_lossy()));
    rollout.starts_with(archived_root)
}

/// 移动会话工作目录的核心逻辑（已持有锁）。
fn move_session_cwd_locked(
    codex_dir: String,
    id: String,
    target_cwd: String,
) -> AppResult<MoveSessionCwdReport> {
    move_session_cwd_locked_with_post_project_sync(codex_dir, id, target_cwd, || Ok(()))
}

fn sync_codex_desktop_project_assignments(
    codex: &Path,
    ids: &[String],
    host_cwd: &str,
) -> AppResult<(bool, Option<crate::codex_projects::StateMutationReceipt>)> {
    if crate::codex_projects::should_defer_desktop_state_mutation() {
        return Ok((false, None));
    }
    // The project helper reports whether it changed the JSON. The move report instead tells the
    // caller whether Desktop had initialized its state and accepted the sync; an already-correct
    // assignment is therefore still synchronized successfully.
    let desktop_state_initialized = crate::codex_projects::desktop_state_initialized(codex)?;
    let receipt =
        crate::codex_projects::sync_thread_project_assignments_with_receipt(codex, ids, host_cwd)?;
    Ok((
        desktop_state_initialized && !crate::codex_projects::should_defer_desktop_state_mutation(),
        receipt,
    ))
}

fn move_session_cwd_locked_with_post_project_sync(
    codex_dir: String,
    id: String,
    target_cwd: String,
    after_project_sync: impl FnOnce() -> AppResult<()>,
) -> AppResult<MoveSessionCwdReport> {
    let codex = PathBuf::from(&codex_dir);
    if !paths::state_db_path(&codex)?.is_file() {
        return Err(AppError::InvalidCodexDir(format!(
            "state_5.sqlite 不存在，无法移动工作目录: {}",
            paths::state_db_path(&codex)?.to_string_lossy()
        )));
    }

    let (target_host, target_record) = normalize_move_target_cwd(&codex, &target_cwd)?;
    let new_cwd = paths::strip_verbatim(&target_host.to_string_lossy());
    let mut store = family::load(&codex)?;
    let (family_id, ids) = resolve_family_ids_for_move(&mut store, &id)?;
    crate::codex_projects::validate_thread_project_assignments(&codex, &ids, &new_cwd)?;
    let mut rollouts = HashMap::new();
    let mut paginated_ids = HashSet::new();
    let mut old_cwd = String::new();
    for sid in &ids {
        let rollout = locate_session_rollout(&codex, sid)?;
        let rollout = crate::rollout_io::materialize_for_write(&rollout)?;
        if crate::logical_history::is_paginated(&rollout)? {
            paginated_ids.insert(sid.clone());
        }
        let current_cwd =
            crate::codex_rollout_cwd::read_effective_cwd(&rollout, sid)?.unwrap_or_default();
        if sid == &id {
            old_cwd = paths::host_path_string_from_codex_record(&codex, &current_cwd);
        }
        rollouts.insert(sid.clone(), rollout);
    }
    if !paginated_ids.is_empty() {
        ensure_no_history_base_children_for_move(&codex, &paginated_ids, &rollouts)?;
    }
    let activity = crate::codex_activity::SessionActivityGuard::observe(
        &codex,
        rollouts
            .iter()
            .map(|(id, path)| (id.clone(), vec![path.clone()]))
            .collect(),
    )?;
    store = family::load(&codex)?;
    family::resolve_family_id_for_mutation(&mut store, &id)?;
    let index_ids = crate::repair::read_session_index_ids(&codex)?;
    let state = state_db::open(&codex)?;
    let has_name = crate::repair::threads_table_columns(&state)?
        .iter()
        .any(|column| column == "name");
    let thread_name_sql = if has_name {
        "SELECT COALESCE(NULLIF(name,''), NULLIF(title,''), COALESCE(first_user_message,'')) FROM threads WHERE id = ?"
    } else {
        "SELECT COALESCE(NULLIF(title,''), COALESCE(first_user_message,'')) FROM threads WHERE id = ?"
    };
    let history = if !paginated_ids.is_empty() {
        codex_delete::attach_thread_history(&state, &paths::thread_history_db_path(&codex)?)?
    } else {
        &[]
    };
    let move_turn_metadata_attached = if !paginated_ids.is_empty() {
        attach_optional_move_turn_metadata_db(&codex, &state)?
    } else {
        false
    };
    let transaction =
        rusqlite::Transaction::new_unchecked(&state, rusqlite::TransactionBehavior::Immediate)?;
    let mut journal = crate::mutation_journal::MutationJournal::default();
    let mut rollout_rewritten = false;
    let mut paginated_rewritten_ids = Vec::new();
    let operation = (|| -> AppResult<(u32, bool)> {
        activity.ensure_unchanged()?;
        for sid in &ids {
            let rollout = rollouts
                .get(sid)
                .ok_or_else(|| AppError::NotFound(format!("rollout: {sid}")))?;
            let rewritten = journal.mutate_file(rollout, || {
                rewrite_rollout_cwd(rollout, sid, &target_record)
            })?;
            rollout_rewritten |= rewritten;
            if rewritten && paginated_ids.contains(sid) {
                paginated_rewritten_ids.push(sid.clone());
                if let Some(file_id) = codex_delete::rollout_filename_thread_id(rollout) {
                    if !paginated_rewritten_ids.contains(&file_id) {
                        paginated_rewritten_ids.push(file_id);
                    }
                }
            }
            if !crate::repair::upsert_thread_from_rollout(
                &codex,
                &transaction,
                rollout,
                rollout_is_archived(&codex, rollout),
            )? {
                return Err(AppError::InvalidCodexDir(format!(
                    "rollout 缺少有效 session_meta.id，无法同步 threads: {}",
                    rollout.to_string_lossy()
                )));
            }
        }

        // 原地改写 paginated rollout 的 cwd 会改变字节偏移，必须清理对应分页投影与 turn_metadata，
        // 让 Codex 官方投影器在下次加载时基于最新 JSONL 重建精确字节偏移与 items_revision。
        if !paginated_rewritten_ids.is_empty() {
            codex_delete::delete_thread_history_rows(
                &transaction,
                history,
                &paginated_rewritten_ids,
            )?;
            if move_turn_metadata_attached {
                invalidate_moved_turn_metadata(&transaction, &paginated_rewritten_ids)?;
            }
        }

        let now = chrono::Utc::now().timestamp();
        let mut threads_updated = 0u32;
        for sid in &ids {
            let updated = transaction.execute(
                "UPDATE threads SET cwd = ?1, updated_at = ?2 WHERE id = ?3",
                params![&target_record, now, sid],
            )? as u32;
            if updated == 0 {
                return Err(AppError::NotFound(format!("threads 中未找到会话 {sid}")));
            }
            threads_updated += updated;
        }

        let (desktop_project_synced, project_state_receipt) =
            sync_codex_desktop_project_assignments(&codex, &ids, &new_cwd)?;
        if let Some(receipt) = project_state_receipt {
            journal.register_project_state_receipt(receipt);
        }
        after_project_sync()?;

        if rollout_rewritten {
            if let Some(family_id) = family_id.as_ref() {
                let family = store
                    .families
                    .get_mut(family_id)
                    .ok_or_else(|| AppError::NotFound(format!("family: {family_id}")))?;
                for branch in &mut family.chain {
                    if matches!(branch.status, crate::models::BranchStatus::Archived) {
                        let rollout = rollouts
                            .get(&branch.id)
                            .ok_or_else(|| AppError::NotFound(format!("rollout: {}", branch.id)))?;
                        let (sha256, line_count) = family::compute_integrity(rollout)?;
                        branch.sha256 = Some(sha256);
                        branch.line_count = Some(line_count);
                    }
                }
                family.updated_at = chrono::Utc::now().to_rfc3339();
                let family_path = paths::family_store_path(&codex);
                journal.mutate_file(&family_path, || family::save(&codex, &store))?;
            }
        }

        if ids.iter().any(|sid| index_ids.contains(sid)) {
            let index_path = paths::session_index_path(&codex);
            journal.mutate_file(&index_path, || {
                for sid in &ids {
                    if !index_ids.contains(sid) {
                        continue;
                    }
                    let thread_name: String =
                        transaction.query_row(thread_name_sql, [sid], |row| row.get(0))?;
                    crate::repair::append_index_line(&codex, sid, &thread_name, Path::new(""))?;
                }
                Ok(())
            })?;
        }
        Ok((threads_updated, desktop_project_synced))
    })();

    let (threads_updated, desktop_project_synced) = match operation {
        Ok(result) => {
            crate::mutation_journal::commit_transaction_with_compensation(transaction, journal)?;
            result
        }
        Err(error) => {
            return Err(
                crate::mutation_journal::rollback_transaction_with_compensation(
                    transaction,
                    journal,
                    error,
                ),
            );
        }
    };

    let mut desktop_restart_required = crate::codex_projects::should_defer_desktop_state_mutation();
    if crate::codex_projects::sync_moved_thread_catalog_cwd(&codex, &ids, &new_cwd).is_err() {
        desktop_restart_required = true;
    }

    Ok(MoveSessionCwdReport {
        recovery_manifest: None,
        desktop_restart_required,
        old_cwd,
        new_cwd,
        threads_updated,
        rollout_rewritten,
        desktop_project_synced,
        artifacts_moved: 0,
        history_rows_updated: 0,
        target_project_id: None,
        requires_project_open: false,
    })
}

fn ensure_no_history_base_children_for_move(
    codex: &Path,
    paginated_ids: &HashSet<String>,
    rollouts: &HashMap<String, PathBuf>,
) -> AppResult<()> {
    let mut moved_thread_ids: HashSet<String> = paginated_ids.iter().cloned().collect();
    let mut moved_paths: HashSet<PathBuf> = HashSet::new();
    for sid in paginated_ids {
        if let Some(rollout) = rollouts.get(sid) {
            if let Ok(canonical) = rollout.canonicalize() {
                moved_paths.insert(canonical);
            }
            if let Some(file_id) = codex_delete::rollout_filename_thread_id(rollout) {
                moved_thread_ids.insert(file_id);
            }
        }
    }
    let mut candidates = family::scan_rollouts(codex)?;
    candidates.extend(family::scan_archived_rollouts(codex)?);
    for candidate in candidates {
        if candidate
            .canonicalize()
            .ok()
            .is_some_and(|c| moved_paths.contains(&c))
        {
            continue;
        }
        let Ok(meta) = family::read_physical_session_meta(&candidate) else {
            continue;
        };
        let payload = meta.get("payload").unwrap_or(&meta);
        let Some(base_id) = payload
            .get("history_base")
            .and_then(|base| base.get("thread_id"))
            .and_then(serde_json::Value::as_str)
        else {
            continue;
        };
        if moved_thread_ids.contains(base_id) {
            let child_id = payload
                .get("id")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("未知子分支");
            return Err(AppError::Other(format!(
                "无法移动工作目录：分页会话 {base_id} 的历史正被子分支 {child_id} 通过 history_base 引用，原地改写 rollout 会破坏子分支字节偏移。请保留原目录或在 Codex App 中调整项目归属"
            )));
        }
    }
    Ok(())
}

fn attach_optional_move_turn_metadata_db(
    codex: &Path,
    conn: &rusqlite::Connection,
) -> AppResult<bool> {
    let path = paths::turn_metadata_db_path(codex)?;
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    if !metadata.is_file() || crate::path_safety::metadata_is_link_or_reparse(&metadata) {
        return Err(AppError::Path(format!(
            "Codex turn metadata 数据库不是普通文件: {}",
            path.to_string_lossy()
        )));
    }
    conn.execute(
        "ATTACH DATABASE ?1 AS move_turn_metadata",
        [path.to_string_lossy().into_owned()],
    )?;
    let has_turns: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM move_turn_metadata.sqlite_schema WHERE type='table' AND name='turns')",
        [],
        |row| row.get(0),
    )?;
    Ok(has_turns)
}

fn invalidate_moved_turn_metadata(
    transaction: &rusqlite::Transaction<'_>,
    rollout_ids: &[String],
) -> AppResult<()> {
    let has_facts: bool = transaction
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM move_turn_metadata.sqlite_schema WHERE type='table' AND name='facts')",
            [],
            |row| row.get(0),
        )
        .unwrap_or(false);
    for rollout_id in rollout_ids {
        if has_facts {
            transaction.execute(
                "DELETE FROM move_turn_metadata.facts WHERE turn IN (SELECT id FROM move_turn_metadata.turns WHERE rollout = ?1)",
                [rollout_id],
            )?;
        }
        transaction.execute(
            "DELETE FROM move_turn_metadata.turns WHERE rollout = ?1",
            [rollout_id],
        )?;
    }
    Ok(())
}

/// 带锁的入口：校验 provider、校验路径、上锁后委托 move_session_cwd_locked。
pub fn move_session_cwd_with_lock(
    provider: Option<String>,
    codex_dir: String,
    id: String,
    target_cwd: String,
    lock: &family::FamilyLock,
) -> AppResult<MoveSessionCwdReport> {
    move_session_cwd_with_provider_dirs(provider, codex_dir, None, None, id, None, target_cwd, lock)
}

pub fn move_session_cwd_with_provider_dirs(
    provider: Option<String>,
    codex_dir: String,
    claude_dir: Option<String>,
    opencode_dir: Option<String>,
    id: String,
    rollout_path: Option<String>,
    target_cwd: String,
    lock: &family::FamilyLock,
) -> AppResult<MoveSessionCwdReport> {
    move_session_cwd_with_provider_dirs_and_options(
        provider,
        codex_dir,
        claude_dir,
        opencode_dir,
        id,
        rollout_path,
        target_cwd,
        false,
        lock,
    )
}

pub fn move_session_cwd_with_provider_dirs_and_options(
    provider: Option<String>,
    codex_dir: String,
    claude_dir: Option<String>,
    opencode_dir: Option<String>,
    id: String,
    rollout_path: Option<String>,
    target_cwd: String,
    preserve_claude_path_case: bool,
    lock: &family::FamilyLock,
) -> AppResult<MoveSessionCwdReport> {
    let target_cwd = target_cwd.trim().to_string();
    if target_cwd.is_empty() {
        return Err(AppError::Other("工作目录路径不能为空".into()));
    }
    if target_cwd.chars().count() > 1024 {
        return Err(AppError::Other(
            "工作目录路径过长（最多 1024 个字符）".into(),
        ));
    }
    match provider_or_codex(provider).as_str() {
        "codex" => family::with_lock(lock, &PathBuf::from(&codex_dir), |_guard| {
            move_session_cwd_locked(codex_dir, id, target_cwd)
        }),
        "claude" => {
            let claude = PathBuf::from(
                claude_dir
                    .unwrap_or_else(|| paths::default_claude_dir().to_string_lossy().into_owned()),
            );
            family::with_lock(lock, &claude, |_guard| {
                crate::claude_transfer::move_session_cwd_with_options(
                    &claude,
                    &id,
                    rollout_path.as_deref(),
                    &target_cwd,
                    preserve_claude_path_case,
                )
            })
        }
        "opencode" => {
            let data_dir =
                PathBuf::from(opencode_dir.unwrap_or_else(|| {
                    paths::default_opencode_dir().to_string_lossy().into_owned()
                }));
            family::with_lock(lock, &data_dir, |_guard| {
                crate::opencode_transfer::move_session_cwd(&data_dir, &id, &target_cwd)
            })
        }
        "antigravity" => Err(AppError::Other("Antigravity 会话不支持移动工作目录".into())),
        other => Err(AppError::Other(format!("不支持的 provider: {other}"))),
    }
}

fn set_archived_codex_locked(codex_dir: String, id: String, v: bool) -> AppResult<()> {
    let codex = PathBuf::from(&codex_dir);
    let mut family_store = family::load(&codex)?;
    // Validate the bidirectional mapping before moving any file.
    let mut family_id = family::resolve_family_id_for_mutation(&mut family_store, &id)?;
    let state = state_db::open(&codex)?;

    // 1) 定位当前 rollout 文件：优先 threads 记录，缺失/漂移时按文件名兜底
    let db_path: Option<String> = match state.query_row(
        "SELECT rollout_path FROM threads WHERE id = ?",
        [&id],
        |row| row.get(0),
    ) {
        Ok(path) => Some(path),
        Err(rusqlite::Error::QueryReturnedNoRows) => None,
        Err(error) => return Err(error.into()),
    };
    let mut current: Option<PathBuf> = db_path
        .as_ref()
        .map(|raw| {
            PathBuf::from(paths::strip_verbatim(
                &paths::host_path_string_from_codex_record(&codex, raw),
            ))
        })
        .map(|path| crate::rollout_io::resolve(&path).unwrap_or(path))
        .filter(|p| p.is_file());
    let mut discovered = rollout_files_by_id(&codex, &id)?;
    if discovered.len() > 1 {
        return Err(AppError::Other(format!(
            "发现 {} 个同 ID Codex rollout，无法安全归档，请先修复重复文件: {id}",
            discovered.len()
        )));
    }
    if current.is_none() {
        current = discovered.pop();
    }
    let Some(current) = current else {
        return Err(AppError::NotFound(format!(
            "找不到会话 {id} 的 rollout 文件"
        )));
    };
    validate_codex_rollout_path(&codex, &current, &id)?;
    // A stale compressed sibling would reappear in sessions/ after moving the plain file.
    // Retire it under the same native lock used by write preparation before archiving.
    let current = if !crate::rollout_io::is_compressed(&current)
        && current.with_extension("jsonl.zst").try_exists()?
    {
        let prepared = crate::rollout_io::materialize_for_write(&current)?;
        family_store = family::load(&codex)?;
        family_id = family::resolve_family_id_for_mutation(&mut family_store, &id)?;
        prepared
    } else {
        current
    };
    let Some(file_name) = current.file_name().map(|n| n.to_os_string()) else {
        return Err(AppError::Other("rollout 路径缺少文件名".into()));
    };

    let activity = crate::codex_activity::SessionActivityGuard::observe(
        &codex,
        vec![(id.clone(), vec![current.clone()])],
    )?;
    // 2) 移动文件到目标位置
    let target = if v {
        paths::archived_sessions_dir(&codex).join(&file_name)
    } else {
        let (y, m, d) = active_rollout_date(&current, &file_name.to_string_lossy());
        paths::sessions_dir(&codex)
            .join(y)
            .join(m)
            .join(d)
            .join(&file_name)
    };
    activity.ensure_unchanged()?;
    if current != target {
        if target.exists() {
            return Err(AppError::Other(format!(
                "目标位置已存在同名文件，取消操作: {}",
                target.to_string_lossy()
            )));
        }
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::rename(&current, &target)?;
        // 归档后尽量清理空的 YYYY/MM/DD 目录
        if v {
            if let Some(day) = current.parent() {
                let _ = fs::remove_dir(day);
                if let Some(month) = day.parent() {
                    let _ = fs::remove_dir(month);
                    if let Some(year) = month.parent() {
                        let _ = fs::remove_dir(year);
                    }
                }
            }
        }
    }

    // 3) threads 行更新；记录缺失时尝试从 rollout 重建
    let now = chrono::Utc::now().timestamp();
    let target_str = target.to_string_lossy().into_owned();
    let updated = state.execute(
        "UPDATE threads SET archived = ?1, archived_at = CASE WHEN ?1 = 1 THEN ?2 ELSE NULL END, rollout_path = ?3 WHERE id = ?4",
        params![if v { 1 } else { 0 }, now, target_str, id],
    )?;
    if updated == 0 {
        if !crate::repair::upsert_thread_from_rollout(&codex, &state, &target, v)? {
            return Err(AppError::Other(format!(
                "无法从 rollout 重建会话 {id} 的 threads 记录"
            )));
        }
    }

    // 4) session_index 维护：归档移除、取消归档补回（官方索引只含活跃会话）
    let index_path = paths::session_index_path(&codex);
    if v {
        if index_path.exists() {
            filter_index_file(&index_path, &id)?;
        }
    } else {
        let has_name = crate::repair::threads_table_columns(&state)?
            .iter()
            .any(|column| column == "name");
        let thread_name_sql = if has_name {
            "SELECT COALESCE(NULLIF(name,''), NULLIF(title,''), COALESCE(first_user_message,'')) FROM threads WHERE id = ?"
        } else {
            "SELECT COALESCE(NULLIF(title,''), COALESCE(first_user_message,'')) FROM threads WHERE id = ?"
        };
        let thread_name: String = state
            .query_row(thread_name_sql, [&id], |r| r.get(0))
            .unwrap_or_default();
        crate::repair::append_index_line(&codex, &id, &thread_name, &target)?;
    }
    let sha256 = if let Some(family_id) = family_id {
        let family = family_store
            .families
            .get_mut(&family_id)
            .expect("validated family");
        let sha256 = family::record_manual_archive(family, &codex, &id, v, &target)?;
        reconcile_family_active_after_archive_toggle(
            &mut family_store,
            &codex,
            &state,
            &family_id,
        )?;
        family::save(&codex, &family_store)?;
        sha256
    } else {
        None
    };

    // 5) 归档来源账本：手动归档/取消归档是权威的 Manual 来源（D13）。
    //    既有代码没有 MutationJournal，因此放在所有文件/数据库写入成功之后，
    //    ledger 失败不会影响主流程已完成的状态，用户重试即可补齐。
    if v {
        crate::archive_ledger::record(
            &codex,
            &id,
            ArchiveOrigin::Manual,
            Some(now),
            Some(target_str),
            sha256,
        )?;
    } else {
        crate::archive_ledger::remove(&codex, &id)?;
    }
    Ok(())
}

struct UsableFamilyBranch {
    id: String,
    provider: String,
    activity_at_ms: i64,
    created_at: i64,
}

/// 每次手工归档后，都按正常列表的选择规则同步 family active_id，避免默认卡片
/// 与分支面板互相矛盾（Issue #21）。整个 family 都被归档时没有可用候选，保留
/// 原 active_id，确保取消归档仍可恢复原分支。
fn reconcile_family_active_after_archive_toggle(
    store: &mut crate::models::FamilyStore,
    codex_dir: &Path,
    state: &rusqlite::Connection,
    family_id: &str,
) -> AppResult<()> {
    let family = &store.families[family_id];
    let branches = family
        .chain
        .iter()
        .map(|branch| (branch.id.clone(), branch.provider.clone()))
        .collect::<Vec<_>>();
    let usable = load_usable_family_branches(codex_dir, state, &branches)?;
    let current_provider = crate::repair::read_current_provider_export(codex_dir).ok();
    if let Some(representative) =
        select_usable_family_representative(&usable, current_provider.as_deref(), &family.active_id)
    {
        if representative.id != family.active_id {
            family::set_active(store, family_id, &representative.id)?;
        }
    }
    Ok(())
}

fn load_usable_family_branches(
    codex_dir: &Path,
    state: &rusqlite::Connection,
    branches: &[(String, String)],
) -> AppResult<Vec<UsableFamilyBranch>> {
    let sessions_root = PathBuf::from(paths::strip_verbatim(
        &paths::sessions_dir(codex_dir).to_string_lossy(),
    ));
    let columns = crate::repair::threads_table_columns(state)?;
    let activity_column = codex_activity_time_sql(&columns);
    let sql = format!(
        "SELECT rollout_path, COALESCE(archived,0), {activity_column}, COALESCE(created_at,0)
         FROM threads WHERE id = ?1"
    );
    let mut usable = Vec::new();
    for (branch_id, provider) in branches {
        let row: Option<(Option<String>, i64, i64, i64)> = state
            .query_row(&sql, [&branch_id], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })
            .optional()?;
        let Some((Some(raw_path), archived, activity_at_ms, created_at)) = row else {
            continue;
        };
        if archived != 0 {
            continue;
        }
        let raw_rollout = PathBuf::from(paths::strip_verbatim(
            &paths::host_path_string_from_codex_record(codex_dir, &raw_path),
        ));
        let rollout = crate::rollout_io::resolve(&raw_rollout).unwrap_or(raw_rollout);
        if !rollout.starts_with(&sessions_root) || !rollout.is_file() {
            continue;
        }
        usable.push(UsableFamilyBranch {
            id: branch_id.clone(),
            provider: provider.clone(),
            activity_at_ms,
            created_at,
        });
    }
    Ok(usable)
}

fn select_usable_family_representative<'a>(
    usable: &'a [UsableFamilyBranch],
    current_provider: Option<&str>,
    active_id: &str,
) -> Option<&'a UsableFamilyBranch> {
    let has_current_provider = current_provider.is_some_and(|current| {
        usable
            .iter()
            .any(|branch| branch.provider.as_str() == current)
    });
    let active_is_usable = usable.iter().any(|branch| branch.id == active_id);
    usable
        .iter()
        .filter(|branch| {
            if has_current_provider {
                current_provider
                    .as_deref()
                    .is_some_and(|current| branch.provider.as_str() == current)
            } else if active_is_usable {
                branch.id == active_id
            } else {
                true
            }
        })
        .max_by(|left, right| {
            left.activity_at_ms
                .cmp(&right.activity_at_ms)
                .then_with(|| (left.id == active_id).cmp(&(right.id == active_id)))
                .then_with(|| left.created_at.cmp(&right.created_at))
                // 与前端列表一致：其余字段相同时，较小的 id 优先。
                .then_with(|| right.id.cmp(&left.id))
        })
}

/// 从 rollout 文件名（rollout-YYYY-MM-DDTHH-MM-SS-<uuid>.jsonl）推导归属日期；
/// 文件名不规范时回退到 session_meta 时间戳，再回退到文件修改时间。
pub(crate) fn active_rollout_date(current: &Path, file_name: &str) -> (String, String, String) {
    if let Some(rest) = file_name.strip_prefix("rollout-") {
        let b = rest.as_bytes();
        let digits = |range: std::ops::Range<usize>| b[range].iter().all(|c| c.is_ascii_digit());
        if b.len() >= 10
            && digits(0..4)
            && b[4] == b'-'
            && digits(5..7)
            && b[7] == b'-'
            && digits(8..10)
        {
            return (
                rest[0..4].to_string(),
                rest[5..7].to_string(),
                rest[8..10].to_string(),
            );
        }
    }
    if let Ok(meta) = crate::family::read_session_meta(current) {
        let ts = meta
            .get("timestamp")
            .and_then(serde_json::Value::as_str)
            .or_else(|| {
                meta.get("payload")
                    .and_then(|p| p.get("timestamp"))
                    .and_then(serde_json::Value::as_str)
            })
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok());
        if let Some(dt) = ts {
            return (
                dt.format("%Y").to_string(),
                dt.format("%m").to_string(),
                dt.format("%d").to_string(),
            );
        }
    }
    let dt: chrono::DateTime<chrono::Utc> = fs::metadata(current)
        .and_then(|m| m.modified())
        .map(chrono::DateTime::<chrono::Utc>::from)
        .unwrap_or_else(|_| chrono::Utc::now());
    (
        dt.format("%Y").to_string(),
        dt.format("%m").to_string(),
        dt.format("%d").to_string(),
    )
}

/// 在 sessions/ 与 archived_sessions/ 中按文件名末尾的会话 uuid 精确查找 rollout。
fn rollout_files_by_id(codex_dir: &Path, id: &str) -> AppResult<Vec<PathBuf>> {
    if id.trim().is_empty() {
        return Ok(Vec::new());
    }
    let expected_suffix = format!("-{id}.jsonl");
    let mut matches = Vec::new();
    for root in [
        paths::archived_sessions_dir(codex_dir),
        paths::sessions_dir(codex_dir),
    ] {
        let root_metadata = match fs::symlink_metadata(&root) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        if !root_metadata.is_dir()
            || crate::path_safety::metadata_is_link_or_reparse(&root_metadata)
        {
            return Err(AppError::Path(format!(
                "Codex rollout 根路径不是普通目录或属于链接/junction: {}",
                root.to_string_lossy()
            )));
        }
        for entry in walkdir::WalkDir::new(&root).follow_links(false) {
            let entry = entry.map_err(|error| {
                AppError::Other(format!(
                    "扫描 Codex rollout 失败 {}: {error}",
                    root.to_string_lossy()
                ))
            })?;
            let metadata = fs::symlink_metadata(entry.path())?;
            if crate::path_safety::metadata_is_link_or_reparse(&metadata) {
                return Err(AppError::Path(format!(
                    "Codex rollout 目录包含链接/junction，已拒绝扫描: {}",
                    entry.path().to_string_lossy()
                )));
            }
            if metadata.is_file()
                && crate::rollout_io::discover_transcript(entry.path())
                && crate::rollout_io::plain_file_name(entry.path())
                    .is_some_and(|name| name.ends_with(&expected_suffix))
            {
                matches.push(entry.path().to_path_buf());
            }
        }
    }
    matches.sort();
    matches.dedup();
    Ok(matches)
}

pub fn delete_session_with_lock(
    provider: Option<String>,
    codex_dir: String,
    claude_dir: Option<String>,
    id: String,
    target: Option<DeleteTarget>,
    lock: &family::FamilyLock,
) -> AppResult<DeleteResult> {
    delete_session_with_dirs(
        provider,
        ProviderDirs {
            codex_dir,
            claude_dir,
            ..ProviderDirs::default()
        },
        id,
        target,
        lock,
    )
}

pub fn delete_session_with_dirs(
    provider: Option<String>,
    dirs: ProviderDirs,
    id: String,
    target: Option<DeleteTarget>,
    lock: &family::FamilyLock,
) -> AppResult<DeleteResult> {
    let target = match target {
        Some(target) if target.id != id => {
            return Err(AppError::Other(format!(
                "删除目标 ID 与请求 ID 不一致: 请求 {id}，目标 {}",
                target.id
            )))
        }
        Some(target) => target,
        None => DeleteTarget {
            id,
            rollout_path: None,
        },
    };
    let provider = provider_or_codex(provider);
    let roots = if provider == "cursor" {
        vec![dirs.cursor_path(), dirs.cursor_agent_path()]
    } else {
        vec![dirs.provider_path(&provider)?]
    };
    family::with_roots(lock, &roots, |_| match provider.as_str() {
        "codex" => delete_codex_targets_locked(&dirs.codex_path(), vec![target])?
            .pop()
            .ok_or_else(|| AppError::Other("Codex 删除未返回结果".to_string())),
        "claude" => delete_claude_targets(&dirs.claude_path(), vec![target])?
            .pop()
            .ok_or_else(|| AppError::Other("Claude 删除未返回结果".to_string())),
        "opencode" => crate::opencode_sessions::delete_session(&dirs.opencode_path(), &target.id),
        "cursor" => crate::cursor_mutate::delete_session(&dirs, &target.id),
        "antigravity" => Err(AppError::Other("请在 Antigravity 原客户端删除会话".into())),
        other => Err(AppError::Other(format!("不支持的 provider: {other}"))),
    })
}

pub fn delete_sessions_with_lock(
    provider: Option<String>,
    codex_dir: String,
    claude_dir: Option<String>,
    ids: Vec<String>,
    targets: Option<Vec<DeleteTarget>>,
    lock: &family::FamilyLock,
) -> AppResult<Vec<DeleteResult>> {
    delete_sessions_with_dirs(
        provider,
        ProviderDirs {
            codex_dir,
            claude_dir,
            ..ProviderDirs::default()
        },
        ids,
        targets,
        lock,
    )
}

pub fn delete_sessions_with_dirs(
    provider: Option<String>,
    dirs: ProviderDirs,
    ids: Vec<String>,
    targets: Option<Vec<DeleteTarget>>,
    lock: &family::FamilyLock,
) -> AppResult<Vec<DeleteResult>> {
    let targets = match targets {
        Some(targets) => {
            if !ids.is_empty()
                && (ids.len() != targets.len()
                    || ids
                        .iter()
                        .zip(&targets)
                        .any(|(id, target)| id != &target.id))
            {
                return Err(AppError::Other(
                    "批量删除的 ids 与精确 targets 不一致，已拒绝执行".to_string(),
                ));
            }
            targets
        }
        None => ids
            .into_iter()
            .map(|id| DeleteTarget {
                id,
                rollout_path: None,
            })
            .collect(),
    };
    let provider = provider_or_codex(provider);
    let roots = if provider == "cursor" {
        vec![dirs.cursor_path(), dirs.cursor_agent_path()]
    } else {
        vec![dirs.provider_path(&provider)?]
    };
    family::with_roots(lock, &roots, |_| match provider.as_str() {
        "codex" => delete_codex_targets_locked(&dirs.codex_path(), targets),
        "claude" => delete_claude_targets(&dirs.claude_path(), targets),
        "opencode" => {
            let dir = dirs.opencode_path();
            Ok(targets
                .into_iter()
                .map(|target| {
                    crate::opencode_sessions::delete_session(&dir, &target.id)
                        .unwrap_or_else(|error| failed_delete_result(&target, error.to_string()))
                })
                .collect())
        }
        "cursor" => {
            // 逐个删：Cursor 在跑时守卫会让第一个就失败，逐条上报比整批中断清楚。
            Ok(targets
                .into_iter()
                .map(|target| {
                    crate::cursor_mutate::delete_session(&dirs, &target.id)
                        .unwrap_or_else(|error| failed_delete_result(&target, error.to_string()))
                })
                .collect())
        }
        "antigravity" => Err(AppError::Other("请在 Antigravity 原客户端删除会话".into())),
        other => Err(AppError::Other(format!("不支持的 provider: {other}"))),
    })
}

fn empty_delete_result(target: &DeleteTarget) -> DeleteResult {
    DeleteResult {
        id: target.id.clone(),
        rollout_path: target.rollout_path.clone(),
        threads_rows_deleted: 0,
        logs_rows_deleted: 0,
        history_rows_deleted: 0,
        rollout_deleted: false,
        rollout_missing: false,
        sidecar_deleted: false,
        tasks_deleted: false,
        file_history_deleted: false,
        shared_data_preserved: false,
        desktop_restart_required: false,
        ok: false,
        error: None,
    }
}

fn failed_delete_result(target: &DeleteTarget, error: String) -> DeleteResult {
    let mut result = empty_delete_result(target);
    result.error = Some(error);
    result
}

fn validate_delete_id(id: &str) -> AppResult<()> {
    let mut components = Path::new(id).components();
    let is_single_normal_component = matches!(
        (components.next(), components.next()),
        (Some(std::path::Component::Normal(value)), None) if value == id
    );
    if id.trim().is_empty()
        || !is_single_normal_component
        || id.contains('/')
        || id.contains('\\')
        || id.contains(':')
        || id.chars().any(char::is_control)
    {
        return Err(AppError::Path(format!(
            "会话 ID 不能包含路径或非法字符: {id:?}"
        )));
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum CodexDeletePlanKey {
    Family(String),
    Branch {
        family_id: String,
        branch_id: String,
    },
    Session(String),
}

fn delete_codex_targets_locked(
    codex_dir: &Path,
    targets: Vec<DeleteTarget>,
) -> AppResult<Vec<DeleteResult>> {
    let mut store = family::load(codex_dir)?;
    // Resolve every target before the first destructive write. A broken family/index mapping
    // must never leave a half-deleted logical conversation.
    let resolved = targets
        .iter()
        .map(|target| {
            validate_delete_id(&target.id)
                .and_then(|()| family::resolve_family_id_for_mutation(&mut store, &target.id))
                .map(|family_id| {
                    let is_active = family_id
                        .as_ref()
                        .is_some_and(|family_id| store.families[family_id].active_id == target.id);
                    (family_id, is_active)
                })
                .map_err(|error| error.to_string())
        })
        .collect::<Vec<_>>();
    // 同一批次只要选中了 family 的 active 分支，仍按用户确认的“整组删除”执行；
    // 这样 active + 历史分支混选时只进行一次物理删除，也保持输入结果顺序。
    let families_selected_for_full_delete = resolved
        .iter()
        .filter_map(|resolution| match resolution {
            Ok((Some(family_id), true)) => Some(family_id.clone()),
            _ => None,
        })
        .collect::<HashSet<_>>();
    let plans = targets
        .iter()
        .zip(resolved)
        .map(|(target, resolution)| {
            resolution.map(|(family_id, _)| match family_id {
                Some(family_id) if families_selected_for_full_delete.contains(&family_id) => {
                    CodexDeletePlanKey::Family(family_id)
                }
                Some(family_id) => CodexDeletePlanKey::Branch {
                    family_id,
                    branch_id: target.id.clone(),
                },
                None => CodexDeletePlanKey::Session(target.id.clone()),
            })
        })
        .collect::<Vec<_>>();

    let mut unique_keys = Vec::new();
    let mut seen_keys = HashSet::new();
    for key in plans.iter().filter_map(|plan| plan.as_ref().ok()) {
        if seen_keys.insert(key.clone()) {
            unique_keys.push(key.clone());
        }
    }

    let mut physical_ids = Vec::new();
    let mut seen_physical_ids = HashSet::new();
    let mut next_store = store.clone();
    let mut family_changed = false;
    for key in &unique_keys {
        match key {
            CodexDeletePlanKey::Family(family_id) => {
                for branch in &store.families[family_id].chain {
                    if seen_physical_ids.insert(branch.id.clone()) {
                        physical_ids.push(branch.id.clone());
                    }
                }
                family::remove_family(&mut next_store, family_id)?;
                family_changed = true;
            }
            CodexDeletePlanKey::Branch {
                family_id,
                branch_id,
            } => {
                if seen_physical_ids.insert(branch_id.clone()) {
                    physical_ids.push(branch_id.clone());
                }
                family::remove_validated_branch(&mut next_store, family_id, branch_id)?;
                family_changed = true;
            }
            CodexDeletePlanKey::Session(id) => {
                if seen_physical_ids.insert(id.clone()) {
                    physical_ids.push(id.clone());
                }
            }
        }
    }

    let batch = delete_codex_artifacts_batch_with_family_store(
        codex_dir,
        &physical_ids,
        family_changed.then_some(&next_store),
    );
    let mut executed = HashMap::<CodexDeletePlanKey, DeleteResult>::new();
    match batch {
        Ok(outcomes) => {
            let by_id = outcomes
                .into_iter()
                .map(|outcome| (outcome.id.clone(), outcome))
                .collect::<HashMap<_, _>>();
            for key in &unique_keys {
                let key_ids = match key {
                    CodexDeletePlanKey::Family(family_id) => store.families[family_id]
                        .chain
                        .iter()
                        .map(|branch| branch.id.clone())
                        .collect::<Vec<_>>(),
                    CodexDeletePlanKey::Branch { branch_id, .. }
                    | CodexDeletePlanKey::Session(branch_id) => vec![branch_id.clone()],
                };
                let target = DeleteTarget {
                    id: key_ids[0].clone(),
                    rollout_path: None,
                };
                let mut aggregate = empty_delete_result(&target);
                for branch_id in key_ids {
                    let result = by_id.get(&branch_id).cloned().ok_or_else(|| {
                        AppError::Other(format!("Codex 删除未返回会话 {branch_id} 的结果"))
                    })?;
                    merge_codex_delete_result(&mut aggregate, &branch_id, result);
                }
                aggregate.ok = aggregate.error.is_none();
                executed.insert(key.clone(), aggregate);
            }
        }
        Err(error) => {
            let message = error.to_string();
            for key in &unique_keys {
                let id = match key {
                    CodexDeletePlanKey::Family(family_id) => {
                        store.families[family_id].active_id.clone()
                    }
                    CodexDeletePlanKey::Branch { branch_id, .. }
                    | CodexDeletePlanKey::Session(branch_id) => branch_id.clone(),
                };
                executed.insert(
                    key.clone(),
                    failed_delete_result(
                        &DeleteTarget {
                            id,
                            rollout_path: None,
                        },
                        message.clone(),
                    ),
                );
            }
        }
    }

    let mut results = Vec::with_capacity(targets.len());
    for (target, plan) in targets.iter().zip(plans) {
        let mut result = match plan {
            Ok(key) => executed
                .get(&key)
                .cloned()
                .ok_or_else(|| AppError::Other("Codex 删除计划未产生结果".to_string()))?,
            Err(error) => failed_delete_result(target, error),
        };
        result.id.clone_from(&target.id);
        results.push(result);
    }
    Ok(results)
}

fn merge_codex_delete_result(target: &mut DeleteResult, branch_id: &str, source: DeleteResult) {
    if target.rollout_path.is_none() {
        target.rollout_path = source.rollout_path.clone();
    }
    target.threads_rows_deleted = target
        .threads_rows_deleted
        .saturating_add(source.threads_rows_deleted);
    target.logs_rows_deleted = target
        .logs_rows_deleted
        .saturating_add(source.logs_rows_deleted);
    target.history_rows_deleted = target
        .history_rows_deleted
        .saturating_add(source.history_rows_deleted);
    if source.rollout_deleted {
        target.rollout_deleted = true;
        target.rollout_missing = false;
    } else if source.rollout_missing && !target.rollout_deleted {
        target.rollout_missing = true;
    }
    target.desktop_restart_required |= source.desktop_restart_required;
    if let Some(error) = source.error {
        append_error(target, format!("分支 {branch_id}: {error}"));
    }
}

fn delete_claude_targets(
    claude_dir: &Path,
    targets: Vec<DeleteTarget>,
) -> AppResult<Vec<DeleteResult>> {
    let mut results = Vec::with_capacity(targets.len());
    let projects = paths::claude_projects_dir(claude_dir);
    for target in &targets {
        let mut result = empty_delete_result(target);
        if let Err(error) = validate_delete_id(&target.id) {
            append_error(&mut result, error.to_string());
            results.push(result);
            continue;
        }
        match resolve_claude_delete_target(&projects, target) {
            Ok(Some(jsonl)) => {
                result.rollout_path = Some(jsonl.to_string_lossy().into_owned());
                match fs::remove_file(&jsonl) {
                    Ok(()) => result.rollout_deleted = true,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        result.rollout_missing = true;
                    }
                    Err(error) => {
                        append_error(
                            &mut result,
                            format!(
                                "Claude 会话文件删除失败 {}: {error}",
                                jsonl.to_string_lossy()
                            ),
                        );
                    }
                }

                if result.rollout_deleted || result.rollout_missing {
                    cleanup_claude_sidecar(&projects, &jsonl, &mut result);
                }
            }
            Ok(None) => {
                result.rollout_missing = true;
                if let Some(raw_path) = target.rollout_path.as_deref() {
                    let jsonl = PathBuf::from(paths::strip_verbatim(raw_path));
                    cleanup_claude_sidecar(&projects, &jsonl, &mut result);
                }
            }
            Err(error) => append_error(&mut result, error.to_string()),
        }
        results.push(result);
    }

    // Deleting one imported duplicate must not erase history/tasks shared by another copy.
    let remaining_ids = match scan_claude_session_ids(&projects) {
        Ok(ids) => Some(ids),
        Err(error) => {
            for result in &mut results {
                if result.rollout_deleted || result.rollout_missing {
                    result.shared_data_preserved = true;
                    append_error(
                        result,
                        format!("无法确认是否仍有同 ID 会话副本，已保留共享数据: {error}"),
                    );
                }
            }
            None
        }
    };

    let mut history_ids = HashSet::new();
    if let Some(remaining_ids) = remaining_ids {
        for result in &mut results {
            if !(result.rollout_deleted || result.rollout_missing) {
                continue;
            }
            if remaining_ids.contains(&result.id) {
                result.shared_data_preserved = true;
                if result.rollout_missing && result.rollout_path.is_none() {
                    append_error(
                        result,
                        "未按 ID 定位到待删文件，但扫描后该 ID 会话仍存在，已拒绝报告成功"
                            .to_string(),
                    );
                }
                continue;
            }
            match cleanup_claude_session_dir(
                claude_dir,
                &claude_dir.join("tasks").join(&result.id),
                "tasks",
            ) {
                Ok(deleted) => result.tasks_deleted = deleted,
                Err(error) => append_error(result, error.to_string()),
            }
            match cleanup_claude_session_dir(
                claude_dir,
                &claude_dir.join("file-history").join(&result.id),
                "file-history",
            ) {
                Ok(deleted) => result.file_history_deleted = deleted,
                Err(error) => append_error(result, error.to_string()),
            }
            if let Err(error) = cleanup_claude_session_dir(
                claude_dir,
                &claude_dir.join("session-env").join(&result.id),
                "session-env",
            ) {
                append_error(result, error.to_string());
            }
            history_ids.insert(result.id.clone());
        }
    }

    if !history_ids.is_empty() {
        let history_path = paths::history_path(claude_dir);
        match history::filter_file_for_ids(&history_path, &history_ids) {
            Ok(removed) => {
                for result in &mut results {
                    result.history_rows_deleted = removed.get(&result.id).copied().unwrap_or(0);
                }
            }
            Err(error) => {
                for result in &mut results {
                    if history_ids.contains(&result.id) {
                        append_error(result, format!("Claude history.jsonl 清理失败: {error}"));
                    }
                }
            }
        }
    }

    for result in &mut results {
        result.ok = result.error.is_none() && (result.rollout_deleted || result.rollout_missing);
    }
    Ok(results)
}

fn cleanup_claude_sidecar(projects: &Path, jsonl: &Path, result: &mut DeleteResult) {
    let Some(sidecar) = crate::claude_sessions::sidecar_path_for(jsonl) else {
        return;
    };
    if !projects.exists() {
        return;
    }
    match crate::path_safety::remove_path(
        projects,
        &sidecar,
        crate::path_safety::EntryKind::Directory,
        "Claude sidecar",
    ) {
        Ok(deleted) => result.sidecar_deleted = deleted,
        Err(error) => append_error(result, error.to_string()),
    }
}

#[cfg(test)]
fn delete_one_claude(claude_dir: &Path, id: &str) -> AppResult<DeleteResult> {
    delete_claude_targets(
        claude_dir,
        vec![DeleteTarget {
            id: id.to_string(),
            rollout_path: None,
        }],
    )?
    .pop()
    .ok_or_else(|| AppError::Other("Claude 删除未返回结果".to_string()))
}

fn cleanup_claude_session_dir(root: &Path, path: &Path, label: &str) -> AppResult<bool> {
    crate::path_safety::remove_path(
        root,
        path,
        crate::path_safety::EntryKind::Directory,
        &format!("Claude {label}"),
    )
}

fn resolve_claude_delete_target(
    projects: &Path,
    target: &DeleteTarget,
) -> AppResult<Option<PathBuf>> {
    if let Some(raw_path) = target.rollout_path.as_deref() {
        let path = PathBuf::from(paths::strip_verbatim(raw_path));
        let exists = validate_claude_target_path(projects, &path, &target.id)?;
        return Ok(exists.then_some(path));
    }

    if !projects.is_dir() {
        return Ok(None);
    }
    let mut matches = Vec::new();
    for entry in walkdir::WalkDir::new(projects).follow_links(false) {
        let entry = entry.map_err(|error| {
            AppError::Other(format!(
                "扫描 Claude projects 失败 {}: {error}",
                projects.to_string_lossy()
            ))
        })?;
        if entry.file_type().is_file()
            && entry.path().extension().and_then(|value| value.to_str()) == Some("jsonl")
            && claude_session_identity(entry.path())?.as_deref() == Some(target.id.as_str())
        {
            validate_claude_target_path(projects, entry.path(), &target.id)?;
            matches.push(entry.path().to_path_buf());
        }
    }
    match matches.len() {
        0 => Ok(None),
        1 => Ok(matches.pop()),
        count => Err(AppError::Other(format!(
            "发现 {count} 个同 ID Claude 会话，必须提供精确 rollout_path: {}",
            target.id
        ))),
    }
}

fn validate_claude_target_path(projects: &Path, path: &Path, id: &str) -> AppResult<bool> {
    if path.extension().and_then(|value| value.to_str()) != Some("jsonl") {
        return Err(AppError::Path(format!(
            "Claude 删除目标不是 jsonl: {}",
            path.to_string_lossy()
        )));
    }

    let exists = if projects.exists() {
        crate::path_safety::validate_descendant(
            projects,
            path,
            crate::path_safety::EntryKind::File,
            true,
            "Claude 删除目标",
        )?
    } else {
        // A file can disappear between list and delete. Validate the absent target lexically so
        // the remaining history/tasks can still be cleaned idempotently without accepting `..`.
        let clean_root = PathBuf::from(paths::strip_verbatim(&projects.to_string_lossy()));
        let clean_path = PathBuf::from(paths::strip_verbatim(&path.to_string_lossy()));
        let relative = clean_path.strip_prefix(&clean_root).map_err(|_| {
            AppError::Path(format!(
                "Claude 删除目标不在 projects 目录内: {}",
                path.to_string_lossy()
            ))
        })?;
        paths::checked_relative_path(&relative.to_string_lossy())?;
        if clean_path.file_stem().and_then(|value| value.to_str()) != Some(id) {
            return Err(AppError::Path(format!(
                "Claude 删除目标文件名与会话 ID 不匹配: {}",
                path.to_string_lossy()
            )));
        }
        false
    };
    if exists {
        let identity = claude_session_identity(path)?;
        if identity.as_deref() != Some(id) {
            return Err(AppError::Other(format!(
                "Claude 删除目标 ID 不匹配: 期望 {id}，文件识别为 {} ({})",
                identity.as_deref().unwrap_or("未知"),
                path.to_string_lossy()
            )));
        }
    } else if path.file_stem().and_then(|value| value.to_str()) != Some(id) {
        return Err(AppError::Path(format!(
            "Claude 删除目标文件名与会话 ID 不匹配: {}",
            path.to_string_lossy()
        )));
    }
    Ok(exists)
}

fn scan_claude_session_ids(projects: &Path) -> AppResult<HashSet<String>> {
    let mut ids = HashSet::new();
    if !projects.exists() {
        return Ok(ids);
    }
    if !projects.is_dir() {
        return Err(AppError::Path(format!(
            "Claude projects 路径不是目录: {}",
            projects.to_string_lossy()
        )));
    }
    for entry in walkdir::WalkDir::new(projects).follow_links(false) {
        let entry = entry.map_err(|error| {
            AppError::Other(format!(
                "扫描 Claude projects 失败 {}: {error}",
                projects.to_string_lossy()
            ))
        })?;
        let metadata = fs::symlink_metadata(entry.path())?;
        if crate::path_safety::metadata_is_link_or_reparse(&metadata) {
            return Err(AppError::Path(format!(
                "Claude projects 内包含链接或 junction，无法安全确认剩余副本: {}",
                entry.path().to_string_lossy()
            )));
        }
        if !entry.file_type().is_file()
            || entry.path().extension().and_then(|value| value.to_str()) != Some("jsonl")
        {
            continue;
        }
        if let Some(id) = claude_session_identity(entry.path())? {
            ids.insert(id);
        }
    }
    Ok(ids)
}

fn claude_session_identity(path: &Path) -> AppResult<Option<String>> {
    let stem = path
        .file_stem()
        .and_then(|value| value.to_str())
        .map(str::to_string);
    if stem
        .as_deref()
        .is_some_and(|value| value.starts_with("agent-"))
    {
        return Ok(stem);
    }
    let file = File::open(path)?;
    for line in BufReader::new(file).lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let value: serde_json::Value = match serde_json::from_str(&line) {
            Ok(value) => value,
            Err(_) => continue,
        };
        if let Some(id) = value
            .get("sessionId")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            return Ok(Some(id.to_string()));
        }
    }
    Ok(stem)
}

#[cfg(test)]
fn delete_one(codex_dir: &Path, id: &str) -> AppResult<DeleteResult> {
    delete_codex_artifacts(codex_dir, id)
}

pub(crate) fn validate_codex_rollout_path(
    codex_dir: &Path,
    path: &Path,
    id: &str,
) -> AppResult<()> {
    let expected_suffix = format!("-{id}.jsonl");
    if !crate::rollout_io::plain_file_name(path)
        .is_some_and(|name| name.ends_with(&expected_suffix))
    {
        return Err(AppError::Path(format!(
            "Codex rollout 路径与会话 ID 不匹配，拒绝操作: {}",
            path.to_string_lossy()
        )));
    }
    for root in [
        paths::sessions_dir(codex_dir),
        paths::archived_sessions_dir(codex_dir),
    ] {
        let root_metadata = match fs::symlink_metadata(&root) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        if !root_metadata.is_dir()
            || crate::path_safety::metadata_is_link_or_reparse(&root_metadata)
        {
            return Err(AppError::Path(format!(
                "Codex rollout 根路径不是普通目录或属于链接/junction: {}",
                root.to_string_lossy()
            )));
        }

        let clean_root = PathBuf::from(paths::strip_verbatim(&root.to_string_lossy()));
        let clean_path = PathBuf::from(paths::strip_verbatim(&path.to_string_lossy()));
        if clean_path.strip_prefix(&clean_root).is_ok() {
            crate::path_safety::validate_descendant(
                &root,
                path,
                crate::path_safety::EntryKind::File,
                false,
                "Codex rollout 操作目标",
            )?;
            let meta = family::read_physical_session_meta(path)?;
            let actual_id = meta
                .get("payload")
                .and_then(|payload| payload.get("id"))
                .and_then(serde_json::Value::as_str);
            if actual_id == Some(id) {
                return Ok(());
            }
            return Err(AppError::Other(format!(
                "Codex rollout 内容 ID 不匹配，期望 {id}，实际为 {}: {}",
                actual_id.unwrap_or("未知"),
                path.to_string_lossy()
            )));
        }
    }
    Err(AppError::Path(format!(
        "Codex rollout 不在 sessions 或 archived_sessions 内，拒绝操作: {}",
        path.to_string_lossy()
    )))
}

fn append_error(result: &mut DeleteResult, msg: String) {
    result.error = Some(match result.error.take() {
        Some(prev) => format!("{prev}; {msg}"),
        None => msg,
    });
}

fn filter_index_file(path: &Path, id: &str) -> AppResult<()> {
    let expected = atomic_file::fingerprint(path)?;
    let content = fs::read_to_string(path)?;
    let mut kept = Vec::new();
    let mut removed = false;
    for line in content.lines() {
        if line.is_empty() {
            continue;
        }
        let keep = match serde_json::from_str::<serde_json::Value>(line) {
            Ok(v) => {
                v.get("id").and_then(|x| x.as_str()) != Some(id)
                    && v.get("session_id").and_then(|x| x.as_str()) != Some(id)
            }
            Err(_) => true,
        };
        if keep {
            kept.push(line);
        } else {
            removed = true;
        }
    }
    if !removed {
        return Ok(());
    }
    atomic_file::replace_with_writer_if_unchanged(path, &expected, |file| {
        use std::io::Write;
        for line in kept {
            writeln!(file, "{line}")?;
        }
        Ok(())
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::*;
    use crate::models::{BranchStatus, Family, FamilyBranch, FamilyStore};
    use std::io::Write;

    fn temp_dir(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock before unix epoch")
            .as_nanos();
        std::env::temp_dir().join(format!("cc-sessions-{name}-{}-{nanos}", std::process::id()))
    }

    #[cfg(windows)]
    fn create_windows_junction(target: &Path, link: &Path) -> AppResult<()> {
        let output = std::process::Command::new("pwsh")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "$ErrorActionPreference = 'Stop'; New-Item -ItemType Junction -Path $env:CC_TEST_LINK -Target $env:CC_TEST_TARGET | Out-Null",
            ])
            .env("CC_TEST_LINK", link)
            .env("CC_TEST_TARGET", target)
            .output()?;
        if output.status.success() {
            Ok(())
        } else {
            Err(AppError::Other(format!(
                "无法创建 junction 测试夹具: {}",
                String::from_utf8_lossy(&output.stderr)
            )))
        }
    }

    fn create_codex_threads_table(codex: &Path) -> AppResult<rusqlite::Connection> {
        fs::create_dir_all(codex.join("sessions"))?;
        let conn = rusqlite::Connection::open(codex.join("state_5.sqlite"))?;
        conn.execute(
            "CREATE TABLE threads (
                id TEXT PRIMARY KEY,
                rollout_path TEXT,
                cwd TEXT,
                title TEXT,
                first_user_message TEXT,
                model TEXT,
                reasoning_effort TEXT,
                tokens_used INTEGER,
                created_at INTEGER,
                updated_at INTEGER,
                archived INTEGER,
                archived_at INTEGER,
                git_branch TEXT,
                source TEXT,
                agent_nickname TEXT,
                agent_role TEXT
            )",
            [],
        )?;
        Ok(conn)
    }

    fn insert_activity_fixture(
        state: &rusqlite::Connection,
        codex: &Path,
        id: &str,
        updated_at: i64,
    ) -> AppResult<()> {
        let path = codex.join("sessions").join(format!("rollout-{id}.jsonl"));
        fs::write(
            &path,
            format!(
                "{}\n",
                serde_json::json!({
                    "type": "session_meta", "payload": {"id": id, "cwd": "/fixture", "source": "cli"}
                })
            ),
        )?;
        state.execute(
            "INSERT INTO threads (id, rollout_path, cwd, title, first_user_message,
                tokens_used, created_at, updated_at, archived, source)
             VALUES (?1, ?2, ?3, ?1, 'fixture', 1, 1000, ?4, 0, 'cli')",
            params![
                id,
                path.to_string_lossy(),
                codex.join(id).to_string_lossy(),
                updated_at
            ],
        )?;
        Ok(())
    }

    #[test]
    fn codex_activity_survives_metadata_updates_and_orders_projects() -> AppResult<()> {
        let codex = temp_dir("activity-metadata");
        let state = create_codex_threads_table(&codex)?;
        for column in ["updated_at_ms", "recency_at", "recency_at_ms"] {
            state.execute(
                &format!("ALTER TABLE threads ADD COLUMN {column} INTEGER"),
                [],
            )?;
        }
        insert_activity_fixture(&state, &codex, "older", 1000)?;
        insert_activity_fixture(&state, &codex, "active", 2000)?;
        state.execute(
            "UPDATE threads SET updated_at_ms=updated_at*1000,
            recency_at=updated_at, recency_at_ms=updated_at*1000+123",
            [],
        )?;
        let initial = list_sessions(None, codex.to_string_lossy().into_owned(), None)?;
        assert_eq!(
            initial.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(),
            ["active", "older"]
        );

        // The local database report shows this change after opening an older thread.
        state.execute(
            "UPDATE threads SET updated_at=3000, updated_at_ms=3000456 WHERE id='older'",
            [],
        )?;
        let list = list_sessions(None, codex.to_string_lossy().into_owned(), None)?;
        assert_eq!(
            list.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(),
            ["active", "older"]
        );
        assert_eq!(list[1].updated_at, 3000);
        assert_eq!(list[1].activity_at_ms, Some(1_000_123));
        let branches = [
            ("older".into(), "openai".into()),
            ("active".into(), "openai".into()),
        ];
        let usable = load_usable_family_branches(&codex, &state, &branches)?;
        assert_eq!(
            select_usable_family_representative(&usable, Some("openai"), "missing")
                .expect("available branches")
                .id,
            "active"
        );
        let groups = group_sessions_by_project(None, codex.to_string_lossy().into_owned(), None)?;
        assert_eq!(groups[0].sessions[0].id, "active");
        assert_eq!(groups[1].latest_updated_at, 3000);
        assert_eq!(groups[1].latest_activity_at_ms, 1_000_123);
        let persisted: (i64, i64, i64, i64) = state.query_row(
            "SELECT updated_at, updated_at_ms, recency_at, recency_at_ms FROM threads WHERE id='older'",
            [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
        assert_eq!(persisted, (3000, 3_000_456, 1000, 1_000_123));
        state.execute(
            "UPDATE threads SET recency_at_ms=4000789 WHERE id='older'",
            [],
        )?;
        assert_eq!(
            list_sessions(None, codex.to_string_lossy().into_owned(), None)?[0].id,
            "older"
        );
        drop(state);
        fs::remove_dir_all(codex)?;
        Ok(())
    }

    #[test]
    fn codex_activity_supports_legacy_partial_and_unset_clock_columns() -> AppResult<()> {
        let cases = [
            (vec![], 50_000),
            (vec![("updated_at_ms", Some(50_123))], 50_123),
            (vec![("recency_at", Some(7))], 7_000),
            (vec![("recency_at_ms", Some(7_123))], 7_123),
            (
                vec![
                    ("recency_at_ms", None),
                    ("recency_at", Some(0)),
                    ("updated_at_ms", Some(50_123)),
                ],
                50_123,
            ),
            (
                vec![
                    ("recency_at_ms", Some(0)),
                    ("recency_at", Some(7)),
                    ("updated_at_ms", Some(50_123)),
                ],
                7_000,
            ),
            (
                vec![
                    ("recency_at_ms", Some(7_123)),
                    ("recency_at", Some(7)),
                    ("updated_at_ms", Some(50_123)),
                ],
                7_123,
            ),
            (
                vec![
                    ("recency_at_ms", Some(-1)),
                    ("recency_at", None),
                    ("updated_at_ms", Some(0)),
                ],
                50_000,
            ),
        ];
        for (columns, expected) in cases {
            let codex = temp_dir("activity-schema");
            let state = create_codex_threads_table(&codex)?;
            insert_activity_fixture(&state, &codex, "fixture", 50)?;
            for (column, value) in columns {
                state.execute(
                    &format!("ALTER TABLE threads ADD COLUMN {column} INTEGER"),
                    [],
                )?;
                state.execute(&format!("UPDATE threads SET {column}=?1"), [value])?;
            }
            let schema = crate::repair::threads_table_columns(&state)?;
            let list = query_summaries(&codex, "", &[], None)?;
            assert_eq!(list[0].activity_at_ms, Some(expected));
            assert_eq!(list[0].updated_at, 50);
            assert_eq!(crate::repair::threads_table_columns(&state)?, schema);
            drop(state);
            fs::remove_dir_all(codex)?;
        }
        Ok(())
    }

    #[test]
    fn codex_activity_keeps_milliseconds_and_native_id_ties() -> AppResult<()> {
        let codex = temp_dir("activity-milliseconds");
        let state = create_codex_threads_table(&codex)?;
        state.execute("ALTER TABLE threads ADD COLUMN recency_at_ms INTEGER", [])?;
        for (id, activity) in [("a-newest", 7_002), ("b-tie", 7_001), ("z-tie", 7_001)] {
            insert_activity_fixture(&state, &codex, id, 50)?;
            state.execute(
                "UPDATE threads SET recency_at_ms=?1 WHERE id=?2",
                params![activity, id],
            )?;
        }
        let list = list_sessions(None, codex.to_string_lossy().into_owned(), None)?;
        assert_eq!(
            list.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(),
            ["a-newest", "z-tie", "b-tie"]
        );
        assert_eq!(list[0].activity_at_ms, Some(7_002));
        let mut other_provider = list[1].clone();
        other_provider.provider = "claude".into();
        other_provider.id = "other".into();
        let mut mixed = vec![list[2].clone(), list[1].clone(), other_provider];
        mixed.sort_by(SessionSummary::compare_activity_desc);
        assert_eq!(
            mixed.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(),
            ["other", "z-tie", "b-tie"]
        );
        drop(state);
        fs::remove_dir_all(codex)?;
        Ok(())
    }

    #[test]
    fn compressed_archive_supplement_keeps_activity_order_and_precision() -> AppResult<()> {
        let codex = temp_dir("activity-compressed-archive");
        let state = create_codex_threads_table(&codex)?;
        state.execute("ALTER TABLE threads ADD COLUMN recency_at_ms INTEGER", [])?;
        insert_activity_fixture(&state, &codex, "metadata-touched", 9000)?;
        state.execute("UPDATE threads SET recency_at_ms=1000123", [])?;
        let archive = codex.join("archived_sessions");
        fs::create_dir_all(&archive)?;
        let id = "01900000-0000-7000-8000-000000000054";
        let packed = archive.join(format!("rollout-1970-01-01T00-33-20-{id}.jsonl.zst"));
        let bytes = format!(
            "{}\n",
            serde_json::json!({
                "timestamp": "1970-01-01T00:33:20.456Z", "type": "session_meta",
                "payload": {"id": id, "cwd": "/fixture", "source": "cli"}
            })
        );
        fs::write(&packed, zstd::stream::encode_all(bytes.as_bytes(), 3)?)?;
        let original = fs::read(&packed)?;
        let list = list_sessions(None, codex.to_string_lossy().into_owned(), None)?;
        assert_eq!(list[0].id, id);
        assert!(list[0].archived);
        assert_eq!(list[0].activity_at_ms, Some(2_000_456));
        assert_eq!(list[1].id, "metadata-touched");
        assert_eq!(fs::read(&packed)?, original);
        assert!(!packed.with_extension("").exists());
        drop(state);
        fs::remove_dir_all(codex)?;
        Ok(())
    }

    fn write_codex_project_state_fixture(codex: &Path, ids: &[&str]) -> AppResult<()> {
        let mut state = serde_json::json!({
            "thread-project-assignments": {},
            "thread-workspace-root-hints": {},
            "thread-writable-roots": {},
            "projectless-thread-ids": [],
            "electron-persisted-atom-state": {},
            "unrelated-setting": { "keep": true }
        });
        for id in ids {
            state["thread-project-assignments"][*id] = serde_json::json!({
                "projectKind": "local",
                "projectId": "local-test",
                "cwd": "F:\\work"
            });
            state["thread-workspace-root-hints"][*id] = serde_json::json!("F:\\work");
            state["thread-writable-roots"][*id] = serde_json::json!(["F:\\work"]);
            state["projectless-thread-ids"]
                .as_array_mut()
                .expect("projectless fixture array")
                .push(serde_json::json!(id));
            state["electron-persisted-atom-state"]
                .as_object_mut()
                .expect("persisted atom fixture object")
                .insert(
                    format!("thread-workspace-state-v1:{id}"),
                    serde_json::json!({ "pending": { "cwd": "F:\\work" } }),
                );
        }
        fs::write(
            paths::codex_global_state_json_path(codex),
            serde_json::to_vec_pretty(&state)?,
        )?;
        Ok(())
    }

    fn write_codex_desktop_thread_cache_fixture(codex: &Path, ids: &[&str]) -> AppResult<()> {
        let sqlite_dir = codex.join("sqlite");
        fs::create_dir_all(&sqlite_dir)?;

        let catalog = rusqlite::Connection::open(sqlite_dir.join("codex-dev.db"))?;
        catalog.execute_batch(
            "CREATE TABLE local_thread_catalog (
                host_id TEXT NOT NULL,
                thread_id TEXT NOT NULL,
                display_title TEXT NOT NULL,
                PRIMARY KEY (host_id, thread_id)
            );",
        )?;
        for id in ids {
            catalog.execute(
                "INSERT INTO local_thread_catalog (host_id, thread_id, display_title)
                 VALUES ('local', ?1, 'fixture')",
                [id],
            )?;
        }
        drop(catalog);

        let summaries =
            rusqlite::Connection::open(sqlite_dir.join("codex-thread-summaries-dev.db"))?;
        summaries.execute_batch(
            "CREATE TABLE thread_turn_summaries (
                principal_key TEXT NOT NULL,
                host_key TEXT NOT NULL,
                thread_id TEXT NOT NULL,
                summary TEXT NOT NULL,
                PRIMARY KEY (principal_key, host_key, thread_id)
            );",
        )?;
        for id in ids {
            summaries.execute(
                "INSERT INTO thread_turn_summaries
                    (principal_key, host_key, thread_id, summary)
                 VALUES ('principal', 'local', ?1, 'fixture')",
                [id],
            )?;
        }
        Ok(())
    }

    fn desktop_thread_cache_rows(codex: &Path, id: &str) -> AppResult<(u32, u32)> {
        let sqlite_dir = codex.join("sqlite");
        let catalog = rusqlite::Connection::open_with_flags(
            sqlite_dir.join("codex-dev.db"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )?;
        let catalog_rows = catalog.query_row(
            "SELECT COUNT(*) FROM local_thread_catalog WHERE thread_id = ?1",
            [id],
            |row| row.get(0),
        )?;
        let summaries = rusqlite::Connection::open_with_flags(
            sqlite_dir.join("codex-thread-summaries-dev.db"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )?;
        let summary_rows = summaries.query_row(
            "SELECT COUNT(*) FROM thread_turn_summaries WHERE thread_id = ?1",
            [id],
            |row| row.get(0),
        )?;
        Ok((catalog_rows, summary_rows))
    }

    fn assert_codex_project_state_membership(
        codex: &Path,
        id: &str,
        expected: bool,
    ) -> AppResult<()> {
        let state: serde_json::Value =
            serde_json::from_slice(&fs::read(paths::codex_global_state_json_path(codex))?)?;
        let assignment_present = state
            .get("thread-project-assignments")
            .and_then(serde_json::Value::as_object)
            .is_some_and(|entries| entries.contains_key(id));
        assert_eq!(
            assignment_present, expected,
            "unexpected project assignment membership for {id}"
        );
        let projectless = state
            .get("projectless-thread-ids")
            .and_then(serde_json::Value::as_array)
            .is_some_and(|entries| entries.iter().any(|entry| entry.as_str() == Some(id)));
        assert_eq!(
            projectless, expected,
            "unexpected projectless membership for {id}"
        );
        for field in ["thread-workspace-root-hints", "thread-writable-roots"] {
            assert!(
                state[field]
                    .as_object()
                    .is_some_and(|entries| entries.contains_key(id)),
                "unknown field {field} must be preserved for {id}"
            );
        }
        assert!(
            state["electron-persisted-atom-state"]
                .as_object()
                .is_some_and(|object| {
                    object.contains_key(&format!("thread-workspace-state-v1:{id}"))
                }),
            "unknown workspace-state field must be preserved for {id}"
        );
        assert_eq!(state["unrelated-setting"]["keep"], true);
        Ok(())
    }

    fn write_claude_session(path: &Path, id: &str) -> AppResult<()> {
        fs::create_dir_all(path.parent().expect("claude session parent"))?;
        fs::write(
            path,
            format!(
                "{{\"sessionId\":\"{id}\",\"cwd\":\"F:\\\\work\\\\sample\",\"type\":\"user\",\"message\":{{\"role\":\"user\",\"content\":\"hello\"}}}}\n"
            ),
        )?;
        Ok(())
    }

    fn claude_target(id: &str, path: Option<&Path>) -> crate::models::DeleteTarget {
        crate::models::DeleteTarget {
            id: id.to_string(),
            rollout_path: path.map(|path| path.to_string_lossy().into_owned()),
        }
    }

    #[test]
    fn rename_session_updates_title_and_bumps_updated_at() -> AppResult<()> {
        let codex = temp_dir("codex-rename-session");
        let conn = create_codex_threads_table(&codex)?;
        conn.execute("ALTER TABLE threads ADD COLUMN name TEXT", [])?;
        conn.execute(
            "INSERT INTO threads (id, rollout_path, title, name, updated_at, archived)
             VALUES ('rename-me', 'x.jsonl', '旧标题', '旧名称', 1770000000, 0)",
            [],
        )?;
        drop(conn);

        let lock = family::FamilyLock::default();
        let renamed = rename_session_with_lock(
            Some("codex".into()),
            codex.to_string_lossy().into_owned(),
            "rename-me".into(),
            "  新的会话名  ".into(),
            &lock,
        )?;
        assert_eq!(renamed, 1);

        let conn = rusqlite::Connection::open(codex.join("state_5.sqlite"))?;
        let (title, name, updated_at): (String, String, i64) = conn.query_row(
            "SELECT title, name, updated_at FROM threads WHERE id = 'rename-me'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        assert_eq!(title, "新的会话名");
        assert_eq!(name, "新的会话名");
        assert!(
            updated_at > 1770000000,
            "重命名应 bump updated_at 以便官方 App 增量同步可见"
        );

        // 空名与 Claude 会话必须被拒绝
        assert!(rename_session_with_lock(
            Some("codex".into()),
            codex.to_string_lossy().into_owned(),
            "rename-me".into(),
            "   ".into(),
            &lock,
        )
        .is_err());
        assert!(rename_session_with_lock(
            Some("claude".into()),
            codex.to_string_lossy().into_owned(),
            "rename-me".into(),
            "名字".into(),
            &lock,
        )
        .is_err());
        assert!(rename_session_with_lock(
            Some("codex".into()),
            codex.to_string_lossy().into_owned(),
            "missing-id".into(),
            "名字".into(),
            &lock,
        )
        .is_err());

        drop(conn);
        fs::remove_dir_all(&codex).ok();
        Ok(())
    }

    #[test]
    fn list_sessions_prefers_new_schema_name_over_legacy_title() -> AppResult<()> {
        let codex = temp_dir("codex-thread-name");
        let conn = create_codex_threads_table(&codex)?;
        conn.execute("ALTER TABLE threads ADD COLUMN name TEXT", [])?;
        conn.execute(
            "INSERT INTO threads (
                id, rollout_path, cwd, title, name, first_user_message, model, reasoning_effort,
                tokens_used, created_at, updated_at, archived, archived_at, git_branch, source,
                agent_nickname, agent_role
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, NULL, 0, 1770000000, 1770000300, 0, NULL, NULL, NULL, NULL, NULL)",
            (
                "named-thread",
                codex.join("sessions/named-thread.jsonl").to_string_lossy().into_owned(),
                "F:\\work\\named-thread",
                "旧 schema 标题",
                "新版 schema 名称",
                "首条用户消息",
                "gpt-5",
            ),
        )?;
        drop(conn);
        fs::write(
            paths::session_index_path(&codex),
            "{\"id\":\"named-thread\",\"thread_name\":\"旧索引标题\"}\n",
        )?;

        let sessions = list_sessions(
            Some("codex".to_string()),
            codex.to_string_lossy().into_owned(),
            None,
        )?;

        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].title, "新版 schema 名称");
        assert_eq!(
            codex_display_title(&codex, "named-thread")?.as_deref(),
            Some("新版 schema 名称")
        );
        fs::remove_dir_all(&codex).ok();
        Ok(())
    }

    #[test]
    fn list_sessions_prefers_active_session_index_title() -> AppResult<()> {
        let codex = temp_dir("codex-session-index-title");
        let conn = create_codex_threads_table(&codex)?;
        conn.execute(
            "INSERT INTO threads (
                id, rollout_path, cwd, title, first_user_message, model, reasoning_effort,
                tokens_used, created_at, updated_at, archived, archived_at, git_branch, source,
                agent_nickname, agent_role
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL, 0, 1770000000, 1770000300, 0, NULL, NULL, NULL, NULL, NULL)",
            (
                "indexed-title",
                codex.join("sessions/indexed-title.jsonl").to_string_lossy().into_owned(),
                "F:\\work\\indexed-title",
                "数据库中的首条用户消息",
                "数据库中的首条用户消息",
                "gpt-5",
            ),
        )?;
        drop(conn);
        fs::write(
            paths::session_index_path(&codex),
            concat!(
                "{\"id\":\"indexed-title\",\"thread_name\":\"较早的索引标题\"}\n",
                "{broken json\n",
                "{\"id\":\"indexed-title\",\"thread_name\":\"Codex 生成的简短标题\"}\n"
            ),
        )?;

        let sessions = list_sessions(
            Some("codex".to_string()),
            codex.to_string_lossy().into_owned(),
            None,
        )?;
        fs::remove_dir_all(&codex).ok();

        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].title, "Codex 生成的简短标题");
        Ok(())
    }

    #[test]
    fn list_sessions_recovers_generated_database_title_from_prompt_only_index() -> AppResult<()> {
        let codex = temp_dir("codex-converted-title-mismatch");
        let conn = create_codex_threads_table(&codex)?;
        conn.execute(
            "INSERT INTO threads (
                id, rollout_path, cwd, title, first_user_message, model, reasoning_effort,
                tokens_used, created_at, updated_at, archived, archived_at, git_branch, source,
                agent_nickname, agent_role
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL, 0, 1770000000, 1770000300, 0, NULL, NULL, NULL, NULL, NULL)",
            (
                "converted-title",
                codex.join("sessions/converted-title.jsonl").to_string_lossy().into_owned(),
                "F:\\work\\converted-title",
                "Claude 自动生成标题",
                "这是首条用户提问",
                "gpt-5",
            ),
        )?;
        drop(conn);
        fs::write(
            paths::session_index_path(&codex),
            "{\"id\":\"converted-title\",\"thread_name\":\"这是首条用户提问\"}\n",
        )?;

        let sessions = list_sessions(
            Some("codex".to_string()),
            codex.to_string_lossy().into_owned(),
            None,
        )?;
        fs::remove_dir_all(&codex).ok();

        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].title, "Claude 自动生成标题");
        Ok(())
    }

    #[test]
    fn nested_sqlite_lists_and_renames_without_relocating_rollouts_or_index() -> AppResult<()> {
        let codex = temp_dir("codex-nested-sqlite");
        let id = "019d-nested-layout-active";
        let rollouts = codex_family_fixture(
            &codex,
            "nested-family",
            id,
            &[FamilyBranchFixture {
                id,
                archived: false,
            }],
        )?;
        fs::create_dir_all(codex.join("sqlite"))?;
        fs::rename(
            codex.join("state_5.sqlite"),
            codex.join("sqlite/state_5.sqlite"),
        )?;
        let rollout = &rollouts[id];
        let before = fs::read(rollout)?;
        let listed = list_sessions(
            Some("codex".into()),
            codex.to_string_lossy().into_owned(),
            None,
        )?;
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, id);
        rename_session_with_lock(
            Some("codex".into()),
            codex.to_string_lossy().into_owned(),
            id.into(),
            "nested title".into(),
            &family::FamilyLock::default(),
        )?;
        let state = state_db::open_ro(&codex)?;
        let title: String =
            state.query_row("SELECT title FROM threads WHERE id=?1", [id], |row| {
                row.get(0)
            })?;
        assert_eq!(title, "nested title");
        assert!(fs::read_to_string(paths::session_index_path(&codex))?.contains("nested title"));
        assert_eq!(fs::read(rollout)?, before);
        assert!(!codex.join("state_5.sqlite").exists());
        assert!(!codex.join("sqlite/session_index.jsonl").exists());
        drop(state);
        fs::remove_dir_all(codex)?;
        Ok(())
    }

    #[test]
    fn rename_session_updates_family_without_readding_archived_index_entries() -> AppResult<()> {
        let codex = temp_dir("codex-rename-session-family");
        let family_id = "family-rename";
        let archived_id = "019d-family-rename-archived";
        let active_id = "019d-family-rename-active";
        codex_family_fixture(
            &codex,
            family_id,
            active_id,
            &[
                FamilyBranchFixture {
                    id: archived_id,
                    archived: true,
                },
                FamilyBranchFixture {
                    id: active_id,
                    archived: false,
                },
            ],
        )?;

        let lock = family::FamilyLock::default();
        let renamed = rename_session_with_lock(
            Some("codex".into()),
            codex.to_string_lossy().into_owned(),
            active_id.into(),
            "家族新名称".into(),
            &lock,
        )?;
        assert_eq!(renamed, 2);

        let conn = rusqlite::Connection::open(paths::state_db_path(&codex)?)?;
        let matching: i64 = conn.query_row(
            "SELECT COUNT(*) FROM threads WHERE id IN (?1, ?2) AND title = ?3",
            params![archived_id, active_id, "家族新名称"],
            |row| row.get(0),
        )?;
        assert_eq!(matching, 2, "同一家族的活跃与归档分支都应改名");
        drop(conn);

        let index = fs::read_to_string(paths::session_index_path(&codex))?;
        assert!(index.contains(active_id));
        assert!(index.contains("家族新名称"));
        assert!(
            !index.contains(archived_id),
            "改名不得把归档分支重新写回活跃索引"
        );

        let store = family::load(&codex)?;
        assert_eq!(
            store.families.get(family_id).expect("family").title,
            "家族新名称"
        );

        fs::remove_dir_all(&codex).ok();
        Ok(())
    }

    #[test]
    fn list_sessions_reads_rollout_tokens_when_thread_cache_is_zero() -> AppResult<()> {
        let codex = temp_dir("codex-token-fallback");
        let rollout = codex.join("sessions").join("rollout-codex-token.jsonl");
        fs::create_dir_all(rollout.parent().expect("rollout parent"))?;
        {
            let mut out = fs::File::create(&rollout)?;
            for value in [
                serde_json::json!({
                    "type": "event_msg",
                    "payload": {
                        "type": "token_count",
                        "info": {
                            "total_token_usage": {
                                "total_tokens": 1234
                            }
                        }
                    }
                }),
                serde_json::json!({
                    "type": "event_msg",
                    "payload": {
                        "type": "token_count",
                        "info": {
                            "total_token_usage": {
                                "total_tokens": 2_468_000
                            }
                        }
                    }
                }),
            ] {
                writeln!(out, "{}", serde_json::to_string(&value)?)?;
            }
        }
        let conn = create_codex_threads_table(&codex)?;
        conn.execute(
            "INSERT INTO threads (
                id, rollout_path, cwd, title, first_user_message, model, reasoning_effort,
                tokens_used, created_at, updated_at, archived, git_branch, source,
                agent_nickname, agent_role
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL, 0, 1770000000, 1770000300, 0, NULL, NULL, NULL, NULL)",
            (
                "codex-token",
                rollout.to_string_lossy().into_owned(),
                "F:\\work\\codex-project",
                "Codex title",
                "hello codex",
                "gpt-5",
            ),
        )?;
        drop(conn);

        let sessions = list_sessions(
            Some("codex".to_string()),
            codex.to_string_lossy().into_owned(),
            None,
        )?;
        fs::remove_dir_all(&codex).ok();

        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].tokens_used, 2_468_000);
        Ok(())
    }

    #[test]
    fn delete_claude_session_prunes_matching_history_rows_only() {
        let claude = temp_dir("claude-delete-history");
        let project = claude.join("projects").join("-tmp-project");
        fs::create_dir_all(&project).expect("create project dir");

        let target_id = "claude-target-session";
        let other_id = "claude-other-session";
        fs::write(project.join(format!("{target_id}.jsonl")), "{}\n").expect("write session");
        fs::write(
            claude.join("history.jsonl"),
            format!(
                "{{\"session_id\":\"{target_id}\",\"message\":\"first\"}}\n\
                 {{\"id\":\"{target_id}\",\"message\":\"second\"}}\n\
                 {{\"sessionId\":\"{target_id}\",\"message\":\"third\"}}\n\
                 not-json\n\
                 {{\"session_id\":\"{other_id}\",\"message\":\"keep\"}}\n"
            ),
        )
        .expect("write history");

        let result = delete_one_claude(&claude, target_id).expect("delete claude session");

        assert!(result.ok);
        assert!(result.rollout_deleted);
        assert_eq!(result.history_rows_deleted, 3);
        assert!(!project.join(format!("{target_id}.jsonl")).exists());

        let history = fs::read_to_string(claude.join("history.jsonl")).expect("read history");
        assert!(!history.contains(target_id));
        assert!(history.contains(other_id));
        assert!(history.contains("not-json"));

        fs::remove_dir_all(claude).expect("cleanup temp dir");
    }

    #[test]
    fn delete_claude_session_prunes_history_even_when_jsonl_is_missing() {
        let claude = temp_dir("claude-delete-missing-jsonl-history");
        let project = claude.join("projects").join("-tmp-project");
        fs::create_dir_all(&project).expect("create project dir");

        let target_id = "claude-target-session";
        let other_id = "claude-other-session";
        fs::write(
            claude.join("history.jsonl"),
            format!(
                "{{\"sessionId\":\"{target_id}\",\"message\":\"delete\"}}\n\
                 {{\"sessionId\":\"{other_id}\",\"message\":\"keep\"}}\n"
            ),
        )
        .expect("write history");

        let result = delete_one_claude(&claude, target_id).expect("delete claude session");

        assert!(result.ok);
        assert!(result.rollout_missing);
        assert!(!result.rollout_deleted);
        assert_eq!(result.history_rows_deleted, 1);

        let history = fs::read_to_string(claude.join("history.jsonl")).expect("read history");
        assert!(!history.contains(target_id));
        assert!(history.contains(other_id));

        fs::remove_dir_all(claude).expect("cleanup temp dir");
    }

    #[test]
    fn delete_claude_session_removes_only_session_scoped_artifacts() -> AppResult<()> {
        let claude = temp_dir("claude-delete-session-artifacts");
        let project = claude.join("projects").join("sample-project");
        let id = "11111111-2222-4333-8444-555555555555";
        let session = project.join(format!("{id}.jsonl"));
        write_claude_session(&session, id)?;

        let sidecar = project.join(id);
        fs::create_dir_all(sidecar.join("subagents"))?;
        fs::write(sidecar.join("subagents").join("agent-one.jsonl"), "{}\n")?;
        fs::create_dir_all(claude.join("tasks").join(id))?;
        fs::write(claude.join("tasks").join(id).join("1.json"), "{}\n")?;
        fs::create_dir_all(claude.join("file-history").join(id))?;
        fs::write(
            claude.join("file-history").join(id).join("snapshot@v1"),
            "original",
        )?;

        let memory = project.join("memory");
        fs::create_dir_all(&memory)?;
        fs::write(memory.join("MEMORY.md"), "keep")?;
        fs::create_dir_all(claude.join("session-env").join(id))?;
        fs::write(claude.join("session-env").join(id).join("env"), "keep")?;
        fs::create_dir_all(claude.join("shell-snapshots"))?;
        fs::write(claude.join("shell-snapshots").join("snapshot.sh"), "keep")?;
        fs::write(
            claude.join("history.jsonl"),
            format!("{{\"sessionId\":\"{id}\",\"display\":\"delete\"}}\n"),
        )?;

        let result = delete_claude_targets(&claude, vec![claude_target(id, Some(&session))])?
            .pop()
            .expect("one delete result");

        assert!(result.ok, "{:?}", result.error);
        assert!(result.rollout_deleted);
        assert!(result.sidecar_deleted);
        assert!(result.tasks_deleted);
        assert!(result.file_history_deleted);
        assert_eq!(result.history_rows_deleted, 1);
        assert!(!session.exists());
        assert!(!sidecar.exists());
        assert!(!claude.join("tasks").join(id).exists());
        assert!(!claude.join("file-history").join(id).exists());
        assert!(memory.is_dir(), "project memory must not be deleted");
        assert!(
            !claude.join("session-env").join(id).exists(),
            "session-scoped session-env/<id> should be cleaned"
        );
        assert!(claude.join("shell-snapshots").join("snapshot.sh").is_file());

        fs::remove_dir_all(claude).ok();
        Ok(())
    }

    #[test]
    fn delete_claude_exact_path_preserves_shared_data_until_last_copy() -> AppResult<()> {
        let claude = temp_dir("claude-delete-duplicate-id");
        let id = "22222222-3333-4444-8555-666666666666";
        let first = claude
            .join("projects")
            .join("first-project")
            .join(format!("{id}.jsonl"));
        let second = claude
            .join("projects")
            .join("second-project")
            .join(format!("{id}.jsonl"));
        write_claude_session(&first, id)?;
        write_claude_session(&second, id)?;
        fs::create_dir_all(claude.join("tasks").join(id))?;
        fs::create_dir_all(claude.join("file-history").join(id))?;
        fs::write(
            claude.join("history.jsonl"),
            format!("{{\"sessionId\":\"{id}\",\"display\":\"keep until last\"}}\n"),
        )?;

        let first_result = delete_session_with_lock(
            Some("claude".to_string()),
            String::new(),
            Some(claude.to_string_lossy().into_owned()),
            id.to_string(),
            Some(claude_target(id, Some(&second))),
            &family::FamilyLock::default(),
        )?;
        assert!(first_result.ok, "{:?}", first_result.error);
        assert!(first.is_file(), "the unselected copy must remain");
        assert!(!second.exists(), "the exact selected copy must be deleted");
        assert!(first_result.shared_data_preserved);
        assert_eq!(first_result.history_rows_deleted, 0);
        assert!(claude.join("tasks").join(id).is_dir());
        assert!(claude.join("file-history").join(id).is_dir());
        assert!(fs::read_to_string(claude.join("history.jsonl"))?.contains(id));

        let last_result = delete_claude_targets(&claude, vec![claude_target(id, Some(&first))])?
            .pop()
            .expect("last delete result");
        assert!(last_result.ok, "{:?}", last_result.error);
        assert!(!last_result.shared_data_preserved);
        assert_eq!(last_result.history_rows_deleted, 1);
        assert!(!claude.join("tasks").join(id).exists());
        assert!(!claude.join("file-history").join(id).exists());

        fs::remove_dir_all(claude).ok();
        Ok(())
    }

    #[test]
    fn delete_session_rejects_mismatched_explicit_target_id() -> AppResult<()> {
        let claude = temp_dir("claude-delete-mismatched-target");
        let requested_id = "23232323-3434-4545-8565-676767676767";
        let target_id = "24242424-3535-4646-8575-686868686868";
        let target = claude
            .join("projects")
            .join("target-project")
            .join(format!("{target_id}.jsonl"));
        write_claude_session(&target, target_id)?;

        let error = delete_session_with_lock(
            Some("claude".to_string()),
            String::new(),
            Some(claude.to_string_lossy().into_owned()),
            requested_id.to_string(),
            Some(claude_target(target_id, Some(&target))),
            &family::FamilyLock::default(),
        )
        .expect_err("mismatched target id must be rejected");

        assert!(error.to_string().contains("不一致"));
        assert!(target.is_file(), "rejected target must remain untouched");
        fs::remove_dir_all(claude).ok();
        Ok(())
    }

    #[test]
    fn delete_claude_batch_cleans_history_without_projects_directory() -> AppResult<()> {
        let claude = temp_dir("claude-delete-no-projects");
        fs::create_dir_all(&claude)?;
        let first = "33333333-4444-4555-8666-777777777777";
        let second = "44444444-5555-4666-8777-888888888888";
        fs::write(
            claude.join("history.jsonl"),
            format!(
                "{{\"sessionId\":\"{first}\",\"display\":\"one\"}}\n\
                 {{\"sessionId\":\"{second}\",\"display\":\"two\"}}\n\
                 {{\"sessionId\":\"{first}\",\"display\":\"three\"}}\n\
                 {{\"sessionId\":\"other\",\"display\":\"keep\"}}\n"
            ),
        )?;
        fs::create_dir_all(claude.join("tasks").join(first))?;
        fs::create_dir_all(claude.join("file-history").join(second))?;
        let missing_first = claude
            .join("projects")
            .join("gone-project")
            .join(format!("{first}.jsonl"));
        let missing_second = claude
            .join("projects")
            .join("gone-project")
            .join(format!("{second}.jsonl"));

        let results = delete_claude_targets(
            &claude,
            vec![
                claude_target(first, Some(&missing_first)),
                claude_target(second, Some(&missing_second)),
            ],
        )?;

        assert_eq!(results.len(), 2);
        assert!(results.iter().all(|result| result.ok));
        assert_eq!(results[0].history_rows_deleted, 2);
        assert_eq!(results[1].history_rows_deleted, 1);
        assert!(results.iter().all(|result| result.rollout_missing));
        let history = fs::read_to_string(claude.join("history.jsonl"))?;
        assert!(!history.contains(first));
        assert!(!history.contains(second));
        assert!(history.contains("other"));
        assert!(!claude.join("tasks").join(first).exists());
        assert!(!claude.join("file-history").join(second).exists());

        fs::remove_dir_all(claude).ok();
        Ok(())
    }

    #[test]
    fn delete_claude_partial_cleanup_is_not_success() -> AppResult<()> {
        let claude = temp_dir("claude-delete-partial");
        let id = "55555555-6666-4777-8888-999999999999";
        let session = claude
            .join("projects")
            .join("sample-project")
            .join(format!("{id}.jsonl"));
        write_claude_session(&session, id)?;
        fs::create_dir_all(claude.join("tasks"))?;
        fs::write(claude.join("tasks").join(id), "not a directory")?;

        let result = delete_claude_targets(&claude, vec![claude_target(id, Some(&session))])?
            .pop()
            .expect("one delete result");

        assert!(result.rollout_deleted);
        assert!(
            !result.ok,
            "partial cleanup must not be reported as success"
        );
        assert!(result
            .error
            .as_deref()
            .unwrap_or_default()
            .contains("tasks"));

        fs::remove_dir_all(claude).ok();
        Ok(())
    }

    #[test]
    fn delete_claude_rejects_rollout_outside_projects() -> AppResult<()> {
        let claude = temp_dir("claude-delete-outside-projects");
        let id = "66666666-7777-4888-8999-000000000000";
        let outside = claude.join("outside").join(format!("{id}.jsonl"));
        write_claude_session(&outside, id)?;
        fs::create_dir_all(claude.join("projects"))?;

        let result = delete_claude_targets(&claude, vec![claude_target(id, Some(&outside))])?
            .pop()
            .expect("one delete result");

        assert!(!result.ok);
        assert!(result
            .error
            .as_deref()
            .unwrap_or_default()
            .contains("projects"));
        assert!(
            outside.is_file(),
            "an out-of-root target must not be deleted"
        );

        fs::remove_dir_all(claude).ok();
        Ok(())
    }

    #[test]
    fn delete_claude_rejects_jsonl_directory_target() -> AppResult<()> {
        let claude = temp_dir("claude-delete-jsonl-directory");
        let id = "77777777-8888-4999-8000-111111111111";
        let project = claude.join("projects").join("sample-project");
        let invalid_rollout = project.join(format!("{id}.jsonl"));
        let sidecar = project.join(id);
        fs::create_dir_all(&invalid_rollout)?;
        fs::create_dir_all(&sidecar)?;
        fs::write(sidecar.join("sentinel"), "keep")?;

        let result =
            delete_claude_targets(&claude, vec![claude_target(id, Some(&invalid_rollout))])?
                .pop()
                .expect("one delete result");

        assert!(!result.ok);
        assert!(invalid_rollout.is_dir());
        assert_eq!(fs::read_to_string(sidecar.join("sentinel"))?, "keep");
        fs::remove_dir_all(claude).ok();
        Ok(())
    }

    #[test]
    fn delete_claude_rejects_linked_parent_for_missing_rollout() -> AppResult<()> {
        let root = temp_dir("claude-delete-linked-parent");
        let claude = root.join("claude");
        let projects = claude.join("projects");
        let victim = root.join("victim");
        let id = "88888888-9999-4000-8111-222222222222";
        fs::create_dir_all(&projects)?;
        fs::create_dir_all(victim.join(id))?;
        fs::write(victim.join(id).join("sentinel"), "keep")?;
        let link = projects.join("linked-project");

        #[cfg(windows)]
        if let Err(error) = std::os::windows::fs::symlink_dir(&victim, &link) {
            if error.raw_os_error() == Some(1314) {
                let output = std::process::Command::new("pwsh")
                    .args([
                        "-NoProfile",
                        "-NonInteractive",
                        "-Command",
                        "$ErrorActionPreference = 'Stop'; New-Item -ItemType Junction -Path $env:CC_TEST_LINK -Target $env:CC_TEST_TARGET | Out-Null",
                    ])
                    .env("CC_TEST_LINK", &link)
                    .env("CC_TEST_TARGET", &victim)
                    .output()?;
                if !output.status.success() {
                    return Err(AppError::Other(format!(
                        "无法创建 junction 测试夹具: {}",
                        String::from_utf8_lossy(&output.stderr)
                    )));
                }
            } else {
                return Err(error.into());
            }
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink(&victim, &link)?;

        let missing = link.join(format!("{id}.jsonl"));
        let result = delete_claude_targets(&claude, vec![claude_target(id, Some(&missing))])?
            .pop()
            .expect("one delete result");

        assert!(!result.ok);
        assert_eq!(
            fs::read_to_string(victim.join(id).join("sentinel"))?,
            "keep"
        );
        fs::remove_dir_all(root).ok();
        Ok(())
    }

    #[test]
    fn delete_rejects_session_id_path_traversal() {
        for invalid in ["", ".", "..", "../outside", "..\\outside", "id:stream"] {
            assert!(validate_delete_id(invalid).is_err(), "accepted {invalid:?}");
        }
        assert!(validate_delete_id("agent-019d-safe_session").is_ok());
    }

    #[cfg(windows)]
    #[test]
    fn delete_codex_rejects_rollout_root_junctions_without_touching_external_files() -> AppResult<()>
    {
        for root_name in ["sessions", "archived_sessions"] {
            let root = temp_dir(&format!("codex-delete-{root_name}-junction"));
            let codex = root.join("codex");
            let victim = root.join("external-rollouts");
            let id = format!("019d-{root_name}-junction-7000-8000-000000000001");
            let rollout = victim.join(format!("rollout-2026-07-10T10-00-00-{id}.jsonl"));
            fs::create_dir_all(&victim)?;
            write_test_rollout(&rollout, &id, "external sentinel");
            let expected = fs::read(&rollout)?;

            drop(create_codex_threads_table(&codex)?);
            let junction = codex.join(root_name);
            if root_name == "sessions" {
                fs::remove_dir(&junction)?;
            }
            create_windows_junction(&victim, &junction)?;

            let error = match delete_codex_artifacts(&codex, &id) {
                Ok(_) => panic!("rollout root junction must abort deletion"),
                Err(error) => error,
            };
            assert!(
                error.to_string().contains("junction") || error.to_string().contains("链接"),
                "unexpected error: {error}"
            );
            assert_eq!(fs::read(&rollout)?, expected);

            fs::remove_dir(&junction)?;
            fs::remove_dir_all(root).ok();
        }
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn delete_codex_rejects_nested_junction_without_touching_external_files() -> AppResult<()> {
        let root = temp_dir("codex-delete-nested-junction");
        let codex = root.join("codex");
        let victim = root.join("external-rollouts");
        let id = "019d-nested-junction-7000-8000-000000000001";
        let rollout = victim.join(format!("rollout-2026-07-10T10-00-00-{id}.jsonl"));
        fs::create_dir_all(&victim)?;
        write_test_rollout(&rollout, id, "external sentinel");
        let expected = fs::read(&rollout)?;

        drop(create_codex_threads_table(&codex)?);
        let junction = codex.join("sessions").join("linked-day");
        create_windows_junction(&victim, &junction)?;

        let error = match delete_codex_artifacts(&codex, id) {
            Ok(_) => panic!("nested rollout junction must abort deletion"),
            Err(error) => error,
        };
        assert!(
            error.to_string().contains("junction") || error.to_string().contains("链接"),
            "unexpected error: {error}"
        );
        assert_eq!(fs::read(&rollout)?, expected);

        fs::remove_dir(&junction)?;
        fs::remove_dir_all(root).ok();
        Ok(())
    }

    const ARCHIVE_TEST_ID: &str = "019dtest-1111-7000-8000-000000000001";

    fn write_test_rollout(path: &Path, id: &str, msg: &str) {
        fs::create_dir_all(path.parent().expect("rollout parent")).expect("mkdir");
        let meta = serde_json::json!({
            "timestamp": "2026-05-10T10:00:00Z",
            "type": "session_meta",
            "payload": {"id": id, "timestamp": "2026-05-10T10:00:00Z", "cwd": "F:\\w"}
        });
        let user = serde_json::json!({
            "timestamp": "2026-05-10T10:00:01Z",
            "type": "event_msg",
            "payload": {"type": "user_message", "message": msg}
        });
        fs::write(
            path,
            format!(
                "{}\n{}\n",
                serde_json::to_string(&meta).unwrap(),
                serde_json::to_string(&user).unwrap()
            ),
        )
        .expect("write rollout");
    }

    fn create_thread_history_fixture(codex: &Path, ids: &[&str]) -> AppResult<()> {
        let connection = rusqlite::Connection::open(codex.join("thread_history_1.sqlite"))?;
        connection.execute_batch(
            "CREATE TABLE thread_turns (thread_id TEXT NOT NULL);
             CREATE TABLE thread_items (thread_id TEXT NOT NULL);
             CREATE TABLE thread_history_projection_state (thread_id TEXT NOT NULL);
             CREATE TABLE thread_realtime_items (thread_id TEXT NOT NULL);",
        )?;
        for id in ids {
            for table in [
                "thread_turns",
                "thread_items",
                "thread_history_projection_state",
                "thread_realtime_items",
            ] {
                connection.execute(
                    &format!("INSERT INTO {table} (thread_id) VALUES (?1)"),
                    [id],
                )?;
            }
        }
        Ok(())
    }

    fn thread_history_rows(codex: &Path, id: &str) -> AppResult<i64> {
        let connection = rusqlite::Connection::open(codex.join("thread_history_1.sqlite"))?;
        let mut rows = 0i64;
        for table in [
            "thread_turns",
            "thread_items",
            "thread_history_projection_state",
            "thread_realtime_items",
        ] {
            rows += connection.query_row(
                &format!("SELECT COUNT(*) FROM {table} WHERE thread_id = ?1"),
                [id],
                |row| row.get::<_, i64>(0),
            )?;
        }
        Ok(rows)
    }

    fn write_history_base_rollout(
        path: &Path,
        id: &str,
        history_base_thread_id: &str,
    ) -> AppResult<()> {
        fs::create_dir_all(path.parent().expect("rollout parent"))?;
        let meta = serde_json::json!({
            "timestamp": "2026-05-10T10:00:00Z",
            "type": "session_meta",
            "payload": {
                "id": id,
                "timestamp": "2026-05-10T10:00:00Z",
                "cwd": "F:\\w",
                "history_mode": "paginated",
                "history_base": {"thread_id": history_base_thread_id}
            }
        });
        fs::write(path, format!("{}\n", serde_json::to_string(&meta)?))?;
        Ok(())
    }

    fn archive_fixture(codex: &Path) -> PathBuf {
        let active = codex
            .join("sessions")
            .join("2026")
            .join("05")
            .join("10")
            .join(format!(
                "rollout-2026-05-10T10-00-00-{ARCHIVE_TEST_ID}.jsonl"
            ));
        write_test_rollout(&active, ARCHIVE_TEST_ID, "hello archive");
        let conn = create_codex_threads_table(codex).expect("create table");
        conn.execute(
            "INSERT INTO threads (
                id, rollout_path, cwd, title, first_user_message, model, reasoning_effort,
                tokens_used, created_at, updated_at, archived, archived_at, git_branch, source,
                agent_nickname, agent_role
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL, 0, 1770000000, 1770000300, 0, NULL, NULL, NULL, NULL, NULL)",
            (
                ARCHIVE_TEST_ID,
                active.to_string_lossy().into_owned(),
                "F:\\w",
                "archive test",
                "hello archive",
                "gpt-5",
            ),
        )
        .expect("insert thread");
        fs::write(
            codex.join("session_index.jsonl"),
            format!(
                "{{\"id\":\"{ARCHIVE_TEST_ID}\",\"thread_name\":\"archive test\",\"updated_at\":\"2026-05-10T10:00:00Z\"}}\n{{\"id\":\"other-id\",\"thread_name\":\"keep\",\"updated_at\":\"2026-05-10T10:00:00Z\"}}\n"
            ),
        )
        .expect("write index");
        active
    }

    #[derive(Clone, Copy)]
    struct FamilyBranchFixture<'a> {
        id: &'a str,
        archived: bool,
    }

    fn codex_family_fixture(
        codex: &Path,
        family_id: &str,
        active_id: &str,
        branches: &[FamilyBranchFixture<'_>],
    ) -> AppResult<BTreeMap<String, PathBuf>> {
        let conn = create_codex_threads_table(codex)?;
        let mut paths_by_id = BTreeMap::new();
        let mut chain = Vec::with_capacity(branches.len());
        let mut index = BTreeMap::new();
        let mut index_lines = String::new();

        for branch in branches {
            let file_name = format!("rollout-2026-05-10T10-00-00-{}.jsonl", branch.id);
            let rollout = if branch.archived {
                paths::archived_sessions_dir(codex).join(file_name)
            } else {
                paths::sessions_dir(codex)
                    .join("2026")
                    .join("05")
                    .join("10")
                    .join(file_name)
            };
            write_test_rollout(&rollout, branch.id, &format!("message for {}", branch.id));
            conn.execute(
                "INSERT INTO threads (
                    id, rollout_path, cwd, title, first_user_message, model, reasoning_effort,
                    tokens_used, created_at, updated_at, archived, archived_at, git_branch, source,
                    agent_nickname, agent_role
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL, 0, 1770000000, 1770000300, ?7, ?8, NULL, NULL, NULL, NULL)",
                params![
                    branch.id,
                    rollout.to_string_lossy().into_owned(),
                    "F:\\w",
                    format!("title for {}", branch.id),
                    format!("message for {}", branch.id),
                    "gpt-5",
                    if branch.archived { 1 } else { 0 },
                    if branch.archived { Some(1770000400_i64) } else { None },
                ],
            )?;

            let (sha256, line_count) = if branch.archived {
                let (sha256, line_count) = family::compute_integrity(&rollout)?;
                (Some(sha256), Some(line_count))
            } else {
                (None, None)
            };
            let status = if branch.id == active_id {
                BranchStatus::Active
            } else {
                BranchStatus::Archived
            };
            let relpath = rollout
                .strip_prefix(codex)
                .expect("fixture rollout belongs to codex dir")
                .to_string_lossy()
                .replace('\\', "/");
            chain.push(FamilyBranch {
                id: branch.id.to_string(),
                provider: if branch.id == active_id {
                    "custom".to_string()
                } else {
                    "openai".to_string()
                },
                created_at: "2026-05-10T10:00:00Z".to_string(),
                status,
                rollout_relpath: relpath,
                sha256,
                line_count,
                note: None,
                archive_origin: None,
            });
            index.insert(branch.id.to_string(), family_id.to_string());
            if !branch.archived {
                index_lines.push_str(&format!(
                    "{{\"id\":\"{}\",\"thread_name\":\"title for {}\",\"updated_at\":\"2026-05-10T10:00:00Z\"}}\n",
                    branch.id, branch.id
                ));
            }
            paths_by_id.insert(branch.id.to_string(), rollout);
        }
        drop(conn);

        let root_id = branches
            .first()
            .map(|branch| branch.id)
            .ok_or_else(|| AppError::Other("family fixture requires a branch".to_string()))?;
        let mut families = BTreeMap::new();
        families.insert(
            family_id.to_string(),
            Family {
                family_id: family_id.to_string(),
                root_id: root_id.to_string(),
                title: "family fixture".to_string(),
                chain,
                active_id: active_id.to_string(),
                updated_at: "2026-05-10T10:00:00Z".to_string(),
            },
        );
        family::save(
            codex,
            &FamilyStore {
                version: 1,
                families,
                index,
            },
        )?;
        fs::write(paths::session_index_path(codex), index_lines)?;
        Ok(paths_by_id)
    }

    fn rollout_cwd(path: &Path) -> AppResult<String> {
        Ok(family::read_session_meta(path)?
            .get("payload")
            .and_then(|payload| payload.get("cwd"))
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_string())
    }

    #[test]
    fn rewrite_rollout_cwd_preserves_line_endings_and_tail_bytes() -> AppResult<()> {
        let root = temp_dir("rewrite-rollout-cwd-line-endings");
        fs::create_dir_all(&root)?;
        let cases: [(&str, &[u8], &[u8]); 2] = [
            (
                "lf",
                b"\n",
                b"{\"type\":\"event_msg\",\"payload\":{\"message\":\"keep\"}}\nlast-line",
            ),
            (
                "crlf",
                b"\r\n",
                b"{\"type\":\"event_msg\",\"payload\":{\"message\":\"keep\"}}\r\nlast-line",
            ),
        ];

        for (label, line_ending, tail) in cases {
            let path = root.join(format!("{label}.jsonl"));
            let meta = serde_json::json!({
                "timestamp": "2026-05-10T10:00:00Z",
                "type": "session_meta",
                "payload": {
                    "id": format!("rewrite-{label}"),
                    "cwd": "F:\\old"
                }
            });
            let mut original = serde_json::to_vec(&meta)?;
            original.extend_from_slice(line_ending);
            original.extend_from_slice(tail);
            fs::write(&path, original)?;

            assert!(rewrite_rollout_cwd(
                &path,
                &format!("rewrite-{label}"),
                "F:\\new"
            )?);
            let updated = fs::read(&path)?;
            let newline = updated
                .iter()
                .position(|byte| *byte == b'\n')
                .expect("rewritten first line must keep its newline");
            let json_end = if newline > 0 && updated[newline - 1] == b'\r' {
                newline - 1
            } else {
                newline
            };

            assert_eq!(&updated[json_end..=newline], line_ending, "{label}");
            assert_eq!(&updated[newline + 1..], tail, "{label}");
            let rewritten_meta: serde_json::Value = serde_json::from_slice(&updated[..json_end])?;
            assert_eq!(rewritten_meta["payload"]["cwd"], "F:\\new", "{label}");
        }

        fs::remove_dir_all(root).ok();
        Ok(())
    }

    #[test]
    fn rewrite_rollout_cwd_skips_identical_cwd_without_touching_file() -> AppResult<()> {
        let root = temp_dir("rewrite-rollout-cwd-identical");
        let path = root.join("same.jsonl");
        fs::create_dir_all(&root)?;
        let original = concat!(
            "{\"timestamp\":\"2026-05-10T10:00:00Z\",\"type\":\"session_meta\",",
            "\"payload\":{\"id\":\"same\",\"cwd\":\"F:\\\\same\"}}\n",
            "{\"type\":\"event_msg\",\"payload\":{\"message\":\"keep\"}}\n"
        )
        .as_bytes()
        .to_vec();
        fs::write(&path, &original)?;

        assert!(!rewrite_rollout_cwd(&path, "same", "F:\\same")?);
        assert_eq!(fs::read(&path)?, original);

        fs::remove_dir_all(root).ok();
        Ok(())
    }

    #[test]
    fn rewrite_rollout_cwd_updates_matching_meta_and_latest_turn_but_preserves_history(
    ) -> AppResult<()> {
        let root = temp_dir("rewrite-rollout-cwd-repeated-meta");
        let path = root.join("repeated.jsonl");
        fs::create_dir_all(&root)?;
        let lines = [
            serde_json::json!({
                "timestamp": "2026-05-10T10:00:00Z",
                "type": "session_meta",
                "payload": {"id": "current", "session_id": "current", "cwd": "F:\\new"}
            }),
            serde_json::json!({
                "timestamp": "2026-05-10T10:00:01Z",
                "type": "session_meta",
                "payload": {"id": "ancestor", "session_id": "ancestor", "cwd": "F:\\ancestor"}
            }),
            serde_json::json!({
                "timestamp": "2026-05-10T10:00:02Z",
                "type": "session_meta",
                "payload": {"id": "current", "session_id": "current", "cwd": "F:\\old"}
            }),
            serde_json::json!({
                "timestamp": "2026-05-10T10:00:03Z",
                "type": "turn_context",
                "payload": {"cwd": "F:\\historical"}
            }),
            serde_json::json!({
                "timestamp": "2026-05-10T10:00:04Z",
                "type": "turn_context",
                "payload": {"cwd": "F:\\current-before-move"}
            }),
            serde_json::json!({
                "timestamp": "2026-05-10T10:00:05Z",
                "type": "event_msg",
                "payload": {"type": "token_count"}
            }),
        ];
        fs::write(
            &path,
            format!(
                "{}\n",
                lines
                    .iter()
                    .map(serde_json::Value::to_string)
                    .collect::<Vec<_>>()
                    .join("\n")
            ),
        )?;

        assert!(rewrite_rollout_cwd(&path, "current", "F:\\new")?);

        let metas = fs::read_to_string(&path)?
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .filter(|value| value["type"] == "session_meta")
            .collect::<Vec<_>>();
        assert_eq!(metas.len(), 3);
        assert_eq!(metas[0]["payload"]["cwd"], "F:\\new");
        assert_eq!(metas[1]["payload"]["cwd"], "F:\\ancestor");
        assert_eq!(metas[2]["payload"]["cwd"], "F:\\new");
        let turns = fs::read_to_string(&path)?
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .filter(|value| value["type"] == "turn_context")
            .collect::<Vec<_>>();
        assert_eq!(turns[0]["payload"]["cwd"], "F:\\historical");
        assert_eq!(turns[1]["payload"]["cwd"], "F:\\new");

        fs::remove_dir_all(root).ok();
        Ok(())
    }

    #[test]
    fn move_family_cwd_updates_all_rollouts_threads_project_assignments_and_integrity(
    ) -> AppResult<()> {
        let codex = temp_dir("move-family-cwd");
        let family_id = "family-move-cwd";
        let active_id = "019d-family-move-active";
        let archived_id = "019d-family-move-archived";
        let paths_by_id = codex_family_fixture(
            &codex,
            family_id,
            active_id,
            &[
                FamilyBranchFixture {
                    id: active_id,
                    archived: false,
                },
                FamilyBranchFixture {
                    id: archived_id,
                    archived: true,
                },
            ],
        )?;
        let target = codex.join("projects").join("new-workspace");
        fs::create_dir_all(&target)?;
        let expected_cwd = paths::strip_verbatim(&target.canonicalize()?.to_string_lossy());
        let target_project_id = "local-existing-target";
        fs::write(
            paths::codex_global_state_json_path(&codex),
            serde_json::to_vec_pretty(&serde_json::json!({
                "local-projects": {
                    (target_project_id): {
                        "id": target_project_id,
                        "name": "new-workspace",
                        "rootPaths": [expected_cwd]
                    }
                },
                "thread-project-assignments": {
                    (active_id): {
                        "projectKind": "local",
                        "projectId": "local-old",
                        "cwd": "F:\\w",
                        "pendingCoreUpdate": false
                    },
                    (archived_id): {
                        "projectKind": "local",
                        "projectId": "local-old",
                        "cwd": "F:\\w",
                        "pendingCoreUpdate": false
                    }
                },
                "thread-workspace-root-hints": {
                    (active_id): "F:\\w",
                    (archived_id): "F:\\w"
                },
                "projectless-thread-ids": [active_id, archived_id, "keep-projectless"],
                "project-order": ["local-old"]
            }))?,
        )?;
        let archived_before = family::load(&codex)?
            .families
            .get(family_id)
            .and_then(|family| family.chain.iter().find(|branch| branch.id == archived_id))
            .and_then(|branch| branch.sha256.clone())
            .expect("archived branch fixture integrity");

        let report = move_session_cwd_with_lock(
            Some("codex".into()),
            codex.to_string_lossy().into_owned(),
            active_id.into(),
            target.to_string_lossy().into_owned(),
            &family::FamilyLock::default(),
        )?;

        assert!(report.rollout_rewritten);
        assert_eq!(report.threads_updated, 2);
        assert_eq!(report.new_cwd, expected_cwd);
        assert!(report.desktop_project_synced);
        for id in [active_id, archived_id] {
            assert_eq!(
                rollout_cwd(paths_by_id.get(id).expect("fixture path"))?,
                expected_cwd
            );
        }

        let state = state_db::open_ro(&codex)?;
        for (id, expected_archived) in [(active_id, 0_i64), (archived_id, 1_i64)] {
            let (cwd, archived): (String, i64) = state.query_row(
                "SELECT cwd, CAST(archived AS INTEGER) FROM threads WHERE id = ?",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            assert_eq!(cwd, expected_cwd, "{id}");
            assert_eq!(archived, expected_archived, "{id}");
        }
        drop(state);

        let global: serde_json::Value =
            serde_json::from_slice(&fs::read(paths::codex_global_state_json_path(&codex))?)?;
        for id in [active_id, archived_id] {
            let assignment = &global["thread-project-assignments"][id];
            assert_eq!(assignment["projectKind"], "local", "{id}");
            assert_eq!(assignment["projectId"], target_project_id, "{id}");
            assert_eq!(assignment["cwd"], expected_cwd, "{id}");
            assert_eq!(assignment["pendingCoreUpdate"], false, "{id}");
            assert_eq!(global["thread-workspace-root-hints"][id], "F:\\w", "{id}");
            assert!(
                !global["projectless-thread-ids"]
                    .as_array()
                    .is_some_and(|ids| ids.iter().any(|value| value.as_str() == Some(id))),
                "{id} must no longer be projectless"
            );
        }
        assert!(global["projectless-thread-ids"]
            .as_array()
            .is_some_and(|ids| ids
                .iter()
                .any(|value| value.as_str() == Some("keep-projectless"))));
        assert_eq!(
            global["project-order"]
                .as_array()
                .and_then(|ids| ids.first())
                .and_then(serde_json::Value::as_str),
            Some(target_project_id),
            "the destination project must be promoted to the front of the Desktop sidebar"
        );
        assert!(!global["project-order"]
            .as_array()
            .is_some_and(|values| values
                .iter()
                .any(|value| value.as_str() == Some(expected_cwd.as_str()))));

        let store = family::load(&codex)?;
        let archived_branch = store
            .families
            .get(family_id)
            .and_then(|family| family.chain.iter().find(|branch| branch.id == archived_id))
            .expect("archived family branch");
        let archived_path = paths_by_id.get(archived_id).expect("archived rollout");
        let (expected_sha, expected_lines) = family::compute_integrity(archived_path)?;
        assert_ne!(
            archived_branch.sha256.as_deref(),
            Some(archived_before.as_str())
        );
        assert_eq!(
            archived_branch.sha256.as_deref(),
            Some(expected_sha.as_str())
        );
        assert_eq!(archived_branch.line_count, Some(expected_lines));

        let index_ids = crate::repair::read_session_index_ids(&codex)?;
        assert!(index_ids.contains(active_id));
        assert!(!index_ids.contains(archived_id));

        fs::remove_dir_all(codex).ok();
        Ok(())
    }

    #[test]
    fn move_session_cwd_registers_unadded_directory_as_a_desktop_project() -> AppResult<()> {
        let codex = temp_dir("move-cwd-register-new-project");
        let session_id = "019d-move-register-new-project";
        let paths_by_id = codex_family_fixture(
            &codex,
            "family-move-register-new-project",
            session_id,
            &[FamilyBranchFixture {
                id: session_id,
                archived: false,
            }],
        )?;
        let old_project_id = "local-old";
        fs::write(
            paths::codex_global_state_json_path(&codex),
            serde_json::to_vec_pretty(&serde_json::json!({
                "local-projects": {
                    (old_project_id): {
                        "id": old_project_id,
                        "name": "old-project",
                        "rootPaths": [r"F:\w"]
                    }
                },
                "thread-project-assignments": {
                    (session_id): {
                        "projectKind": "local",
                        "projectId": old_project_id,
                        "cwd": r"F:\w",
                        "pendingCoreUpdate": false
                    }
                },
                "projectless-thread-ids": [session_id],
                "project-order": [old_project_id],
                "unrelated-setting": {"keep": true}
            }))?,
        )?;
        let target = codex.join("projects").join("not-yet-added");
        fs::create_dir_all(&target)?;
        let expected_cwd = paths::strip_verbatim(&target.canonicalize()?.to_string_lossy());

        let report = move_session_cwd_with_lock(
            Some("codex".into()),
            codex.to_string_lossy().into_owned(),
            session_id.into(),
            target.to_string_lossy().into_owned(),
            &family::FamilyLock::default(),
        )?;

        assert!(report.desktop_project_synced);
        assert_eq!(report.new_cwd, expected_cwd);
        assert_eq!(
            rollout_cwd(paths_by_id.get(session_id).expect("fixture rollout"))?,
            expected_cwd
        );
        let global: serde_json::Value =
            serde_json::from_slice(&fs::read(paths::codex_global_state_json_path(&codex))?)?;
        let assignment = &global["thread-project-assignments"][session_id];
        let project_id = assignment["projectId"]
            .as_str()
            .expect("new Desktop project id");
        assert_ne!(project_id, old_project_id);
        assert_eq!(assignment["projectKind"], "local");
        assert_eq!(assignment["cwd"], expected_cwd);
        assert_eq!(assignment["pendingCoreUpdate"], false);
        assert_eq!(
            global["local-projects"][project_id]["rootPaths"],
            serde_json::json!([expected_cwd])
        );
        assert_eq!(
            global["local-projects"][project_id]["name"],
            "not-yet-added"
        );
        assert_eq!(global["project-order"][0], project_id);
        assert_eq!(global["project-order"][1], old_project_id);
        assert_eq!(global["unrelated-setting"]["keep"], true);
        assert!(global["projectless-thread-ids"]
            .as_array()
            .is_some_and(|ids| ids.iter().all(|value| value.as_str() != Some(session_id))));

        fs::remove_dir_all(codex).ok();
        Ok(())
    }

    #[test]
    fn move_session_cwd_without_global_state_updates_core_records_without_creating_state(
    ) -> AppResult<()> {
        let codex = temp_dir("move-cwd-without-global-state");
        let session_id = "019d-move-without-global-state";
        let paths_by_id = codex_family_fixture(
            &codex,
            "family-move-without-global-state",
            session_id,
            &[FamilyBranchFixture {
                id: session_id,
                archived: false,
            }],
        )?;
        let global_state = paths::codex_global_state_json_path(&codex);
        assert!(
            !global_state.exists(),
            "fixture must not create global state"
        );
        let index_before = fs::read(paths::session_index_path(&codex))?;
        let target = codex.join("projects").join("new-workspace");
        fs::create_dir_all(&target)?;
        let expected_cwd = paths::strip_verbatim(&target.canonicalize()?.to_string_lossy());

        let report = move_session_cwd_with_lock(
            Some("codex".into()),
            codex.to_string_lossy().into_owned(),
            session_id.into(),
            target.to_string_lossy().into_owned(),
            &family::FamilyLock::default(),
        )?;

        assert!(report.rollout_rewritten);
        assert_eq!(report.threads_updated, 1);
        assert_eq!(report.new_cwd, expected_cwd);
        assert!(!report.desktop_project_synced);
        assert_eq!(
            rollout_cwd(paths_by_id.get(session_id).expect("fixture rollout"))?,
            expected_cwd
        );
        let state = state_db::open_ro(&codex)?;
        let cwd: String = state.query_row(
            "SELECT cwd FROM threads WHERE id = ?",
            [session_id],
            |row| row.get(0),
        )?;
        assert_eq!(cwd, expected_cwd);
        drop(state);
        let index_after = fs::read(paths::session_index_path(&codex))?;
        assert_ne!(index_after, index_before, "session index must be refreshed");
        assert!(crate::repair::read_session_index_ids(&codex)?.contains(session_id));
        assert!(
            !global_state.exists(),
            "a missing global state file must remain absent"
        );

        fs::remove_dir_all(codex).ok();
        Ok(())
    }

    #[test]
    fn desktop_project_sync_reports_true_when_existing_assignment_needs_no_write() -> AppResult<()>
    {
        let codex = temp_dir("desktop-project-sync-noop");
        fs::create_dir_all(&codex)?;
        let target = codex.join("projects").join("already-assigned");
        fs::create_dir_all(&target)?;
        let target_cwd = paths::strip_verbatim(&target.canonicalize()?.to_string_lossy());
        let ids = vec!["019d-desktop-project-sync-noop".to_string()];
        let global_state = paths::codex_global_state_json_path(&codex);
        fs::write(&global_state, "{}")?;

        let (initial_sync_reported, initial_receipt) =
            sync_codex_desktop_project_assignments(&codex, &ids, &target_cwd)?;
        assert!(initial_sync_reported);
        assert!(initial_receipt.is_some());
        let state_after_initial_sync = fs::read(&global_state)?;

        let (noop_sync_reported, noop_receipt) =
            sync_codex_desktop_project_assignments(&codex, &ids, &target_cwd)?;
        assert!(noop_sync_reported);
        assert!(noop_receipt.is_none());
        assert_eq!(
            fs::read(&global_state)?,
            state_after_initial_sync,
            "an already-correct assignment must be a no-op"
        );

        fs::remove_dir_all(codex).ok();
        Ok(())
    }

    #[test]
    fn move_family_cwd_rolls_back_rollouts_and_threads_after_late_failure() -> AppResult<()> {
        let codex = temp_dir("move-family-cwd-rollback");
        let active_id = "019d-family-move-rollback-active";
        let archived_id = "019d-family-move-rollback-archived";
        let paths_by_id = codex_family_fixture(
            &codex,
            "family-move-cwd-rollback",
            active_id,
            &[
                FamilyBranchFixture {
                    id: active_id,
                    archived: false,
                },
                FamilyBranchFixture {
                    id: archived_id,
                    archived: true,
                },
            ],
        )?;
        let rollout_before = paths_by_id
            .iter()
            .map(|(id, path)| fs::read(path).map(|bytes| (id.clone(), bytes)))
            .collect::<Result<BTreeMap<_, _>, _>>()?;
        let family_before = fs::read(paths::family_store_path(&codex))?;
        let index_before = fs::read(paths::session_index_path(&codex))?;
        let global_state = paths::codex_global_state_json_path(&codex);
        fs::write(&global_state, "{broken json")?;
        let global_before = fs::read(&global_state)?;
        let target = codex.join("projects").join("rollback-target");
        fs::create_dir_all(&target)?;

        let error = move_session_cwd_with_lock(
            Some("codex".into()),
            codex.to_string_lossy().into_owned(),
            active_id.into(),
            target.to_string_lossy().into_owned(),
            &family::FamilyLock::default(),
        )
        .expect_err("invalid global state must abort the family move");

        assert!(error.to_string().contains("全局状态 JSON 损坏"), "{error}");
        for (id, path) in &paths_by_id {
            assert_eq!(
                fs::read(path)?.as_slice(),
                rollout_before[id].as_slice(),
                "{id}"
            );
            assert_eq!(rollout_cwd(path)?, "F:\\w", "{id}");
        }
        assert_eq!(fs::read(paths::family_store_path(&codex))?, family_before);
        assert_eq!(fs::read(paths::session_index_path(&codex))?, index_before);
        assert_eq!(fs::read(&global_state)?, global_before);
        let state = state_db::open_ro(&codex)?;
        for id in [active_id, archived_id] {
            let cwd: String =
                state.query_row("SELECT cwd FROM threads WHERE id = ?", [id], |row| {
                    row.get(0)
                })?;
            assert_eq!(cwd, "F:\\w", "{id}");
        }
        drop(state);

        fs::remove_dir_all(codex).ok();
        Ok(())
    }

    #[test]
    fn move_family_cwd_rolls_back_project_assignments_after_later_failure() -> AppResult<()> {
        let codex = temp_dir("move-family-cwd-project-state-rollback");
        let active_id = "019d-family-project-rollback-active";
        let archived_id = "019d-family-project-rollback-archived";
        let paths_by_id = codex_family_fixture(
            &codex,
            "family-move-project-state-rollback",
            active_id,
            &[
                FamilyBranchFixture {
                    id: active_id,
                    archived: false,
                },
                FamilyBranchFixture {
                    id: archived_id,
                    archived: true,
                },
            ],
        )?;
        write_codex_project_state_fixture(&codex, &[active_id, archived_id])?;
        let rollout_before = paths_by_id
            .iter()
            .map(|(id, path)| fs::read(path).map(|bytes| (id.clone(), bytes)))
            .collect::<Result<BTreeMap<_, _>, _>>()?;
        let family_before = fs::read(paths::family_store_path(&codex))?;
        let index_before = fs::read(paths::session_index_path(&codex))?;
        let global_before = fs::read(paths::codex_global_state_json_path(&codex))?;
        let target = codex.join("projects").join("project-rollback-target");
        fs::create_dir_all(&target)?;
        let expected_new_cwd = paths::strip_verbatim(&target.canonicalize()?.to_string_lossy());

        let error = move_session_cwd_locked_with_post_project_sync(
            codex.to_string_lossy().into_owned(),
            active_id.to_string(),
            target.to_string_lossy().into_owned(),
            || {
                Err(AppError::Other(
                    "injected failure after project assignment sync".to_string(),
                ))
            },
        )
        .expect_err("a failure after project sync must roll back every file and SQLite");

        assert!(error.to_string().contains("injected failure"), "{error}");
        assert_eq!(
            fs::read(paths::codex_global_state_json_path(&codex))?,
            global_before,
            "global project assignments must be compensated"
        );
        assert_eq!(fs::read(paths::family_store_path(&codex))?, family_before);
        assert_eq!(fs::read(paths::session_index_path(&codex))?, index_before);
        for (id, path) in &paths_by_id {
            assert_eq!(fs::read(path)?, rollout_before[id], "{id}");
            assert_eq!(rollout_cwd(path)?, "F:\\w", "{id}");
        }
        let state = state_db::open_ro(&codex)?;
        for id in [active_id, archived_id] {
            let cwd: String =
                state.query_row("SELECT cwd FROM threads WHERE id = ?", [id], |row| {
                    row.get(0)
                })?;
            assert_eq!(cwd, "F:\\w", "{id}");
        }
        assert_ne!(expected_new_cwd, "F:\\w");

        drop(state);
        fs::remove_dir_all(codex).ok();
        Ok(())
    }

    #[test]
    fn move_family_cwd_never_overwrites_desktop_state_changed_after_assignment() -> AppResult<()> {
        let codex = temp_dir("move-family-cwd-project-state-concurrent");
        let active_id = "019d-family-project-concurrent-active";
        codex_family_fixture(
            &codex,
            "family-move-project-state-concurrent",
            active_id,
            &[FamilyBranchFixture {
                id: active_id,
                archived: false,
            }],
        )?;
        write_codex_project_state_fixture(&codex, &[active_id])?;
        let target = codex.join("projects").join("project-concurrent-target");
        fs::create_dir_all(&target)?;
        let global_state_path = paths::codex_global_state_json_path(&codex);

        let error = move_session_cwd_locked_with_post_project_sync(
            codex.to_string_lossy().into_owned(),
            active_id.to_string(),
            target.to_string_lossy().into_owned(),
            || {
                let mut concurrent: serde_json::Value =
                    serde_json::from_slice(&fs::read(&global_state_path)?)?;
                concurrent["desktop-concurrent-update"] =
                    serde_json::Value::String("must survive".to_string());
                fs::write(&global_state_path, serde_json::to_vec(&concurrent)?)?;
                Err(AppError::Other(
                    "injected failure after concurrent Desktop write".to_string(),
                ))
            },
        )
        .expect_err("the injected late failure must trigger conditional compensation");

        assert!(error.to_string().contains("拒绝补偿并发数据"), "{error}");
        let state: serde_json::Value = serde_json::from_slice(&fs::read(&global_state_path)?)?;
        assert_eq!(state["desktop-concurrent-update"], "must survive");
        assert!(state["thread-project-assignments"][active_id].is_object());

        fs::remove_dir_all(codex).ok();
        Ok(())
    }

    #[test]
    fn move_session_cwd_rejects_invalid_targets_before_writing() -> AppResult<()> {
        let codex = temp_dir("move-cwd-invalid-target");
        let session_id = "019d-move-invalid-target";
        let paths_by_id = codex_family_fixture(
            &codex,
            "family-move-invalid-target",
            session_id,
            &[FamilyBranchFixture {
                id: session_id,
                archived: false,
            }],
        )?;
        fs::write(paths::codex_global_state_json_path(&codex), "{}")?;
        let tracked_paths = [
            paths_by_id
                .get(session_id)
                .expect("fixture rollout")
                .clone(),
            paths::state_db_path(&codex)?,
            paths::session_index_path(&codex),
            paths::family_store_path(&codex),
            paths::codex_global_state_json_path(&codex),
        ];
        let before = tracked_paths
            .iter()
            .map(|path| fs::read(path).map(|bytes| (path.clone(), bytes)))
            .collect::<Result<BTreeMap<_, _>, _>>()?;
        let missing = codex.join("projects").join("missing");
        let lock = family::FamilyLock::default();

        for target in [
            "relative-project".to_string(),
            missing.to_string_lossy().into_owned(),
        ] {
            assert!(move_session_cwd_with_lock(
                Some("codex".into()),
                codex.to_string_lossy().into_owned(),
                session_id.into(),
                target,
                &lock,
            )
            .is_err());
            for (path, expected) in &before {
                let current = fs::read(path)?;
                assert_eq!(
                    current.as_slice(),
                    expected.as_slice(),
                    "must not modify {}",
                    path.display()
                );
            }
        }

        fs::remove_dir_all(codex).ok();
        Ok(())
    }

    #[test]
    fn move_session_cwd_while_desktop_runs_updates_core_and_defers_private_state() -> AppResult<()>
    {
        let codex = temp_dir("move-cwd-desktop-running");
        let session_id = "019d-move-desktop-running";
        let paths_by_id = codex_family_fixture(
            &codex,
            "family-move-desktop-running",
            session_id,
            &[FamilyBranchFixture {
                id: session_id,
                archived: false,
            }],
        )?;
        fs::write(paths::codex_global_state_json_path(&codex), "{}")?;
        let target = codex.join("projects").join("running-target");
        fs::create_dir_all(&target)?;
        let global_path = paths::codex_global_state_json_path(&codex);
        let global_before = fs::read(&global_path)?;
        let _desktop = crate::codex_projects::DesktopTestProbeGuard::running();

        let writing_path = paths_by_id[session_id].clone();
        let old_rollout = fs::read(&writing_path)?;
        crate::codex_activity::during_observation(move || {
            let mut bytes = old_rollout;
            bytes.extend_from_slice(b"\n");
            fs::write(writing_path, bytes).unwrap();
        });
        let busy = move_session_cwd_with_lock(
            Some("codex".into()),
            codex.to_string_lossy().into_owned(),
            session_id.into(),
            target.to_string_lossy().into_owned(),
            &family::FamilyLock::default(),
        )
        .expect_err("a changing selected session must block the move");
        assert!(matches!(busy, AppError::SessionBusy(_)), "{busy}");
        assert_eq!(fs::read(&global_path)?, global_before);

        let report = move_session_cwd_with_lock(
            Some("codex".into()),
            codex.to_string_lossy().into_owned(),
            session_id.into(),
            target.to_string_lossy().into_owned(),
            &family::FamilyLock::default(),
        )?;

        assert!(report.desktop_restart_required);
        assert!(!report.desktop_project_synced);
        assert!(report.rollout_rewritten);
        assert_eq!(report.threads_updated, 1);
        assert_eq!(fs::read(&global_path)?, global_before);
        let cwd =
            crate::codex_rollout_cwd::read_effective_cwd(&paths_by_id[session_id], session_id)?
                .unwrap();
        assert_eq!(
            paths::host_path_string_from_codex_record(&codex, &cwd),
            report.new_cwd
        );
        let state = state_db::open_ro(&codex)?;
        let stored: String =
            state.query_row("SELECT cwd FROM threads WHERE id=?1", [session_id], |r| {
                r.get(0)
            })?;
        assert_eq!(stored, cwd);
        drop(state);
        fs::remove_dir_all(codex).ok();
        Ok(())
    }

    #[test]
    fn move_orphan_rollout_cwd_rebuilds_missing_thread_row() -> AppResult<()> {
        let codex = temp_dir("move-orphan-rollout-cwd");
        let session_id = "019d-move-orphan-rollout";
        drop(create_codex_threads_table(&codex)?);
        let rollout = paths::sessions_dir(&codex)
            .join("2026")
            .join("05")
            .join("10")
            .join(format!("rollout-2026-05-10T10-00-00-{session_id}.jsonl"));
        write_test_rollout(&rollout, session_id, "orphan rollout");
        let target = codex.join("projects").join("orphan-target");
        fs::create_dir_all(&target)?;
        let expected_cwd = paths::strip_verbatim(&target.canonicalize()?.to_string_lossy());

        let report = move_session_cwd_with_lock(
            Some("codex".into()),
            codex.to_string_lossy().into_owned(),
            session_id.into(),
            target.to_string_lossy().into_owned(),
            &family::FamilyLock::default(),
        )?;

        assert!(report.rollout_rewritten);
        assert_eq!(report.threads_updated, 1);
        assert_eq!(rollout_cwd(&rollout)?, expected_cwd);
        let state = state_db::open_ro(&codex)?;
        let (cwd, rollout_path, archived): (String, String, i64) = state.query_row(
            "SELECT cwd, rollout_path, CAST(archived AS INTEGER) FROM threads WHERE id = ?",
            [session_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        assert_eq!(cwd, expected_cwd);
        assert_eq!(PathBuf::from(rollout_path), rollout);
        assert_eq!(archived, 0);
        drop(state);

        fs::remove_dir_all(codex).ok();
        Ok(())
    }

    #[test]
    fn archive_moves_rollout_updates_threads_and_index() -> AppResult<()> {
        let codex = temp_dir("codex-archive");
        let active = archive_fixture(&codex);
        let codex_str = codex.to_string_lossy().into_owned();
        let family_lock = family::FamilyLock::default();

        set_archived_with_lock(
            Some("codex".into()),
            codex_str.clone(),
            ARCHIVE_TEST_ID.into(),
            true,
            &family_lock,
        )?;

        let archived_path = codex
            .join("archived_sessions")
            .join(active.file_name().unwrap());
        assert!(!active.exists(), "归档后活跃位置不应再有文件");
        assert!(archived_path.is_file(), "文件应移动到 archived_sessions/");

        let conn = rusqlite::Connection::open(codex.join("state_5.sqlite"))?;
        let (archived, archived_at, rollout_path): (i64, Option<i64>, String) = conn.query_row(
            "SELECT archived, archived_at, rollout_path FROM threads WHERE id = ?",
            [ARCHIVE_TEST_ID],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        assert_eq!(archived, 1);
        assert!(archived_at.is_some());
        assert!(rollout_path.contains("archived_sessions"));

        let index = fs::read_to_string(codex.join("session_index.jsonl"))?;
        assert!(!index.contains(ARCHIVE_TEST_ID), "归档应移除索引行");
        assert!(index.contains("other-id"), "其他索引行应保留");
        drop(conn);

        // 归档来源账本：手动归档写入 Manual 记录（无 family 时 sha256 为 None）
        let ledger = crate::archive_ledger::load(&codex)?;
        let entry = ledger
            .entries
            .get(ARCHIVE_TEST_ID)
            .expect("手动归档应记录 ArchiveOrigin::Manual");
        assert_eq!(entry.origin, ArchiveOrigin::Manual);
        assert!(
            entry.archived_at.is_some(),
            "账本记录应带归档时刻（与 threads.archived_at 一致）"
        );
        assert!(
            entry
                .source_path
                .as_deref()
                .unwrap_or_default()
                .contains("archived_sessions"),
            "账本记录应带归档后的路径"
        );
        assert_eq!(entry.sha256, None, "无 family 的会话归档后没有校验和");

        // 取消归档：搬回原日期目录、复位 threads、补回索引
        set_archived_with_lock(
            Some("codex".into()),
            codex_str,
            ARCHIVE_TEST_ID.into(),
            false,
            &family_lock,
        )?;
        assert!(
            active.is_file(),
            "取消归档应按文件名日期移回 sessions/YYYY/MM/DD/"
        );
        assert!(!archived_path.exists());

        let conn = rusqlite::Connection::open(codex.join("state_5.sqlite"))?;
        let (archived, archived_at): (i64, Option<i64>) = conn.query_row(
            "SELECT archived, archived_at FROM threads WHERE id = ?",
            [ARCHIVE_TEST_ID],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        assert_eq!(archived, 0);
        assert!(archived_at.is_none());
        let index = fs::read_to_string(codex.join("session_index.jsonl"))?;
        assert!(index.contains(ARCHIVE_TEST_ID), "取消归档应补回索引行");
        let ledger = crate::archive_ledger::load(&codex)?;
        assert!(
            !ledger.entries.contains_key(ARCHIVE_TEST_ID),
            "取消归档应移除账本记录"
        );

        fs::remove_dir_all(&codex).ok();
        Ok(())
    }

    #[test]
    fn main_list_delete_removes_single_branch_family_and_all_metadata() -> AppResult<()> {
        let codex = temp_dir("codex-delete-single-family");
        let family_id = "family-single";
        let active_id = "019d-family-single-active";
        let paths_by_id = codex_family_fixture(
            &codex,
            family_id,
            active_id,
            &[FamilyBranchFixture {
                id: active_id,
                archived: false,
            }],
        )?;
        let lock = family::FamilyLock::default();

        let results = delete_sessions_with_lock(
            Some("codex".to_string()),
            codex.to_string_lossy().into_owned(),
            None,
            vec![active_id.to_string()],
            None,
            &lock,
        )?;

        assert_eq!(results.len(), 1);
        assert_eq!(results[0].id, active_id);
        assert!(results[0].ok, "{:?}", results[0].error);
        assert_eq!(results[0].threads_rows_deleted, 1);
        assert!(results[0].rollout_deleted);
        assert!(!paths_by_id[active_id].exists());
        let store = family::load(&codex)?;
        assert!(!store.families.contains_key(family_id));
        assert!(!store.index.contains_key(active_id));
        let conn = rusqlite::Connection::open(paths::state_db_path(&codex)?)?;
        let remaining: i64 = conn.query_row(
            "SELECT COUNT(*) FROM threads WHERE id = ?",
            [active_id],
            |row| row.get(0),
        )?;
        assert_eq!(remaining, 0);
        assert!(!fs::read_to_string(paths::session_index_path(&codex))?.contains(active_id));

        drop(conn);
        fs::remove_dir_all(codex).ok();
        Ok(())
    }

    #[test]
    fn main_list_delete_removes_all_continuous_family_branches_without_promotion() -> AppResult<()>
    {
        let codex = temp_dir("codex-delete-continuous-family");
        let family_id = "family-continuous";
        let archived_id = "019d-family-continuous-archived";
        let active_id = "019d-family-continuous-active";
        let paths_by_id = codex_family_fixture(
            &codex,
            family_id,
            active_id,
            &[
                FamilyBranchFixture {
                    id: archived_id,
                    archived: true,
                },
                FamilyBranchFixture {
                    id: active_id,
                    archived: false,
                },
            ],
        )?;
        let lock = family::FamilyLock::default();

        let results = delete_sessions_with_lock(
            Some("codex".to_string()),
            codex.to_string_lossy().into_owned(),
            None,
            vec![active_id.to_string()],
            None,
            &lock,
        )?;

        assert_eq!(results.len(), 1);
        assert!(results[0].ok, "{:?}", results[0].error);
        assert_eq!(results[0].threads_rows_deleted, 2);
        assert!(results[0].rollout_deleted);
        assert!(paths_by_id.values().all(|path| !path.exists()));
        let store = family::load(&codex)?;
        assert!(
            store.families.is_empty(),
            "family must not promote a branch"
        );
        assert!(store.index.is_empty());
        let conn = rusqlite::Connection::open(paths::state_db_path(&codex)?)?;
        let remaining: i64 = conn.query_row(
            "SELECT COUNT(*) FROM threads WHERE id IN (?1, ?2)",
            params![archived_id, active_id],
            |row| row.get(0),
        )?;
        assert_eq!(remaining, 0);

        drop(conn);
        fs::remove_dir_all(codex).ok();
        Ok(())
    }

    #[test]
    fn archived_list_delete_removes_only_selected_non_active_family_branch() -> AppResult<()> {
        let codex = temp_dir("codex-delete-archived-family-branch");
        let family_id = "family-archived-delete";
        let archived_id = "019d-family-archived-delete-history";
        let active_id = "019d-family-archived-delete-active";
        let paths_by_id = codex_family_fixture(
            &codex,
            family_id,
            active_id,
            &[
                FamilyBranchFixture {
                    id: archived_id,
                    archived: true,
                },
                FamilyBranchFixture {
                    id: active_id,
                    archived: false,
                },
            ],
        )?;
        let lock = family::FamilyLock::default();

        let results = delete_sessions_with_lock(
            Some("codex".to_string()),
            codex.to_string_lossy().into_owned(),
            None,
            vec![archived_id.to_string()],
            None,
            &lock,
        )?;

        assert_eq!(results.len(), 1);
        assert_eq!(results[0].id, archived_id);
        assert!(results[0].ok, "{:?}", results[0].error);
        assert_eq!(results[0].threads_rows_deleted, 1);
        assert!(!paths_by_id[archived_id].exists());
        assert!(
            paths_by_id[active_id].is_file(),
            "删除归档分支绝不能删除仍在使用的 active rollout"
        );

        let store = family::load(&codex)?;
        let family = store
            .families
            .get(family_id)
            .expect("active family remains");
        assert_eq!(family.active_id, active_id);
        assert_eq!(family.chain.len(), 1);
        assert_eq!(family.chain[0].id, active_id);
        assert!(!store.index.contains_key(archived_id));
        assert_eq!(
            store.index.get(active_id).map(String::as_str),
            Some(family_id)
        );

        let conn = rusqlite::Connection::open(paths::state_db_path(&codex)?)?;
        let remaining: i64 = conn.query_row(
            "SELECT COUNT(*) FROM threads WHERE id IN (?1, ?2)",
            params![archived_id, active_id],
            |row| row.get(0),
        )?;
        assert_eq!(remaining, 1);
        let remaining_id: String = conn.query_row(
            "SELECT id FROM threads WHERE id IN (?1, ?2)",
            params![archived_id, active_id],
            |row| row.get(0),
        )?;
        assert_eq!(remaining_id, active_id);

        drop(conn);
        fs::remove_dir_all(codex).ok();
        Ok(())
    }

    #[test]
    fn batch_delete_same_family_keeps_input_order_and_executes_physical_delete_once(
    ) -> AppResult<()> {
        let codex = temp_dir("codex-delete-family-batch-dedup");
        let family_id = "family-batch";
        let archived_id = "019d-family-batch-archived";
        let active_id = "019d-family-batch-active";
        let paths_by_id = codex_family_fixture(
            &codex,
            family_id,
            active_id,
            &[
                FamilyBranchFixture {
                    id: archived_id,
                    archived: true,
                },
                FamilyBranchFixture {
                    id: active_id,
                    archived: false,
                },
            ],
        )?;
        let lock = family::FamilyLock::default();

        let results = delete_sessions_with_lock(
            Some("codex".to_string()),
            codex.to_string_lossy().into_owned(),
            None,
            vec![archived_id.to_string(), active_id.to_string()],
            None,
            &lock,
        )?;

        assert_eq!(results.len(), 2);
        assert_eq!(results[0].id, archived_id);
        assert_eq!(results[1].id, active_id);
        assert!(results.iter().all(|result| result.ok));
        assert_eq!(results[0].threads_rows_deleted, 2);
        assert_eq!(
            results[1].threads_rows_deleted, 2,
            "the second result must reuse the one physical family deletion"
        );
        assert!(paths_by_id.values().all(|path| !path.exists()));
        let store = family::load(&codex)?;
        assert!(!store.families.contains_key(family_id));
        assert!(store
            .index
            .values()
            .all(|indexed_family| indexed_family != family_id));

        fs::remove_dir_all(codex).ok();
        Ok(())
    }

    #[test]
    fn legacy_family_extra_active_deletes_only_selected_visible_branch() -> AppResult<()> {
        let codex = temp_dir("legacy-family-extra-active");
        let old = "019d0000-0000-7000-8000-000000000001";
        let current = "019d0000-0000-7000-8000-000000000002";
        let other = "019d0000-0000-7000-8000-000000000003";
        let files = codex_family_fixture(
            &codex,
            old,
            current,
            &[old, current, other].map(|id| FamilyBranchFixture {
                id,
                archived: false,
            }),
        )?;
        let mut store = family::load(&codex)?;
        for branch in &mut store.families.get_mut(old).unwrap().chain {
            branch.status = BranchStatus::Active;
        }
        family::save(&codex, &store)?;
        let current_before = fs::read(&files[current])?;
        let results = delete_sessions_with_lock(
            Some("codex".into()),
            codex.to_string_lossy().into_owned(),
            None,
            vec![old.into()],
            None,
            &family::FamilyLock::default(),
        )?;
        assert!(results[0].ok, "{:?}", results[0].error);
        assert_eq!(results[0].threads_rows_deleted, 1);
        assert!(!files[old].exists());
        assert_eq!(fs::read(&files[current])?, current_before);
        assert!(files[other].is_file());
        let store = family::load(&codex)?;
        assert_eq!(store.families[old].active_id, current);
        assert_eq!(store.families[old].root_id, current);
        assert!(!store.index.contains_key(old));
        assert_eq!(
            family::resolve_family_id_strict(&store, other)?.as_deref(),
            Some(old)
        );
        let index = fs::read_to_string(paths::session_index_path(&codex))?;
        assert!(index.contains(current) && index.contains(other) && !index.contains(old));
        fs::remove_dir_all(codex)?;
        Ok(())
    }

    #[test]
    fn legacy_family_move_archive_and_branch_panel_preserve_current_branch() -> AppResult<()> {
        for operation in ["move", "archive", "branch"] {
            let codex = temp_dir("legacy-family-actions");
            let old = "old-branch";
            let current = "current-branch";
            let files = codex_family_fixture(
                &codex,
                old,
                current,
                &[old, current].map(|id| FamilyBranchFixture {
                    id,
                    archived: false,
                }),
            )?;
            let mut store = family::load(&codex)?;
            store.families.get_mut(old).unwrap().chain[0].status = BranchStatus::Active;
            assert!(family::resolve_family_id_strict(&store, old).is_err());
            family::save(&codex, &store)?;
            let dir = codex.to_string_lossy().into_owned();
            let lock = family::FamilyLock::default();
            match operation {
                "move" => {
                    let target = codex.join("project");
                    fs::create_dir(&target)?;
                    move_session_cwd_with_lock(
                        None,
                        dir,
                        old.into(),
                        target.to_string_lossy().into_owned(),
                        &lock,
                    )?;
                }
                "archive" => set_archived_with_lock(None, dir, old.into(), true, &lock)?,
                _ => {
                    let result = crate::repair::delete_family_branch_with_lock(
                        dir,
                        old.into(),
                        old.into(),
                        &lock,
                    )?;
                    assert!(result.ok, "{:?}", result.error);
                    assert!(!files[old].exists());
                }
            }
            let store = family::load(&codex)?;
            assert_eq!(
                family::resolve_family_id_strict(&store, current)?.as_deref(),
                Some(old)
            );
            assert_eq!(store.families[old].active_id, current);
            assert_eq!(store.index.contains_key(old), operation != "branch");
            assert!(files[current].is_file());
            fs::remove_dir_all(codex)?;
        }
        Ok(())
    }

    #[test]
    fn legacy_family_branch_panel_validates_before_deleting_any_data() -> AppResult<()> {
        let codex = temp_dir("legacy-family-invalid-index");
        let old = "old-branch";
        let current = "current-branch";
        let files = codex_family_fixture(
            &codex,
            old,
            current,
            &[old, current].map(|id| FamilyBranchFixture {
                id,
                archived: false,
            }),
        )?;
        let mut store = family::load(&codex)?;
        store.families.get_mut(old).unwrap().chain[0].status = BranchStatus::Active;
        store.index.remove(current);
        family::save(&codex, &store)?;
        let before = fs::read(paths::family_store_path(&codex))?;
        let result = crate::repair::delete_family_branch_with_lock(
            codex.to_string_lossy().into_owned(),
            old.into(),
            old.into(),
            &family::FamilyLock::default(),
        );
        assert!(result.is_err());
        assert_eq!(fs::read(paths::family_store_path(&codex))?, before);
        assert!(files[old].exists() && files[current].exists());
        assert!(fs::read_to_string(paths::session_index_path(&codex))?.contains(old));
        let conn = state_db::open_ro(&codex)?;
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM threads", [], |r| r.get::<_, i64>(0))?,
            2
        );
        drop(conn);
        fs::remove_dir_all(codex)?;
        Ok(())
    }

    #[test]
    fn conflicting_family_mapping_causes_zero_destructive_changes() -> AppResult<()> {
        let codex = temp_dir("codex-delete-family-conflict");
        let family_id = "family-conflict";
        let active_id = "019d-family-conflict-active";
        let paths_by_id = codex_family_fixture(
            &codex,
            family_id,
            active_id,
            &[FamilyBranchFixture {
                id: active_id,
                archived: false,
            }],
        )?;
        let mut broken_store = family::load(&codex)?;
        broken_store.index.remove(active_id);
        fs::write(
            paths::family_store_path(&codex),
            serde_json::to_vec_pretty(&broken_store)?,
        )?;
        let family_before = fs::read(paths::family_store_path(&codex))?;
        let index_before = fs::read(paths::session_index_path(&codex))?;
        let rollout_before = fs::read(&paths_by_id[active_id])?;
        let lock = family::FamilyLock::default();

        let results = delete_sessions_with_lock(
            Some("codex".to_string()),
            codex.to_string_lossy().into_owned(),
            None,
            vec![active_id.to_string()],
            None,
            &lock,
        )?;

        assert_eq!(results.len(), 1);
        assert!(!results[0].ok);
        assert!(results[0]
            .error
            .as_deref()
            .unwrap_or_default()
            .contains("index"));
        assert_eq!(fs::read(paths::family_store_path(&codex))?, family_before);
        assert_eq!(fs::read(paths::session_index_path(&codex))?, index_before);
        assert_eq!(fs::read(&paths_by_id[active_id])?, rollout_before);
        let conn = rusqlite::Connection::open(paths::state_db_path(&codex)?)?;
        let remaining: i64 = conn.query_row(
            "SELECT COUNT(*) FROM threads WHERE id = ?",
            [active_id],
            |row| row.get(0),
        )?;
        assert_eq!(remaining, 1);

        drop(conn);
        fs::remove_dir_all(codex).ok();
        Ok(())
    }

    #[test]
    fn archive_roundtrip_preserves_family_role_and_refreshes_integrity() -> AppResult<()> {
        let codex = temp_dir("codex-archive-family-roundtrip");
        let family_id = "family-archive-roundtrip";
        let active_id = "019d-family-archive-roundtrip-active";
        let paths_by_id = codex_family_fixture(
            &codex,
            family_id,
            active_id,
            &[FamilyBranchFixture {
                id: active_id,
                archived: false,
            }],
        )?;
        let original_relpath = paths_by_id[active_id]
            .strip_prefix(&codex)
            .expect("fixture rollout belongs to codex dir")
            .to_string_lossy()
            .replace('\\', "/");
        let lock = family::FamilyLock::default();

        set_archived_with_lock(
            Some("codex".to_string()),
            codex.to_string_lossy().into_owned(),
            active_id.to_string(),
            true,
            &lock,
        )?;

        let archived_path = paths::archived_sessions_dir(&codex).join(
            paths_by_id[active_id]
                .file_name()
                .expect("fixture rollout file name"),
        );
        let expected_integrity = family::compute_integrity(&archived_path)?;
        let archived_store = family::load(&codex)?;
        let archived_family = archived_store
            .families
            .get(family_id)
            .expect("family remains after manual archive");
        let archived_branch = archived_family
            .chain
            .iter()
            .find(|branch| branch.id == active_id)
            .expect("active branch remains in family");
        assert_eq!(archived_family.active_id, active_id);
        assert!(matches!(archived_branch.status, BranchStatus::Active));
        assert_eq!(archived_branch.rollout_relpath, original_relpath);
        assert_eq!(
            archived_branch.sha256.as_deref(),
            Some(expected_integrity.0.as_str())
        );
        assert_eq!(archived_branch.line_count, Some(expected_integrity.1));
        // 归档来源账本：family 内的手动归档应同时记录 sha256，与 family store 一致
        let ledger = crate::archive_ledger::load(&codex)?;
        let entry = ledger
            .entries
            .get(active_id)
            .expect("手动归档应记录 ArchiveOrigin::Manual");
        assert_eq!(entry.origin, ArchiveOrigin::Manual);
        assert_eq!(
            entry.sha256.as_deref(),
            Some(expected_integrity.0.as_str()),
            "账本应记录归档后的校验和"
        );

        set_archived_with_lock(
            Some("codex".to_string()),
            codex.to_string_lossy().into_owned(),
            active_id.to_string(),
            false,
            &lock,
        )?;

        let restored_store = family::load(&codex)?;
        let restored_family = restored_store
            .families
            .get(family_id)
            .expect("family remains after unarchive");
        let restored_branch = restored_family
            .chain
            .iter()
            .find(|branch| branch.id == active_id)
            .expect("active branch remains in family");
        assert_eq!(restored_family.active_id, active_id);
        assert!(matches!(restored_branch.status, BranchStatus::Active));
        assert_eq!(restored_branch.rollout_relpath, original_relpath);
        assert_eq!(restored_branch.sha256, None);
        assert_eq!(restored_branch.line_count, None);

        fs::remove_dir_all(codex).ok();
        Ok(())
    }

    #[test]
    fn archiving_active_branch_promotes_only_remaining_unarchived_branch() -> AppResult<()> {
        let codex = temp_dir("codex-archive-family-active-promotion");
        let family_id = "family-archive-active-promotion";
        let historical_id = "019d-family-archive-promotion-historical";
        let active_id = "019d-family-archive-promotion-active";
        codex_family_fixture(
            &codex,
            family_id,
            active_id,
            &[
                FamilyBranchFixture {
                    id: historical_id,
                    archived: true,
                },
                FamilyBranchFixture {
                    id: active_id,
                    archived: false,
                },
            ],
        )?;
        let mut fixture_store = family::load(&codex)?;
        for branch in &mut fixture_store
            .families
            .get_mut(family_id)
            .expect("family fixture")
            .chain
        {
            branch.provider = "openai".to_string();
        }
        family::save(&codex, &fixture_store)?;
        let lock = family::FamilyLock::default();

        // Issue #21: restore the historical branch first, then archive the
        // family active branch. The restored branch is now the only usable
        // branch and must become the family active branch as well.
        set_archived_with_lock(
            Some("codex".to_string()),
            codex.to_string_lossy().into_owned(),
            historical_id.to_string(),
            false,
            &lock,
        )?;
        let restored_store = family::load(&codex)?;
        let restored_family = restored_store
            .families
            .get(family_id)
            .expect("family remains after restoring history");
        assert_eq!(
            restored_family.active_id, active_id,
            "restoring history must not switch away from a still-usable active branch"
        );

        set_archived_with_lock(
            Some("codex".to_string()),
            codex.to_string_lossy().into_owned(),
            active_id.to_string(),
            true,
            &lock,
        )?;

        let store = family::load(&codex)?;
        let family = store
            .families
            .get(family_id)
            .expect("family remains after archive transition");
        assert_eq!(family.active_id, historical_id);
        assert!(matches!(
            family
                .chain
                .iter()
                .find(|branch| branch.id == historical_id)
                .expect("historical branch remains")
                .status,
            BranchStatus::Active
        ));
        assert!(matches!(
            family
                .chain
                .iter()
                .find(|branch| branch.id == active_id)
                .expect("former active branch remains")
                .status,
            BranchStatus::Archived
        ));

        let state = rusqlite::Connection::open(paths::state_db_path(&codex)?)?;
        for (id, expected_archived) in [(historical_id, 0_i64), (active_id, 1_i64)] {
            let archived: i64 = state.query_row(
                "SELECT CAST(archived AS INTEGER) FROM threads WHERE id = ?",
                [id],
                |row| row.get(0),
            )?;
            assert_eq!(archived, expected_archived, "{id}");
        }
        let index_ids = crate::repair::read_session_index_ids(&codex)?;
        assert!(index_ids.contains(historical_id));
        assert!(!index_ids.contains(active_id));

        drop(state);
        fs::remove_dir_all(codex).ok();
        Ok(())
    }

    #[test]
    fn unarchiving_newer_provider_branch_aligns_family_active_with_list() -> AppResult<()> {
        let codex = temp_dir("codex-unarchive-family-representative");
        let family_id = "family-unarchive-representative";
        let active_id = "019d-family-unarchive-representative-active";
        let restored_id = "019d-family-unarchive-representative-restored";
        codex_family_fixture(
            &codex,
            family_id,
            active_id,
            &[
                FamilyBranchFixture {
                    id: active_id,
                    archived: false,
                },
                FamilyBranchFixture {
                    id: restored_id,
                    archived: true,
                },
            ],
        )?;

        let mut fixture_store = family::load(&codex)?;
        for branch in &mut fixture_store
            .families
            .get_mut(family_id)
            .expect("family fixture")
            .chain
        {
            branch.provider = "openai".to_string();
        }
        family::save(&codex, &fixture_store)?;

        let state = rusqlite::Connection::open(paths::state_db_path(&codex)?)?;
        state.execute(
            "UPDATE threads SET updated_at = ?1 WHERE id = ?2",
            params![1770000200_i64, active_id],
        )?;
        state.execute(
            "UPDATE threads SET updated_at = ?1 WHERE id = ?2",
            params![1770000600_i64, restored_id],
        )?;
        drop(state);

        let lock = family::FamilyLock::default();
        set_archived_with_lock(
            Some("codex".to_string()),
            codex.to_string_lossy().into_owned(),
            restored_id.to_string(),
            false,
            &lock,
        )?;

        let store = family::load(&codex)?;
        let family = store
            .families
            .get(family_id)
            .expect("family remains after restoring branch");
        assert_eq!(family.active_id, restored_id);
        assert!(matches!(
            family
                .chain
                .iter()
                .find(|branch| branch.id == restored_id)
                .expect("restored branch remains")
                .status,
            BranchStatus::Active
        ));
        assert!(matches!(
            family
                .chain
                .iter()
                .find(|branch| branch.id == active_id)
                .expect("former active branch remains")
                .status,
            BranchStatus::Archived
        ));

        let state = rusqlite::Connection::open(paths::state_db_path(&codex)?)?;
        for id in [active_id, restored_id] {
            let archived: i64 = state.query_row(
                "SELECT CAST(archived AS INTEGER) FROM threads WHERE id = ?",
                [id],
                |row| row.get(0),
            )?;
            assert_eq!(archived, 0, "{id}");
        }
        let index_ids = crate::repair::read_session_index_ids(&codex)?;
        assert!(index_ids.contains(active_id));
        assert!(index_ids.contains(restored_id));

        drop(state);
        fs::remove_dir_all(codex).ok();
        Ok(())
    }

    #[test]
    fn list_sessions_includes_orphan_archived_rollout() -> AppResult<()> {
        let codex = temp_dir("codex-orphan-archived");
        // threads 表为空，但 archived_sessions/ 有官方归档留下的 rollout
        let _conn = create_codex_threads_table(&codex)?;
        let orphan = codex.join("archived_sessions").join(format!(
            "rollout-2026-05-10T10-00-00-{ARCHIVE_TEST_ID}.jsonl"
        ));
        write_test_rollout(&orphan, ARCHIVE_TEST_ID, "orphan archived hello");

        let sessions = list_sessions(
            Some("codex".into()),
            codex.to_string_lossy().into_owned(),
            None,
        )?;
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].id, ARCHIVE_TEST_ID);
        assert!(sessions[0].archived, "补扫出的归档会话应标记 archived");
        assert_eq!(sessions[0].first_user_message, "orphan archived hello");

        fs::remove_dir_all(&codex).ok();
        Ok(())
    }

    #[test]
    fn delete_orphan_archived_rollout_succeeds() -> AppResult<()> {
        let codex = temp_dir("codex-del-orphan-archived");
        let _conn = create_codex_threads_table(&codex)?;
        let orphan = codex.join("archived_sessions").join(format!(
            "rollout-2026-05-10T10-00-00-{ARCHIVE_TEST_ID}.jsonl"
        ));
        write_test_rollout(&orphan, ARCHIVE_TEST_ID, "to delete");

        let result = delete_one(&codex, ARCHIVE_TEST_ID)?;
        assert!(result.ok, "threads 无记录但删掉了文件也应算成功");
        assert!(result.rollout_deleted);
        assert_eq!(result.threads_rows_deleted, 0);
        assert!(!orphan.exists());

        fs::remove_dir_all(&codex).ok();
        Ok(())
    }

    #[test]
    fn delete_paginated_codex_session_clears_thread_history_projection() -> AppResult<()> {
        let codex = temp_dir("codex-delete-paginated-history");
        let rollout = archive_fixture(&codex);
        let other_id = "019d-history-other-7000-8000-000000000002";
        create_thread_history_fixture(&codex, &[ARCHIVE_TEST_ID, other_id])?;

        let result = delete_one(&codex, ARCHIVE_TEST_ID)?;

        assert!(result.ok, "{:?}", result.error);
        assert_eq!(result.history_rows_deleted, 4);
        assert_eq!(thread_history_rows(&codex, ARCHIVE_TEST_ID)?, 0);
        assert_eq!(thread_history_rows(&codex, other_id)?, 4);
        assert!(!rollout.exists());
        fs::remove_dir_all(&codex).ok();
        Ok(())
    }

    #[test]
    fn delete_clears_projection_rows_keyed_by_rollout_filename_uuid() -> AppResult<()> {
        let codex = temp_dir("codex-delete-rollout-uuid-history");
        let logical_id = "logical-thread-id";
        let rollout_id = "019d0000-1111-7000-8000-000000000001";
        let rollout = codex
            .join("sessions/2026/05/10")
            .join(format!("rollout-2026-05-10T10-00-00-{rollout_id}.jsonl"));
        write_test_rollout(&rollout, rollout_id, "replacement rollout");
        let state = create_codex_threads_table(&codex)?;
        state.execute(
            "INSERT INTO threads (
                id, rollout_path, cwd, title, first_user_message, model, reasoning_effort,
                tokens_used, created_at, updated_at, archived, archived_at, git_branch, source,
                agent_nickname, agent_role
            ) VALUES (?1, ?2, 'F:\\w', ?1, ?1, 'gpt-5', NULL, 0,
                1770000000, 1770000300, 0, NULL, NULL, NULL, NULL, NULL)",
            params![logical_id, rollout.to_string_lossy().into_owned()],
        )?;
        drop(state);
        create_thread_history_fixture(&codex, &[rollout_id])?;

        let result = delete_one(&codex, logical_id)?;

        assert!(result.ok, "{:?}", result.error);
        assert_eq!(result.history_rows_deleted, 4);
        assert_eq!(thread_history_rows(&codex, rollout_id)?, 0);
        assert!(!rollout.exists());
        fs::remove_dir_all(&codex).ok();
        Ok(())
    }

    #[test]
    fn delete_replacement_chain_removes_every_rollout_and_projection() -> AppResult<()> {
        let codex = temp_dir("codex-delete-replacement-chain");
        let logical_id = "019d1000-1111-7000-8000-000000000001";
        let replacement_ids = [
            "019d1000-1111-7000-8000-000000000002",
            "019d1000-1111-7000-8000-000000000003",
            "019d1000-1111-7000-8000-000000000004",
        ];
        let rollout_dir = codex.join("sessions/2026/05/10");
        let root_rollout =
            rollout_dir.join(format!("rollout-2026-05-10T10-00-00-{logical_id}.jsonl"));
        write_test_rollout(&root_rollout, logical_id, "chain root");

        let mut chain_rollouts = vec![root_rollout];
        let mut history_base_id = logical_id;
        for (index, replacement_id) in replacement_ids.iter().enumerate() {
            let rollout = rollout_dir.join(format!(
                "rollout-2026-05-10T10-00-0{}-{logical_id}_{replacement_id}.jsonl",
                index + 1
            ));
            write_history_base_rollout(&rollout, logical_id, history_base_id)?;
            chain_rollouts.push(rollout);
            history_base_id = replacement_id;
        }

        let state = create_codex_threads_table(&codex)?;
        state.execute(
            "INSERT INTO threads (
                id, rollout_path, cwd, title, first_user_message, model, reasoning_effort,
                tokens_used, created_at, updated_at, archived, archived_at, git_branch, source,
                agent_nickname, agent_role
            ) VALUES (?1, ?2, 'F:\\w', ?1, ?1, 'gpt-5', NULL, 0,
                1770000000, 1770000300, 0, NULL, NULL, NULL, NULL, NULL)",
            params![
                logical_id,
                chain_rollouts
                    .last()
                    .expect("replacement chain has a current rollout")
                    .to_string_lossy()
                    .into_owned()
            ],
        )?;
        drop(state);

        let other_id = "019d1000-1111-7000-8000-000000000099";
        let mut projected_ids = vec![logical_id];
        projected_ids.extend(replacement_ids);
        projected_ids.push(other_id);
        create_thread_history_fixture(&codex, &projected_ids)?;

        let result = delete_one(&codex, logical_id)?;

        assert!(result.ok, "{:?}", result.error);
        assert_eq!(result.history_rows_deleted, 16);
        assert!(chain_rollouts.iter().all(|rollout| !rollout.exists()));
        for id in projected_ids.iter().take(projected_ids.len() - 1) {
            assert_eq!(thread_history_rows(&codex, id)?, 0, "projection for {id}");
        }
        assert_eq!(thread_history_rows(&codex, other_id)?, 4);
        fs::remove_dir_all(&codex).ok();
        Ok(())
    }

    #[test]
    fn dual_db_delete_handles_history_before_realtime_migration_and_honors_log_dir() -> AppResult<()>
    {
        let codex = temp_dir("dual-db-legacy-history");
        let nested = codex.join("sqlite");
        let custom_logs = codex.join("logs");
        fs::create_dir_all(&custom_logs)?;
        fs::write(codex.join("config.toml"), "log_dir = 'logs'\n")?;
        for (dir, version) in [(&codex, 64), (&nested, 37)] {
            let state = create_codex_threads_table(dir)?;
            state.execute_batch(
                "CREATE TABLE _sqlx_migrations (version INTEGER, success INTEGER);",
            )?;
            state.execute("INSERT INTO _sqlx_migrations VALUES (?1, 1)", [version])?;
            state.execute(
                "INSERT INTO threads (id, updated_at) VALUES ('old', ?1)",
                [100 - version],
            )?;
            create_thread_history_fixture(dir, &["old", "keep"])?;
            let history = rusqlite::Connection::open(dir.join("thread_history_1.sqlite"))?;
            history.execute_batch(
                "DROP TABLE thread_realtime_items;
                 CREATE TABLE _sqlx_migrations(version INTEGER PRIMARY KEY, success BOOLEAN);
                 INSERT INTO _sqlx_migrations VALUES (4, 1);",
            )?;
        }
        for dir in [&codex, &nested, &custom_logs] {
            rusqlite::Connection::open(dir.join("logs_2.sqlite"))?.execute_batch(
                "CREATE TABLE logs(thread_id TEXT); INSERT INTO logs VALUES ('old'), ('keep');",
            )?;
        }
        let result = delete_one(&codex, "old")?;
        assert!(result.ok, "{:?}", result.error);
        assert_eq!(
            (
                result.threads_rows_deleted,
                result.history_rows_deleted,
                result.logs_rows_deleted
            ),
            (1, 3, 1)
        );
        for (dir, count) in [(&codex, 0), (&nested, 1)] {
            for (name, table, key) in [
                ("state_5", "threads", "id"),
                ("thread_history_1", "thread_turns", "thread_id"),
            ] {
                let db = rusqlite::Connection::open(dir.join(format!("{name}.sqlite")))?;
                assert_eq!(
                    db.query_row(
                        &format!("SELECT count(*) FROM {table} WHERE {key}='old'"),
                        [],
                        |r| r.get::<_, i64>(0)
                    )?,
                    count
                );
            }
        }
        for dir in [&codex, &nested, &custom_logs] {
            let db = rusqlite::Connection::open(dir.join("logs_2.sqlite"))?;
            assert_eq!(
                db.query_row("SELECT count(*) FROM logs", [], |r| r.get::<_, i64>(0))?,
                if dir == &custom_logs { 1 } else { 2 }
            );
        }
        fs::remove_dir_all(codex)?;
        Ok(())
    }

    #[test]
    fn delete_rejects_missing_realtime_table_after_its_migration() -> AppResult<()> {
        let codex = temp_dir("codex-delete-missing-realtime");
        let rollout = archive_fixture(&codex);
        create_thread_history_fixture(&codex, &[ARCHIVE_TEST_ID])?;
        rusqlite::Connection::open(codex.join("thread_history_1.sqlite"))?.execute_batch(
            "DROP TABLE thread_realtime_items;
             CREATE TABLE _sqlx_migrations(version INTEGER PRIMARY KEY, success BOOLEAN);
             INSERT INTO _sqlx_migrations VALUES (5, 1);",
        )?;
        let error = delete_one(&codex, ARCHIVE_TEST_ID).unwrap_err();
        assert!(error.to_string().contains("thread_realtime_items"));
        assert!(rollout.exists());
        fs::remove_dir_all(codex)?;
        Ok(())
    }

    #[test]
    fn delete_rejects_incomplete_thread_history_schema_without_mutation() -> AppResult<()> {
        let codex = temp_dir("codex-delete-broken-history-schema");
        let rollout = archive_fixture(&codex);
        let history = rusqlite::Connection::open(codex.join("thread_history_1.sqlite"))?;
        history.execute("CREATE TABLE thread_turns (thread_id TEXT NOT NULL)", [])?;
        history.execute(
            "INSERT INTO thread_turns (thread_id) VALUES (?1)",
            [ARCHIVE_TEST_ID],
        )?;
        drop(history);
        let rollout_before = fs::read(&rollout)?;
        let state_before = fs::read(paths::state_db_path(&codex)?)?;

        let error = delete_one(&codex, ARCHIVE_TEST_ID)
            .expect_err("incomplete thread history schema must reject deletion");

        assert!(
            error.to_string().contains("缺少 thread_items 表"),
            "{error}"
        );
        assert_eq!(fs::read(&rollout)?, rollout_before);
        assert_eq!(fs::read(paths::state_db_path(&codex)?)?, state_before);
        let history = rusqlite::Connection::open(codex.join("thread_history_1.sqlite"))?;
        let rows: i64 = history.query_row(
            "SELECT COUNT(*) FROM thread_turns WHERE thread_id = ?1",
            [ARCHIVE_TEST_ID],
            |row| row.get(0),
        )?;
        assert_eq!(rows, 1);
        drop(history);
        fs::remove_dir_all(&codex).ok();
        Ok(())
    }

    #[test]
    fn delete_rejects_parent_still_referenced_by_unselected_history_base() -> AppResult<()> {
        let codex = temp_dir("codex-delete-history-base-guard");
        let parent_rollout = archive_fixture(&codex);
        let child_id = "019d-history-base-child-7000-8000-000000000002";
        let child_rollout = codex
            .join("sessions/2026/05/10")
            .join(format!("rollout-2026-05-10T10-00-01-{child_id}.jsonl"));
        write_history_base_rollout(&child_rollout, child_id, ARCHIVE_TEST_ID)?;
        let parent_before = fs::read(&parent_rollout)?;

        let error = delete_one(&codex, ARCHIVE_TEST_ID)
            .expect_err("unselected paginated child must protect its history base");

        assert!(error.to_string().contains("history_base"), "{error}");
        assert_eq!(fs::read(&parent_rollout)?, parent_before);
        assert!(child_rollout.is_file());
        fs::remove_dir_all(&codex).ok();
        Ok(())
    }

    #[test]
    fn history_base_guard_recognizes_replacement_rollout_filename_uuid() -> AppResult<()> {
        let codex = temp_dir("codex-delete-replacement-history-base-guard");
        let logical_id = "logical-parent-thread";
        let rollout_id = "019d0000-1111-7000-8000-000000000003";
        let parent_rollout = codex
            .join("sessions/2026/05/10")
            .join(format!("rollout-2026-05-10T10-00-00-{rollout_id}.jsonl"));
        write_test_rollout(&parent_rollout, rollout_id, "replacement parent");
        let state = create_codex_threads_table(&codex)?;
        state.execute(
            "INSERT INTO threads (
                id, rollout_path, cwd, title, first_user_message, model, reasoning_effort,
                tokens_used, created_at, updated_at, archived, archived_at, git_branch, source,
                agent_nickname, agent_role
            ) VALUES (?1, ?2, 'F:\\w', ?1, ?1, 'gpt-5', NULL, 0,
                1770000000, 1770000300, 0, NULL, NULL, NULL, NULL, NULL)",
            params![logical_id, parent_rollout.to_string_lossy().into_owned()],
        )?;
        drop(state);
        let child_id = "replacement-history-child";
        let child_rollout = codex
            .join("sessions/2026/05/10")
            .join(format!("rollout-{child_id}.jsonl"));
        write_history_base_rollout(&child_rollout, child_id, rollout_id)?;

        let error = delete_one(&codex, logical_id)
            .expect_err("replacement rollout UUID must remain protected by history_base");

        assert!(error.to_string().contains(rollout_id), "{error}");
        assert!(parent_rollout.is_file());
        assert!(child_rollout.is_file());
        fs::remove_dir_all(&codex).ok();
        Ok(())
    }

    #[test]
    fn history_base_guard_protects_intermediate_replacement_rollout() -> AppResult<()> {
        let codex = temp_dir("codex-delete-intermediate-replacement-guard");
        let logical_id = "019d2000-1111-7000-8000-000000000001";
        let intermediate_id = "019d2000-1111-7000-8000-000000000002";
        let current_id = "019d2000-1111-7000-8000-000000000003";
        let external_id = "019d2000-1111-7000-8000-000000000004";
        let rollout_dir = codex.join("sessions/2026/05/10");
        let root_rollout = rollout_dir.join(format!("rollout-root-{logical_id}.jsonl"));
        let intermediate_rollout = rollout_dir.join(format!(
            "rollout-middle-{logical_id}_{intermediate_id}.jsonl"
        ));
        let current_rollout =
            rollout_dir.join(format!("rollout-current-{logical_id}_{current_id}.jsonl"));
        let external_rollout = rollout_dir.join(format!("rollout-external-{external_id}.jsonl"));
        write_test_rollout(&root_rollout, logical_id, "chain root");
        write_history_base_rollout(&intermediate_rollout, logical_id, logical_id)?;
        write_history_base_rollout(&current_rollout, logical_id, intermediate_id)?;
        write_history_base_rollout(&external_rollout, external_id, intermediate_id)?;

        let state = create_codex_threads_table(&codex)?;
        state.execute(
            "INSERT INTO threads (
                id, rollout_path, cwd, title, first_user_message, model, reasoning_effort,
                tokens_used, created_at, updated_at, archived, archived_at, git_branch, source,
                agent_nickname, agent_role
            ) VALUES (?1, ?2, 'F:\\w', ?1, ?1, 'gpt-5', NULL, 0,
                1770000000, 1770000300, 0, NULL, NULL, NULL, NULL, NULL)",
            params![logical_id, current_rollout.to_string_lossy().into_owned()],
        )?;
        drop(state);

        let error = delete_one(&codex, logical_id)
            .expect_err("an external child must protect every replacement segment");

        assert!(error.to_string().contains(intermediate_id), "{error}");
        assert!(root_rollout.is_file());
        assert!(intermediate_rollout.is_file());
        assert!(current_rollout.is_file());
        assert!(external_rollout.is_file());
        fs::remove_dir_all(&codex).ok();
        Ok(())
    }

    #[test]
    fn delete_allows_parent_and_history_base_child_in_same_batch() -> AppResult<()> {
        let codex = temp_dir("codex-delete-history-base-batch");
        let parent_rollout = archive_fixture(&codex);
        let child_id = "019d-history-base-batch-7000-8000-000000000002";
        let child_rollout = codex
            .join("sessions/2026/05/10")
            .join(format!("rollout-2026-05-10T10-00-01-{child_id}.jsonl"));
        write_history_base_rollout(&child_rollout, child_id, ARCHIVE_TEST_ID)?;

        let outcomes = delete_codex_artifacts_batch_with_family_store(
            &codex,
            &[ARCHIVE_TEST_ID.to_string(), child_id.to_string()],
            None,
        )?;

        assert_eq!(outcomes.len(), 2);
        assert!(outcomes.iter().all(|outcome| outcome.ok));
        assert!(!parent_rollout.exists());
        assert!(!child_rollout.exists());
        fs::remove_dir_all(&codex).ok();
        Ok(())
    }

    #[test]
    fn delete_codex_session_clears_only_its_project_state() -> AppResult<()> {
        let codex = temp_dir("codex-delete-project-state");
        let rollout = archive_fixture(&codex);
        let other_id = "019d-project-state-other-7000-8000-000000000002";
        write_codex_project_state_fixture(&codex, &[ARCHIVE_TEST_ID, other_id])?;

        let result = delete_one(&codex, ARCHIVE_TEST_ID)?;

        assert!(result.ok, "{:?}", result.error);
        assert!(!rollout.exists());
        assert_codex_project_state_membership(&codex, ARCHIVE_TEST_ID, false)?;
        assert_codex_project_state_membership(&codex, other_id, true)?;

        fs::remove_dir_all(&codex).ok();
        Ok(())
    }

    #[test]
    fn delete_codex_while_desktop_running_clears_cache_and_defers_global_state() -> AppResult<()> {
        let codex = temp_dir("codex-delete-running-desktop");
        let rollout = archive_fixture(&codex);
        let other_id = "019d-desktop-cache-other-7000-8000-000000000002";
        write_codex_project_state_fixture(&codex, &[ARCHIVE_TEST_ID])?;
        write_codex_desktop_thread_cache_fixture(&codex, &[ARCHIVE_TEST_ID, other_id])?;
        let global_state_path = paths::codex_global_state_json_path(&codex);
        let global_state_before = fs::read(&global_state_path)?;
        let _desktop = crate::codex_projects::DesktopTestProbeGuard::running();

        let writing = rollout.clone();
        crate::codex_activity::during_observation(move || {
            let mut bytes = fs::read(&writing).unwrap();
            bytes.extend_from_slice(b"\n");
            fs::write(writing, bytes).unwrap();
        });
        let busy =
            delete_one(&codex, ARCHIVE_TEST_ID).expect_err("a writing session must not be deleted");
        assert!(matches!(busy, AppError::SessionBusy(_)), "{busy}");
        assert!(rollout.is_file());
        assert_eq!(desktop_thread_cache_rows(&codex, ARCHIVE_TEST_ID)?, (1, 1));
        assert_eq!(fs::read(&global_state_path)?, global_state_before);

        let result = delete_one(&codex, ARCHIVE_TEST_ID)?;

        assert!(result.ok, "{:?}", result.error);
        assert!(result.desktop_restart_required);
        assert!(!rollout.exists());
        assert_eq!(fs::read(&global_state_path)?, global_state_before);
        let state = state_db::open_ro(&codex)?;
        let remaining: i64 = state.query_row(
            "SELECT COUNT(*) FROM threads WHERE id = ?",
            [ARCHIVE_TEST_ID],
            |row| row.get(0),
        )?;
        assert_eq!(remaining, 0);
        assert_eq!(desktop_thread_cache_rows(&codex, ARCHIVE_TEST_ID)?, (0, 0));
        assert_eq!(desktop_thread_cache_rows(&codex, other_id)?, (1, 1));

        drop(state);
        fs::remove_dir_all(&codex).ok();
        Ok(())
    }

    #[test]
    fn delete_codex_session_removes_archive_ledger_entry() -> AppResult<()> {
        let codex = temp_dir("codex-delete-archive-ledger");
        let rollout = archive_fixture(&codex);
        // 先模拟一次手动归档，让账本里有 Manual 记录（C5 前提）
        crate::archive_ledger::record(
            &codex,
            ARCHIVE_TEST_ID,
            ArchiveOrigin::Manual,
            Some(1770000300),
            Some(rollout.to_string_lossy().into_owned()),
            None,
        )?;
        assert_eq!(
            crate::archive_ledger::origin_for(&codex, ARCHIVE_TEST_ID),
            Some(ArchiveOrigin::Manual)
        );

        let result = delete_one(&codex, ARCHIVE_TEST_ID)?;

        assert!(result.ok, "{:?}", result.error);
        assert!(!rollout.exists());
        // C5：删除会话后账本记录必须同步清除（M3 一致），否则归档视图残留幽灵来源
        assert_eq!(
            crate::archive_ledger::origin_for(&codex, ARCHIVE_TEST_ID),
            None
        );

        fs::remove_dir_all(&codex).ok();
        Ok(())
    }

    #[test]
    fn deleting_a_parent_preserves_its_outgoing_edge_for_orphan_cleanup() -> AppResult<()> {
        let codex = temp_dir("codex-delete-parent-edge");
        archive_fixture(&codex);
        let child_id = "019d-child-edge-7000-8000-000000000002";
        let child_rollout = codex
            .join("sessions/2026/05/10")
            .join(format!("rollout-2026-05-10T10-00-01-{child_id}.jsonl"));
        write_test_rollout(&child_rollout, child_id, "child");
        let state = state_db::open(&codex)?;
        state.execute(
            "ALTER TABLE threads ADD COLUMN model_provider TEXT NOT NULL DEFAULT 'openai'",
            [],
        )?;
        state.execute(
            "INSERT INTO threads (
                id, rollout_path, cwd, title, first_user_message, model, reasoning_effort,
                tokens_used, created_at, updated_at, archived, archived_at, git_branch, source,
                agent_nickname, agent_role
            ) VALUES (?1, ?2, 'F:\\w', 'child', 'child', 'gpt-5', NULL, 0,
                1770000001, 1770000301, 0, NULL, NULL, 'subagent', NULL, NULL)",
            (child_id, child_rollout.to_string_lossy().into_owned()),
        )?;
        state.execute(
            "CREATE TABLE thread_spawn_edges (
                parent_thread_id TEXT NOT NULL,
                child_thread_id TEXT NOT NULL PRIMARY KEY,
                status TEXT NOT NULL
            )",
            [],
        )?;
        state.execute(
            "INSERT INTO thread_spawn_edges (parent_thread_id, child_thread_id, status)
             VALUES (?1, ?2, 'completed')",
            (ARCHIVE_TEST_ID, child_id),
        )?;
        drop(state);

        let result = delete_one(&codex, ARCHIVE_TEST_ID)?;

        assert!(result.ok, "{:?}", result.error);
        assert!(child_rollout.is_file());
        let state = state_db::open_ro(&codex)?;
        let edge_rows: i64 = state.query_row(
            "SELECT COUNT(*) FROM thread_spawn_edges
             WHERE parent_thread_id = ?1 AND child_thread_id = ?2",
            (ARCHIVE_TEST_ID, child_id),
            |row| row.get(0),
        )?;
        assert_eq!(edge_rows, 1);
        drop(state);
        let diagnostic = crate::repair::diagnose_codex_state(codex.to_string_lossy().into_owned())?;
        assert_eq!(diagnostic.orphan_subagent_ids, vec![child_id.to_string()]);
        fs::remove_dir_all(&codex).ok();
        Ok(())
    }

    #[test]
    fn delete_codex_family_clears_project_state_for_every_branch() -> AppResult<()> {
        let codex = temp_dir("codex-delete-family-project-state");
        let family_id = "family-project-state";
        let archived_id = "019d-family-project-state-history";
        let active_id = "019d-family-project-state-active";
        let other_id = "019d-family-project-state-other";
        codex_family_fixture(
            &codex,
            family_id,
            active_id,
            &[
                FamilyBranchFixture {
                    id: archived_id,
                    archived: true,
                },
                FamilyBranchFixture {
                    id: active_id,
                    archived: false,
                },
            ],
        )?;
        write_codex_project_state_fixture(&codex, &[archived_id, active_id, other_id])?;

        let results = delete_sessions_with_lock(
            Some("codex".to_string()),
            codex.to_string_lossy().into_owned(),
            None,
            vec![active_id.to_string()],
            None,
            &family::FamilyLock::default(),
        )?;

        assert_eq!(results.len(), 1);
        assert!(results[0].ok, "{:?}", results[0].error);
        assert_codex_project_state_membership(&codex, archived_id, false)?;
        assert_codex_project_state_membership(&codex, active_id, false)?;
        assert_codex_project_state_membership(&codex, other_id, true)?;

        fs::remove_dir_all(&codex).ok();
        Ok(())
    }

    #[test]
    fn batch_delete_codex_sessions_clears_each_project_state_entry() -> AppResult<()> {
        let codex = temp_dir("codex-batch-delete-project-state");
        let first_id = "019d-batch-project-state-first";
        let second_id = "019d-batch-project-state-second";
        let first = codex
            .join("sessions/2026/05/10")
            .join(format!("rollout-2026-05-10T10-00-00-{first_id}.jsonl"));
        let second = codex
            .join("sessions/2026/05/10")
            .join(format!("rollout-2026-05-10T10-00-00-{second_id}.jsonl"));
        write_test_rollout(&first, first_id, "first");
        write_test_rollout(&second, second_id, "second");
        let conn = create_codex_threads_table(&codex)?;
        for (id, rollout) in [(first_id, &first), (second_id, &second)] {
            conn.execute(
                "INSERT INTO threads (
                    id, rollout_path, cwd, title, first_user_message, model, reasoning_effort,
                    tokens_used, created_at, updated_at, archived, archived_at, git_branch, source,
                    agent_nickname, agent_role
                ) VALUES (?1, ?2, 'F:\\work', ?1, ?1, 'gpt-5', NULL, 0,
                    1770000000, 1770000300, 0, NULL, NULL, NULL, NULL, NULL)",
                params![id, rollout.to_string_lossy().into_owned()],
            )?;
        }
        drop(conn);
        write_codex_project_state_fixture(&codex, &[first_id, second_id])?;

        let results = delete_sessions_with_lock(
            Some("codex".to_string()),
            codex.to_string_lossy().into_owned(),
            None,
            vec![first_id.to_string(), second_id.to_string()],
            None,
            &family::FamilyLock::default(),
        )?;

        assert_eq!(results.len(), 2);
        assert!(results.iter().all(|result| result.ok));
        assert_codex_project_state_membership(&codex, first_id, false)?;
        assert_codex_project_state_membership(&codex, second_id, false)?;

        fs::remove_dir_all(&codex).ok();
        Ok(())
    }

    #[test]
    fn delete_codex_rejects_broken_project_state_before_core_removal() -> AppResult<()> {
        let codex = temp_dir("codex-delete-project-state-failure");
        let rollout = archive_fixture(&codex);
        let index_path = paths::session_index_path(&codex);
        let state_path = paths::state_db_path(&codex)?;
        let global_state_path = paths::codex_global_state_json_path(&codex);
        fs::write(&global_state_path, "{broken global state")?;
        let rollout_before = fs::read(&rollout)?;
        let index_before = fs::read(&index_path)?;
        let state_before = fs::read(&state_path)?;
        let global_before = fs::read(&global_state_path)?;

        let error = delete_one(&codex, ARCHIVE_TEST_ID)
            .expect_err("broken project state must abort before deleting Core data");

        assert!(error.to_string().contains("全局状态 JSON 损坏"), "{error}");
        assert_eq!(fs::read(&rollout)?, rollout_before);
        assert_eq!(fs::read(&index_path)?, index_before);
        assert_eq!(fs::read(&state_path)?, state_before);
        assert_eq!(fs::read(&global_state_path)?, global_before);
        let state = state_db::open_ro(&codex)?;
        let remaining: i64 = state.query_row(
            "SELECT COUNT(*) FROM threads WHERE id = ?",
            [ARCHIVE_TEST_ID],
            |row| row.get(0),
        )?;
        assert_eq!(remaining, 1);

        drop(state);
        fs::remove_dir_all(&codex).ok();
        Ok(())
    }

    #[test]
    fn delete_codex_keeps_core_deletion_when_desktop_starts_after_preflight() -> AppResult<()> {
        let codex = temp_dir("codex-delete-desktop-race-rollback");
        let rollout = archive_fixture(&codex);
        write_codex_project_state_fixture(&codex, &[ARCHIVE_TEST_ID])?;
        let logs = rusqlite::Connection::open(codex.join("logs_2.sqlite"))?;
        logs.execute(
            "CREATE TABLE logs (id INTEGER PRIMARY KEY, thread_id TEXT NOT NULL)",
            [],
        )?;
        logs.execute(
            "INSERT INTO logs (thread_id) VALUES (?1)",
            [ARCHIVE_TEST_ID],
        )?;
        drop(logs);

        let index_path = paths::session_index_path(&codex);
        let global_path = paths::codex_global_state_json_path(&codex);
        let global_before = fs::read(&global_path)?;
        // batch pre-check, mutation-entry check, then the final pre-CAS check observes Desktop.
        let _desktop = crate::codex_projects::DesktopTestProbeGuard::running_after_not_running(2);

        let result = delete_one(&codex, ARCHIVE_TEST_ID)?;
        assert!(result.ok && result.desktop_restart_required);
        assert!(!rollout.exists());
        assert!(!fs::read_to_string(&index_path)?.contains(ARCHIVE_TEST_ID));
        assert_eq!(fs::read(&global_path)?, global_before);
        let state = state_db::open_ro(&codex)?;
        let threads: i64 = state.query_row(
            "SELECT COUNT(*) FROM threads WHERE id = ?1",
            [ARCHIVE_TEST_ID],
            |row| row.get(0),
        )?;
        assert_eq!(threads, 0);
        let logs = logs_db::open_ro(&codex)?;
        let log_rows: i64 = logs.query_row(
            "SELECT COUNT(*) FROM logs WHERE thread_id = ?1",
            [ARCHIVE_TEST_ID],
            |row| row.get(0),
        )?;
        assert_eq!(log_rows, 0);
        drop((state, logs));
        fs::remove_dir_all(&codex).ok();
        Ok(())
    }

    #[test]
    fn delete_codex_family_rolls_back_every_branch_when_project_cas_exhausts() -> AppResult<()> {
        let codex = temp_dir("codex-delete-family-project-cas-rollback");
        let family_id = "family-project-cas-rollback";
        let archived_id = "019d-family-project-cas-rollback-history";
        let active_id = "019d-family-project-cas-rollback-active";
        let paths_by_id = codex_family_fixture(
            &codex,
            family_id,
            active_id,
            &[
                FamilyBranchFixture {
                    id: archived_id,
                    archived: true,
                },
                FamilyBranchFixture {
                    id: active_id,
                    archived: false,
                },
            ],
        )?;
        write_codex_project_state_fixture(&codex, &[archived_id, active_id])?;
        let rollout_before = paths_by_id
            .iter()
            .map(|(id, path)| Ok((id.to_string(), fs::read(path)?)))
            .collect::<AppResult<HashMap<_, _>>>()?;
        let index_path = paths::session_index_path(&codex);
        let index_before = fs::read(&index_path)?;
        let family_path = paths::family_store_path(&codex);
        let family_before = fs::read(&family_path)?;
        let _conflict = crate::codex_projects::StateWriteConflictTestGuard::all_attempts();

        let results = delete_sessions_with_lock(
            Some("codex".to_string()),
            codex.to_string_lossy().into_owned(),
            None,
            vec![active_id.to_string()],
            None,
            &family::FamilyLock::default(),
        )?;

        assert_eq!(results.len(), 1);
        assert!(!results[0].ok);
        assert!(results[0]
            .error
            .as_deref()
            .unwrap_or_default()
            .contains("发生变化"));
        for (id, path) in &paths_by_id {
            assert_eq!(fs::read(path)?, rollout_before[id]);
        }
        assert_eq!(fs::read(&index_path)?, index_before);
        assert_eq!(fs::read(&family_path)?, family_before);
        let state = state_db::open_ro(&codex)?;
        let rows: i64 = state.query_row(
            "SELECT COUNT(*) FROM threads WHERE id IN (?1, ?2)",
            params![archived_id, active_id],
            |row| row.get(0),
        )?;
        assert_eq!(rows, 2);
        assert_codex_project_state_membership(&codex, archived_id, true)?;
        assert_codex_project_state_membership(&codex, active_id, true)?;
        let global: serde_json::Value =
            serde_json::from_slice(&fs::read(paths::codex_global_state_json_path(&codex))?)?;
        assert_eq!(global["test-concurrent-write"], 3);

        drop(state);
        fs::remove_dir_all(&codex).ok();
        Ok(())
    }

    #[test]
    fn move_paginated_session_guards_history_base_parent_and_invalidates_projection_and_turn_metadata(
    ) -> AppResult<()> {
        check_paginated_move_projection(true)?;
        check_paginated_move_projection(false)
    }

    fn check_paginated_move_projection(realtime: bool) -> AppResult<()> {
        use rusqlite::Connection;
        let codex = temp_dir("move-paginated-guard-and-invalidate");
        let old_dir = codex.join("work-old");
        let new_dir = codex.join("work-new");
        fs::create_dir_all(&old_dir)?;
        fs::create_dir_all(&new_dir)?;
        let sessions_dir = codex.join("sessions/2026/12/14");
        fs::create_dir_all(&sessions_dir)?;

        let parent_id = "01a273f9-74d5-7c13-b6b2-0b3f8482a241";
        let child_id = "01a273f9-74d5-7c13-b6b2-0b3f8482a242";
        let parent_rollout =
            sessions_dir.join(format!("rollout-2026-12-14T10-00-00-{parent_id}.jsonl"));
        let child_rollout =
            sessions_dir.join(format!("rollout-2026-12-14T10-05-00-{child_id}.jsonl"));

        let parent_content = format!(
            "{}\n{}\n",
            serde_json::json!({
                "timestamp": "2026-12-14T10:00:00Z",
                "ordinal": 0,
                "type": "session_meta",
                "payload": {
                    "id": parent_id,
                    "history_mode": "paginated",
                    "cwd": old_dir.to_string_lossy(),
                    "model_provider": "openai"
                }
            }),
            serde_json::json!({
                "timestamp": "2026-12-14T10:00:01Z",
                "ordinal": 1,
                "type": "turn_context",
                "payload": {"cwd": old_dir.to_string_lossy()}
            }),
        );
        let child_content = format!(
            "{}\n",
            serde_json::json!({
                "timestamp": "2026-12-14T10:05:00Z",
                "ordinal": 0,
                "type": "session_meta",
                "payload": {
                    "id": child_id,
                    "history_mode": "paginated",
                    "cwd": old_dir.to_string_lossy(),
                    "model_provider": "openai",
                    "history_base": {
                        "thread_id": parent_id,
                        "end_ordinal_exclusive": 2,
                        "end_byte_offset": parent_content.len()
                    }
                }
            }),
        );
        fs::write(&parent_rollout, &parent_content)?;
        fs::write(&child_rollout, &child_content)?;

        {
            let state = Connection::open(codex.join("state_5.sqlite"))?;
            state.execute_batch(
                "CREATE TABLE threads (
                    id TEXT PRIMARY KEY,
                    rollout_path TEXT NOT NULL,
                    created_at INTEGER NOT NULL DEFAULT 0,
                    updated_at INTEGER NOT NULL DEFAULT 0,
                    source TEXT NOT NULL DEFAULT 'cli',
                    model_provider TEXT NOT NULL DEFAULT 'openai',
                    cwd TEXT NOT NULL DEFAULT '',
                    title TEXT NOT NULL DEFAULT '',
                    sandbox_policy TEXT NOT NULL DEFAULT '{}',
                    approval_mode TEXT NOT NULL DEFAULT 'on-request',
                    tokens_used INTEGER NOT NULL DEFAULT 0,
                    has_user_event INTEGER NOT NULL DEFAULT 1,
                    archived INTEGER NOT NULL DEFAULT 0,
                    archived_at INTEGER,
                    git_sha TEXT,
                    git_branch TEXT,
                    git_origin_url TEXT,
                    cli_version TEXT NOT NULL DEFAULT '',
                    first_user_message TEXT NOT NULL DEFAULT '',
                    agent_nickname TEXT,
                    agent_role TEXT,
                    memory_mode TEXT NOT NULL DEFAULT 'enabled',
                    model TEXT,
                    reasoning_effort TEXT,
                    agent_path TEXT,
                    created_at_ms INTEGER NOT NULL DEFAULT 0,
                    updated_at_ms INTEGER NOT NULL DEFAULT 0,
                    history_mode TEXT NOT NULL DEFAULT 'paginated'
                );",
            )?;
            for (tid, p) in [(parent_id, &parent_rollout), (child_id, &child_rollout)] {
                state.execute(
                    "INSERT INTO threads (id, rollout_path, cwd, title, first_user_message, history_mode) VALUES (?1, ?2, ?3, 't', 'hi', 'paginated')",
                    params![tid, p.to_string_lossy().as_ref(), old_dir.to_string_lossy().as_ref()],
                )?;
            }
        }
        {
            let hist = Connection::open(codex.join("thread_history_1.sqlite"))?;
            hist.execute_batch(
                "CREATE TABLE thread_turns (thread_id TEXT, turn_id TEXT);
                 CREATE TABLE thread_items (thread_id TEXT, turn_id TEXT, item_id TEXT);
                 CREATE TABLE thread_realtime_items (thread_id TEXT, item_id TEXT);
                 CREATE TABLE thread_history_projection_state (thread_id TEXT PRIMARY KEY, next_rollout_byte_offset INTEGER, next_rollout_ordinal INTEGER);
                 INSERT INTO thread_turns VALUES ('01a273f9-74d5-7c13-b6b2-0b3f8482a242', 't1');
                 INSERT INTO thread_items VALUES ('01a273f9-74d5-7c13-b6b2-0b3f8482a242', 't1', 'i1');
                 INSERT INTO thread_history_projection_state VALUES ('01a273f9-74d5-7c13-b6b2-0b3f8482a242', 120, 2);",
            )?;
            if !realtime {
                hist.execute_batch(
                    "DROP TABLE thread_realtime_items;
                     CREATE TABLE _sqlx_migrations(version INTEGER PRIMARY KEY, success BOOLEAN);
                     INSERT INTO _sqlx_migrations VALUES (4, 1);",
                )?;
            }
        }
        {
            let tm = Connection::open(codex.join("turn_metadata_1.sqlite"))?;
            tm.execute_batch(
                "CREATE TABLE turns (id INTEGER PRIMARY KEY, rollout TEXT, turn_id TEXT);
                 CREATE TABLE facts (turn INTEGER, ordinal INTEGER, fact_index INTEGER);
                 INSERT INTO turns VALUES (1, '01a273f9-74d5-7c13-b6b2-0b3f8482a242', 't1');
                 INSERT INTO facts VALUES (1, 1, 0);",
            )?;
        }

        // Moving parent referenced via history_base must be refused without modifying parent rollout.
        let err = move_session_cwd_locked(
            codex.to_string_lossy().into_owned(),
            parent_id.to_string(),
            new_dir.to_string_lossy().into_owned(),
        )
        .expect_err("paginated parent referenced by history_base must not be rewritten");
        assert!(err.to_string().contains("history_base"), "{err}");
        assert_eq!(fs::read_to_string(&parent_rollout)?, parent_content);

        // Moving child (no dependents) succeeds and invalidates its projection + turn_metadata rows.
        let report = move_session_cwd_locked(
            codex.to_string_lossy().into_owned(),
            child_id.to_string(),
            new_dir.to_string_lossy().into_owned(),
        )?;
        assert!(report.rollout_rewritten);
        let hist = Connection::open(codex.join("thread_history_1.sqlite"))?;
        let hist_rows: i64 = hist.query_row(
            "SELECT COUNT(*) FROM thread_history_projection_state WHERE thread_id = ?1",
            [child_id],
            |r| r.get(0),
        )?;
        assert_eq!(hist_rows, 0);
        let tm = Connection::open(codex.join("turn_metadata_1.sqlite"))?;
        let tm_turns: i64 = tm.query_row(
            "SELECT COUNT(*) FROM turns WHERE rollout = ?1",
            [child_id],
            |r| r.get(0),
        )?;
        let tm_facts: i64 = tm.query_row("SELECT COUNT(*) FROM facts", [], |r| r.get(0))?;
        assert_eq!(tm_turns, 0);
        assert_eq!(tm_facts, 0);

        fs::remove_dir_all(&codex).ok();
        Ok(())
    }

    #[test]
    fn load_usable_family_branches_resolves_compressed_zst_rollouts() -> AppResult<()> {
        use rusqlite::Connection;
        let codex = temp_dir("usable-family-branch-zst");
        let sessions_dir = codex.join("sessions/2026/12/14");
        fs::create_dir_all(&sessions_dir)?;
        let id = "01a273f9-74d5-7c13-b6b2-0b3f8482a299";
        let plain_path = sessions_dir.join(format!("rollout-2026-12-14T10-00-00-{id}.jsonl"));
        let zst_path = sessions_dir.join(format!("rollout-2026-12-14T10-00-00-{id}.jsonl.zst"));
        let compressed = zstd::stream::encode_all(b"{}\n".as_slice(), 3)?;
        fs::write(&zst_path, compressed)?;

        let state = Connection::open(codex.join("state_5.sqlite"))?;
        state.execute_batch(
            "CREATE TABLE threads (id TEXT PRIMARY KEY, rollout_path TEXT, archived INTEGER, updated_at INTEGER, created_at INTEGER);",
        )?;
        // DB still stores `.jsonl` path while disk has `.jsonl.zst`.
        state.execute(
            "INSERT INTO threads VALUES (?1, ?2, 0, 1797242000, 1797241000)",
            params![id, plain_path.to_string_lossy().as_ref()],
        )?;

        let usable =
            load_usable_family_branches(&codex, &state, &[(id.to_string(), "openai".to_string())])?;
        assert_eq!(usable.len(), 1);
        assert_eq!(usable[0].id, id);

        drop(state);
        fs::remove_dir_all(&codex).ok();
        Ok(())
    }

    #[test]
    fn dual_db_delete_does_not_rediscover_a_stale_row_after_refresh() -> AppResult<()> {
        let removed = "01a273f9-74d5-7c13-b6b2-0b3f8482a288";
        let kept = "01a273f9-74d5-7c13-b6b2-0b3f8482a289";
        for nested_newer in [true, false] {
            let codex = temp_dir("delete-dual-refresh");
            let nested = codex.join("sqlite");
            fs::create_dir_all(codex.join("sessions"))?;
            let (primary, secondary) = if nested_newer {
                (&nested, &codex)
            } else {
                (&codex, &nested)
            };
            for (dir, updated) in [(primary, 3000), (secondary, 2000)] {
                let state = create_codex_threads_table(dir)?;
                insert_activity_fixture(&state, &codex, removed, updated)?;
                let kept_time = if dir == secondary && nested_newer {
                    1800
                } else {
                    1000
                };
                insert_activity_fixture(&state, &codex, kept, kept_time)?;
            }
            let survivor = codex.join("sessions").join(format!("rollout-{kept}.jsonl"));
            fs::write(
                survivor.with_extension("jsonl.zst"),
                zstd::stream::encode_all(fs::read(&survivor)?.as_slice(), 3)?,
            )?;
            fs::remove_file(&survivor)?;
            assert_eq!(&paths::codex_sqlite_dir(&codex)?, primary);
            let before = fs::read(secondary.join("state_5.sqlite"))?;
            let result = codex_delete::delete_codex_artifacts(&codex, removed)?;
            assert!(result.ok, "{:?}", result.error);
            assert_eq!(
                &paths::codex_sqlite_dir(&codex)?,
                primary,
                "deleted thread must not reappear from stale database"
            );
            assert_eq!(fs::read(secondary.join("state_5.sqlite"))?, before);
            let last = codex_delete::delete_codex_artifacts(&codex, kept)?;
            assert!(last.ok, "{:?}", last.error);
            assert_eq!(&paths::codex_sqlite_dir(&codex)?, primary);
            // 另一个库产生有实际文件的新会话后，应仍能正常切换。
            let state = rusqlite::Connection::open(secondary.join("state_5.sqlite"))?;
            insert_activity_fixture(&state, &codex, "other-new", 4000)?;
            drop(state);
            assert_eq!(&paths::codex_sqlite_dir(&codex)?, secondary);
            fs::remove_dir_all(codex)?;
        }
        Ok(())
    }

    #[test]
    fn dual_db_delete_keeps_secondary_cleanup_in_the_original_database_directory() -> AppResult<()>
    {
        use rusqlite::Connection;
        let codex = temp_dir("delete-dual-db");
        let nested = codex.join("sqlite");
        let id = "01a273f9-74d5-7c13-b6b2-0b3f8482a288";
        for (dir, updated) in [(&codex, 2000), (&nested, 1000)] {
            let state = create_codex_threads_table(dir)?;
            state.execute(
                "INSERT INTO threads (id, updated_at) VALUES (?1, ?2)",
                params![id, updated],
            )?;
            let queue = Connection::open(dir.join("queue_1.sqlite"))?;
            queue.execute_batch("CREATE TABLE queued_items (thread_id TEXT)")?;
            queue.execute("INSERT INTO queued_items VALUES (?1)", [id])?;
        }
        assert_eq!(paths::codex_sqlite_dir(&codex)?, codex);
        let outcome = codex_delete::delete_codex_artifacts(&codex, id)?;
        assert!(outcome.ok, "{:?}", outcome.error);
        for (dir, expected) in [(&nested, 1), (&codex, 0)] {
            let queue = Connection::open(dir.join("queue_1.sqlite"))?;
            let count: i64 =
                queue.query_row("SELECT count(*) FROM queued_items", [], |r| r.get(0))?;
            assert_eq!(count, expected, "{}", dir.display());
        }
        fs::remove_dir_all(codex)?;
        Ok(())
    }

    #[test]
    fn delete_codex_cleans_secondary_core_dbs_and_prod_desktop_state() -> AppResult<()> {
        use rusqlite::Connection;
        let codex = temp_dir("delete-codex-0178-dbs");
        let sessions_dir = codex.join("sessions/2026/12/14");
        fs::create_dir_all(&sessions_dir)?;
        fs::create_dir_all(codex.join("sqlite"))?;
        let id = "01a273f9-74d5-7c13-b6b2-0b3f8482a288";
        let rollout = sessions_dir.join(format!("rollout-2026-12-14T10-00-00-{id}.jsonl"));
        fs::write(
            &rollout,
            format!(
                "{}\n",
                serde_json::json!({"type":"session_meta","payload":{"id":id,"cwd":r"F:\work"}})
            ),
        )?;

        {
            let state = Connection::open(codex.join("state_5.sqlite"))?;
            state.execute_batch(
                "CREATE TABLE threads (id TEXT PRIMARY KEY, rollout_path TEXT);
                 CREATE TABLE thread_read_receipts (thread_id TEXT PRIMARY KEY);
                 CREATE TABLE session_model_ids (session_id TEXT NOT NULL, kind TEXT NOT NULL, external_key TEXT NOT NULL);
                 INSERT INTO threads VALUES ('01a273f9-74d5-7c13-b6b2-0b3f8482a288', 'sessions/2026/12/14/rollout-2026-12-14T10-00-00-01a273f9-74d5-7c13-b6b2-0b3f8482a288.jsonl');
                 INSERT INTO thread_read_receipts VALUES ('01a273f9-74d5-7c13-b6b2-0b3f8482a288');
                 INSERT INTO session_model_ids VALUES ('01a273f9-74d5-7c13-b6b2-0b3f8482a288', 'm', 'k');",
            )?;
        }
        {
            let tm = Connection::open(codex.join("turn_metadata_1.sqlite"))?;
            tm.execute_batch(
                "CREATE TABLE turns (id INTEGER PRIMARY KEY, rollout TEXT, turn_id TEXT);
                 CREATE TABLE facts (turn INTEGER, ordinal INTEGER, fact_index INTEGER);
                 INSERT INTO turns VALUES (1, '01a273f9-74d5-7c13-b6b2-0b3f8482a288', 'turn-1');
                 INSERT INTO facts VALUES (1, 2, 0);",
            )?;
        }
        for mem_db in ["memories_1.sqlite", "memories_v2_1.sqlite"] {
            let conn = Connection::open(codex.join(mem_db))?;
            conn.execute_batch(
                "CREATE TABLE stage1_outputs (thread_id TEXT PRIMARY KEY);
                 CREATE TABLE jobs (kind TEXT, job_key TEXT);
                 INSERT INTO stage1_outputs VALUES ('01a273f9-74d5-7c13-b6b2-0b3f8482a288');
                 INSERT INTO jobs VALUES ('stage1', '01a273f9-74d5-7c13-b6b2-0b3f8482a288');",
            )?;
        }
        {
            let q = Connection::open(codex.join("queue_1.sqlite"))?;
            q.execute_batch(
                "CREATE TABLE queued_items (id TEXT PRIMARY KEY, thread_id TEXT);
                 CREATE TABLE queued_thread_revisions (revision INTEGER PRIMARY KEY, thread_id TEXT);
                 INSERT INTO queued_items VALUES ('q1', '01a273f9-74d5-7c13-b6b2-0b3f8482a288');
                 INSERT INTO queued_thread_revisions VALUES (1, '01a273f9-74d5-7c13-b6b2-0b3f8482a288');",
            )?;
        }
        {
            let g = Connection::open(codex.join("goals_1.sqlite"))?;
            g.execute_batch(
                "CREATE TABLE thread_goals (thread_id TEXT PRIMARY KEY);
                 CREATE TABLE thread_goal_continuation_deferrals (thread_id TEXT PRIMARY KEY);
                 INSERT INTO thread_goals VALUES ('01a273f9-74d5-7c13-b6b2-0b3f8482a288');
                 INSERT INTO thread_goal_continuation_deferrals VALUES ('01a273f9-74d5-7c13-b6b2-0b3f8482a288');",
            )?;
        }
        {
            let prod = Connection::open(codex.join("sqlite/codex.db"))?;
            prod.execute_batch(
                "CREATE TABLE local_thread_catalog (host_id TEXT, thread_id TEXT);
                 INSERT INTO local_thread_catalog VALUES ('local', '01a273f9-74d5-7c13-b6b2-0b3f8482a288');",
            )?;
        }
        {
            let gs = Connection::open(paths::codex_global_state_sqlite_path(&codex))?;
            gs.execute_batch(
                "CREATE TABLE settings (scope TEXT NOT NULL, key TEXT NOT NULL, value TEXT NOT NULL, PRIMARY KEY (scope, key)) WITHOUT ROWID;",
            )?;
            gs.execute(
                "INSERT INTO settings VALUES ('global', 'thread-project-assignments', ?1)",
                [
                    serde_json::json!({id: {"projectKind": "local", "projectId": "p1"}})
                        .to_string(),
                ],
            )?;
        }

        let outcome = codex_delete::delete_codex_artifacts(&codex, id)?;
        assert!(outcome.ok, "{:?}", outcome.error);
        assert!(!rollout.exists());

        let state = Connection::open(codex.join("state_5.sqlite"))?;
        assert_eq!(
            state.query_row::<i64, _, _>("SELECT COUNT(*) FROM thread_read_receipts", [], |r| r
                .get(0))?,
            0
        );
        assert_eq!(
            state.query_row::<i64, _, _>("SELECT COUNT(*) FROM session_model_ids", [], |r| r
                .get(0))?,
            0
        );
        drop(state);

        assert_eq!(
            Connection::open(codex.join("turn_metadata_1.sqlite"))?.query_row::<i64, _, _>(
                "SELECT COUNT(*) FROM turns",
                [],
                |r| r.get(0)
            )?,
            0
        );
        assert_eq!(
            Connection::open(codex.join("memories_v2_1.sqlite"))?.query_row::<i64, _, _>(
                "SELECT COUNT(*) FROM stage1_outputs",
                [],
                |r| r.get(0)
            )?,
            0
        );
        assert_eq!(
            Connection::open(codex.join("queue_1.sqlite"))?.query_row::<i64, _, _>(
                "SELECT COUNT(*) FROM queued_items",
                [],
                |r| r.get(0)
            )?,
            0
        );
        assert_eq!(
            Connection::open(codex.join("goals_1.sqlite"))?.query_row::<i64, _, _>(
                "SELECT COUNT(*) FROM thread_goals",
                [],
                |r| r.get(0)
            )?,
            0
        );
        assert_eq!(
            Connection::open(codex.join("sqlite/codex.db"))?.query_row::<i64, _, _>(
                "SELECT COUNT(*) FROM local_thread_catalog",
                [],
                |r| r.get(0)
            )?,
            0
        );
        let gs = Connection::open(paths::codex_global_state_sqlite_path(&codex))?;
        let raw: String = gs.query_row(
            "SELECT value FROM settings WHERE scope='global' AND key='thread-project-assignments'",
            [],
            |r| r.get(0),
        )?;
        let parsed: serde_json::Value = serde_json::from_str(&raw)?;
        assert!(parsed.get(id).is_none());

        fs::remove_dir_all(&codex).ok();
        Ok(())
    }
}
