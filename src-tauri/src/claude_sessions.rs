use std::collections::VecDeque;
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use chrono::{DateTime, FixedOffset};
use serde_json::Value;

use crate::error::{ensure_not_cancelled, AppError, AppResult};
use crate::models::{PreviewEvent, SessionMetaBrief, SessionSummary};
use crate::{fs_ops, paths};

mod summary_cache;

pub(crate) fn invalidate_summary(path: &Path) {
    summary_cache::invalidate(path);
}

const PROVIDER: &str = "claude";
const SUBAGENT_SOURCE: &str = "subagent";
const TITLE_MAX_CHARS: usize = 80;
const PREVIEW_CAPACITY_HINT_MAX: usize = 1024;
const PREVIEW_META_SCAN_LIMIT: usize = 256;
const SUBAGENT_META_MAX_BYTES: u64 = 256 * 1024;

fn is_claude_internal_noise_type(kind: &str) -> bool {
    matches!(
        kind,
        "api-request"
            | "api-request-blob"
            | "api-request-shape"
            | "api-request-route"
            | "session-owner"
            | "atis-latch"
            | "last-prompt"
            | "mode"
            | "permission-mode"
            | "file-history-delta"
            | "file-history-snapshot"
            | "tools-used"
            | "cost-state"
            | "queue-operation"
    )
}

fn is_claude_summary_skippable_type(kind: &str) -> bool {
    matches!(
        kind,
        "api-request"
            | "api-request-blob"
            | "api-request-shape"
            | "api-request-route"
            | "atis-latch"
            | "mode"
            | "permission-mode"
            | "file-history-delta"
            | "file-history-snapshot"
            | "tools-used"
            | "cost-state"
            | "queue-operation"
    )
}

fn is_synthetic_model(model: &str) -> bool {
    model == "<synthetic>" || model.eq_ignore_ascii_case("synthetic")
}

/// Zero-allocation scanner for a JSON object's top-level `"type"` string field.
/// Returns `None` if malformed or escaped so callers safely fall back to `serde_json`.
fn peek_top_level_json_type(line: &str) -> Option<&str> {
    let bytes = line.as_bytes();
    let mut i = 0usize;
    skip_json_ws(bytes, &mut i);
    if bytes.get(i) != Some(&b'{') {
        return None;
    }
    i += 1;
    loop {
        skip_json_ws(bytes, &mut i);
        match bytes.get(i) {
            Some(&b'"') => {}
            _ => return None,
        }
        let (key, key_escaped) = scan_json_string(line, &mut i)?;
        skip_json_ws(bytes, &mut i);
        if bytes.get(i) != Some(&b':') {
            return None;
        }
        i += 1;
        skip_json_ws(bytes, &mut i);
        if !key_escaped && key == "type" {
            if bytes.get(i) != Some(&b'"') {
                return None;
            }
            let (value, value_escaped) = scan_json_string(line, &mut i)?;
            return (!value_escaped).then_some(value);
        }
        skip_json_value(bytes, &mut i)?;
        skip_json_ws(bytes, &mut i);
        if bytes.get(i) == Some(&b',') {
            i += 1;
            continue;
        }
        return None;
    }
}

fn skip_json_ws(bytes: &[u8], i: &mut usize) {
    while let Some(&b) = bytes.get(*i) {
        if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
            *i += 1;
        } else {
            break;
        }
    }
}

fn scan_json_string<'a>(s: &'a str, i: &mut usize) -> Option<(&'a str, bool)> {
    let bytes = s.as_bytes();
    if bytes.get(*i) != Some(&b'"') {
        return None;
    }
    *i += 1;
    let start = *i;
    let mut has_escape = false;
    while *i < bytes.len() {
        match bytes[*i] {
            b'\\' => {
                has_escape = true;
                *i += 2;
            }
            b'"' => {
                let slice = &s[start..*i];
                *i += 1;
                return Some((slice, has_escape));
            }
            _ => *i += 1,
        }
    }
    None
}

fn skip_json_value(bytes: &[u8], i: &mut usize) -> Option<()> {
    match bytes.get(*i)? {
        b'"' => {
            *i += 1;
            while *i < bytes.len() {
                match bytes[*i] {
                    b'\\' => *i += 2,
                    b'"' => {
                        *i += 1;
                        return Some(());
                    }
                    _ => *i += 1,
                }
            }
            None
        }
        b'{' | b'[' => {
            let mut depth = 0usize;
            let mut in_string = false;
            while *i < bytes.len() {
                let b = bytes[*i];
                if in_string {
                    if b == b'\\' {
                        *i += 2;
                        continue;
                    }
                    if b == b'"' {
                        in_string = false;
                    }
                    *i += 1;
                } else {
                    match b {
                        b'"' => {
                            in_string = true;
                            *i += 1;
                        }
                        b'{' | b'[' => {
                            depth += 1;
                            *i += 1;
                        }
                        b'}' | b']' => {
                            depth -= 1;
                            *i += 1;
                            if depth == 0 {
                                return Some(());
                            }
                        }
                        _ => *i += 1,
                    }
                }
            }
            None
        }
        _ => {
            let start = *i;
            while let Some(&b) = bytes.get(*i) {
                if matches!(b, b',' | b'}' | b']' | b' ' | b'\t' | b'\r' | b'\n') {
                    break;
                }
                *i += 1;
            }
            (*i > start).then_some(())
        }
    }
}

#[derive(Default)]
struct SubagentMeta {
    agent_type: Option<String>,
    description: Option<String>,
    picked_effort_model: Option<String>,
}

fn read_subagent_meta(transcript_path: &Path) -> Option<SubagentMeta> {
    let meta_path = transcript_path.with_extension("meta.json");
    let metadata = fs::symlink_metadata(&meta_path).ok()?;
    if crate::path_safety::metadata_is_link_or_reparse(&metadata)
        || !metadata.is_file()
        || metadata.len() > SUBAGENT_META_MAX_BYTES
    {
        return None;
    }
    let content = fs::read_to_string(&meta_path).ok()?;
    let value: Value = serde_json::from_str(&content).ok()?;
    Some(SubagentMeta {
        agent_type: string_field(&value, "agentType"),
        description: string_field(&value, "description"),
        picked_effort_model: string_field(&value, "pickedEffortModel")
            .filter(|m| !is_synthetic_model(m)),
    })
}

pub fn scan_sessions(claude_dir: &Path) -> AppResult<Vec<SessionSummary>> {
    scan_sessions_impl(claude_dir, None)
}

pub fn scan_sessions_cancellable(
    claude_dir: &Path,
    cancel: &AtomicBool,
) -> AppResult<Vec<SessionSummary>> {
    scan_sessions_impl(claude_dir, Some(cancel))
}

fn scan_sessions_impl(
    claude_dir: &Path,
    cancel: Option<&AtomicBool>,
) -> AppResult<Vec<SessionSummary>> {
    let _measurement = crate::operation_metrics::Measurement::for_source("claude_list", "claude");
    ensure_not_cancelled(cancel)?;
    let root = paths::claude_projects_dir(claude_dir);
    if !root.is_dir() {
        return Ok(Vec::new());
    }

    let mut files = Vec::new();
    collect_jsonl_files(&root, &mut files, cancel)?;

    let mut sessions = Vec::new();
    for file in files {
        ensure_not_cancelled(cancel)?;
        let key = file.canonicalize()?;
        let before = summary_cache::stamp(&file)?;
        let summary = if let Some(cached) = summary_cache::get(&key, &before) {
            cached.map(|mut session| {
                session.rollout_path = file.to_string_lossy().into_owned();
                session
            })
        } else {
            let summary = parse_session(&file, cancel)?;
            if before == summary_cache::stamp(&file)? {
                summary_cache::insert(key, before, summary.clone());
            }
            summary
        };
        if let Some(session) = summary {
            sessions.push(session);
        }
    }
    sessions.sort_by_key(|s| std::cmp::Reverse(s.updated_at.max(s.created_at)));
    Ok(sessions)
}

pub fn preview_range(path: &str, offset: usize, limit: usize) -> AppResult<Vec<PreviewEvent>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let f = File::open(PathBuf::from(path))?;
    let mut reader = BufReader::new(f);
    let mut out = Vec::with_capacity(preview_capacity_hint(limit));
    let mut event_index = 0usize;
    let mut line_index = 0usize;
    let mut line = String::new();
    loop {
        line.clear();
        let read = reader.read_line(&mut line)?;
        if read == 0 {
            break;
        }
        let i = line_index;
        line_index += 1;
        let trimmed = line.trim();
        crate::operation_metrics::record(|c| {
            c.read_bytes += trimmed.len() as u64;
            c.parsed_lines += 1;
        });
        if trimmed.is_empty() {
            continue;
        }
        if peek_top_level_json_type(trimmed).is_some_and(is_claude_internal_noise_type) {
            continue;
        }
        if let Ok(raw) = serde_json::from_str::<Value>(trimmed) {
            if let Some(event) = classify_preview(i, raw) {
                if event_index < offset {
                    event_index += 1;
                    continue;
                }
                out.push(event);
                event_index += 1;
                if out.len() >= limit {
                    break;
                }
            }
        }
    }
    Ok(out)
}

fn preview_capacity_hint(limit: usize) -> usize {
    limit.min(PREVIEW_CAPACITY_HINT_MAX)
}

pub fn preview_meta(path: &str) -> AppResult<SessionMetaBrief> {
    let f = File::open(PathBuf::from(path))?;
    let mut reader = BufReader::new(f);
    let path_ref = Path::new(path);
    let is_subagent = is_agent_session(path_ref);
    let mut id = if is_subagent {
        infer_session_id_from_filename(path_ref)
    } else {
        None
    };
    let mut timestamp: Option<String> = None;
    let mut cwd: Option<String> = None;
    let mut cli_version: Option<String> = None;
    let mut parsed_lines = 0usize;
    let mut line = String::new();
    loop {
        line.clear();
        let read = reader.read_line(&mut line)?;
        if read == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if peek_top_level_json_type(trimmed).is_some_and(is_claude_summary_skippable_type) {
            continue;
        }
        let raw: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(_) => continue,
        };
        parsed_lines += 1;
        if !is_subagent && id.is_none() {
            id = string_field(&raw, "sessionId");
        }
        if timestamp.is_none() {
            timestamp = string_field(&raw, "timestamp");
        }
        if cwd.is_none() {
            cwd = string_field(&raw, "cwd");
        }
        if cli_version.is_none() {
            cli_version = string_field(&raw, "version");
        }
        if id.is_some() && timestamp.is_some() && cwd.is_some() && cli_version.is_some() {
            break;
        }
        if parsed_lines >= PREVIEW_META_SCAN_LIMIT {
            break;
        }
    }
    Ok(SessionMetaBrief {
        id: id.or_else(|| infer_session_id_from_filename(path_ref)),
        timestamp,
        cwd,
        originator: None,
        cli_version,
        source: Some(
            if is_subagent {
                SUBAGENT_SOURCE
            } else {
                PROVIDER
            }
            .to_string(),
        ),
        model_provider: Some(PROVIDER.to_string()),
    })
}

pub fn session_relpath(claude_dir: &Path, source_path: &Path) -> PathBuf {
    let projects = paths::claude_projects_dir(claude_dir);
    source_path
        .strip_prefix(&projects)
        .map(Path::to_path_buf)
        .unwrap_or_else(|_| {
            source_path
                .file_name()
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("unknown.jsonl"))
        })
}

pub fn sidecar_path_for(source_path: &Path) -> Option<PathBuf> {
    let stem = source_path.file_stem()?;
    Some(source_path.with_file_name(stem))
}

/// Claude Code 的项目目录名编码：路径中的每个非 ASCII 字母数字字符都替换为 `-`。
pub fn encode_project_dir(cwd: &str) -> String {
    let encoded = cwd
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() {
                character
            } else {
                '-'
            }
        })
        .collect::<String>();
    if encoded.is_empty() {
        "-".to_string()
    } else {
        encoded
    }
}

pub fn project_dir_for_cwd(claude_dir: &Path, cwd: &str) -> PathBuf {
    paths::claude_projects_dir(claude_dir).join(encode_project_dir(cwd))
}

pub fn task_path_for(claude_dir: &Path, session_id: &str) -> PathBuf {
    claude_dir.join("tasks").join(session_id)
}

/// 找到与主 transcript 同名的 companion 文件，例如 `<id>.claudinal.json`。
pub fn companion_files_for(source_path: &Path) -> AppResult<Vec<PathBuf>> {
    let parent = source_path.parent().ok_or_else(|| {
        AppError::Path(format!(
            "Claude transcript 缺少父目录: {}",
            source_path.to_string_lossy()
        ))
    })?;
    let id = source_path
        .file_stem()
        .and_then(|value| value.to_str())
        .ok_or_else(|| AppError::Path("Claude transcript 文件名无效".into()))?;
    let prefix = format!("{id}.");
    let mut out = Vec::new();
    for entry in fs::read_dir(parent)? {
        let entry = entry?;
        let path = entry.path();
        if path == source_path {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with(&prefix) {
            continue;
        }
        let metadata = fs::symlink_metadata(&path)?;
        if crate::path_safety::metadata_is_link_or_reparse(&metadata) || !metadata.is_file() {
            return Err(AppError::Path(format!(
                "Claude companion 不是普通文件: {}",
                path.to_string_lossy()
            )));
        }
        out.push(path);
    }
    out.sort();
    Ok(out)
}

pub fn resolve_session_summary(
    claude_dir: &Path,
    session_id: &str,
    requested_path: Option<&str>,
) -> AppResult<SessionSummary> {
    if let Some(requested_path) = requested_path {
        let requested = PathBuf::from(paths::strip_verbatim(requested_path));
        if requested
            .extension()
            .and_then(|extension| extension.to_str())
            != Some("jsonl")
        {
            return Err(AppError::Path("Claude transcript 必须是 JSONL 文件".into()));
        }
        crate::path_safety::validate_descendant(
            &paths::claude_projects_dir(claude_dir),
            &requested,
            crate::path_safety::EntryKind::File,
            false,
            "Claude transcript",
        )?;
        return parse_session(&requested, None)?
            .filter(|session| session.id == session_id)
            .ok_or_else(|| {
                AppError::NotFound(format!(
                    "Claude 会话精确目标不存在或 ID 不匹配: id={session_id} rollout_path={requested_path}"
                ))
            });
    }
    let root = paths::claude_projects_dir(claude_dir);
    let mut files = Vec::new();
    if root.is_dir() {
        collect_jsonl_files(&root, &mut files, None)?;
    }
    let mut matches = Vec::new();
    for file in files {
        // Only read the identifying prefix; do not parse unrelated conversation bodies.
        let mut id = infer_session_id_from_filename(&file);
        if !is_agent_session(&file) {
            for line in BufReader::new(File::open(&file)?).lines() {
                let line = line?;
                crate::operation_metrics::record(|c| {
                    c.read_bytes += line.len() as u64;
                    c.parsed_lines += 1;
                });
                if let Ok(value) = serde_json::from_str::<Value>(&line) {
                    if let Some(actual) = value.get("sessionId").and_then(Value::as_str) {
                        id = Some(actual.to_string());
                        break;
                    }
                }
            }
        }
        if id.as_deref() == Some(session_id) {
            if let Some(session) = parse_session(&file, None)? {
                if session.id == session_id {
                    matches.push(session);
                }
            }
        }
    }
    match matches.as_slice() {
        [session] => Ok((*session).clone()),
        [] => Err(AppError::NotFound(format!(
            "Claude 会话不存在: {session_id}"
        ))),
        duplicates => Err(AppError::Other(format!(
            "发现 {} 个同 ID Claude 会话，操作必须提供精确 rollout_path: {session_id}",
            duplicates.len()
        ))),
    }
}

pub fn validate_main_transcript(
    claude_dir: &Path,
    source_path: &Path,
    session_id: &str,
) -> AppResult<()> {
    let projects = paths::claude_projects_dir(claude_dir);
    crate::path_safety::validate_descendant(
        &projects,
        source_path,
        crate::path_safety::EntryKind::File,
        false,
        "Claude 主 transcript",
    )?;
    let relative = source_path.strip_prefix(&projects).map_err(|_| {
        AppError::Path(format!(
            "Claude transcript 不在 projects 目录内: {}",
            source_path.to_string_lossy()
        ))
    })?;
    let expected_name = format!("{session_id}.jsonl");
    if relative.components().count() != 2
        || source_path.file_name().and_then(|value| value.to_str()) != Some(expected_name.as_str())
    {
        return Err(AppError::Other(
            "此操作只支持 projects 下的 Claude 主会话文件，不支持子代理或其他路径".into(),
        ));
    }
    Ok(())
}

fn parse_session(path: &Path, cancel: Option<&AtomicBool>) -> AppResult<Option<SessionSummary>> {
    crate::operation_metrics::record(|c| c.parsed_files += 1);
    let is_subagent = is_agent_session(path);
    let subagent_meta = if is_subagent {
        read_subagent_meta(path)
    } else {
        None
    };
    let file = File::open(path)?;
    let mut reader = BufReader::new(file);
    let mut session_id: Option<String> = None;
    let mut agent_id = infer_agent_id_from_filename(path);
    let mut agent_role: Option<String> = None;
    let mut cwd: Option<String> = None;
    let mut git_branch: Option<String> = None;
    let mut created_at: Option<i64> = None;
    let mut updated_at: Option<i64> = None;
    let mut first_user_message: Option<String> = None;
    let mut ai_title: Option<String> = None;
    let mut custom_title: Option<String> = None;
    let mut session_title: Option<String> = None;
    let mut summary_title: Option<String> = None;
    let mut last_prompt: Option<String> = None;
    let mut tail_summary: Option<String> = None;
    let mut model: Option<String> = None;
    let mut tokens_used = 0i64;
    let mut reasoning_effort: Option<String> = None;

    let mut line = String::new();
    loop {
        ensure_not_cancelled(cancel)?;
        line.clear();
        let read = reader.read_line(&mut line)?;
        if read == 0 {
            break;
        }
        let trimmed_line = line.trim();
        crate::operation_metrics::record(|c| {
            c.read_bytes += trimmed_line.len() as u64;
            c.parsed_lines += 1;
        });
        if trimmed_line.is_empty() {
            continue;
        }
        if peek_top_level_json_type(trimmed_line).is_some_and(is_claude_summary_skippable_type) {
            continue;
        }
        let value: Value = match serde_json::from_str(trimmed_line) {
            Ok(v) => v,
            Err(_) => continue,
        };

        if session_id.is_none() {
            session_id = value
                .get("sessionId")
                .and_then(Value::as_str)
                .map(String::from);
        }
        if is_subagent {
            if agent_id.is_none() {
                agent_id = string_field(&value, "agentId");
            }
            assign_if_some(
                &mut agent_role,
                first_string_field(&value, &["attributionAgent", "attributionSkill"]),
            );
        }
        if cwd.is_none() {
            cwd = value.get("cwd").and_then(Value::as_str).map(String::from);
        }
        assign_if_some(&mut git_branch, string_field(&value, "gitBranch"));
        if let Some(ts) = value.get("timestamp").and_then(parse_timestamp_to_seconds) {
            created_at.get_or_insert(ts);
            updated_at = Some(ts);
        }

        let event_type = value.get("type").and_then(Value::as_str).unwrap_or("");
        if let Some(level) = first_string_field(&value, &["perTurnEffort", "effort"])
            .and_then(|raw| normalize_effort_level(&raw))
        {
            reasoning_effort = Some(level);
        }
        assign_if_some(&mut session_title, hook_session_title(&value));
        match event_type {
            "ai-title" => {
                assign_if_some(
                    &mut ai_title,
                    first_string_field(&value, &["aiTitle", "title"]),
                );
            }
            "custom-title" => {
                assign_if_some(
                    &mut custom_title,
                    first_string_field(&value, &["customTitle", "title"]),
                );
            }
            "summary" => {
                assign_if_some(&mut summary_title, string_field(&value, "summary"));
            }
            "last-prompt" => {
                assign_if_some(&mut last_prompt, string_field(&value, "lastPrompt"));
            }
            _ => {}
        }

        if matches!(event_type, "user" | "assistant") {
            if let Some(message) = value.get("message") {
                if let Some(candidate) = message
                    .get("model")
                    .and_then(Value::as_str)
                    .or_else(|| value.get("model").and_then(Value::as_str))
                    .or_else(|| value.get("requestedModel").and_then(Value::as_str))
                    .map(str::trim)
                    .filter(|m| !m.is_empty() && !is_synthetic_model(m))
                {
                    model = Some(candidate.to_string());
                }
                tokens_used += usage_tokens(message.get("usage"));
                tokens_used += usage_tokens(value.get("usage"));

                let role = message
                    .get("role")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                let text = message.get("content").map(extract_text).unwrap_or_default();
                let trimmed = text.trim();
                let is_user = event_type == "user" && role != "assistant";
                let is_meta = value.get("isMeta").and_then(Value::as_bool) == Some(true);
                let is_sidechain = value.get("isSidechain").and_then(Value::as_bool) == Some(true);
                let visible_message = !is_meta && (is_subagent || !is_sidechain);
                if first_user_message.is_none()
                    && is_user
                    && visible_message
                    && !trimmed.is_empty()
                    && !is_generated_user_prompt(trimmed)
                {
                    first_user_message = Some(trimmed.to_string());
                }
                if visible_message && !trimmed.is_empty() {
                    tail_summary = Some(trimmed.to_string());
                }
                if is_user {
                    if let Some(level) = parse_effort_level(trimmed) {
                        reasoning_effort = Some(level);
                    }
                }
            }
        }
    }

    let (subagent_type, subagent_description, subagent_model) = match subagent_meta {
        Some(meta) => (meta.agent_type, meta.description, meta.picked_effort_model),
        None => (None, None, None),
    };
    let agent_role = subagent_type.or(agent_role);
    let model = model.or(subagent_model);

    let parent_session_id = session_id.clone();
    let id = if is_subagent {
        infer_session_id_from_filename(path)
    } else {
        session_id.or_else(|| infer_session_id_from_filename(path))
    };
    let Some(id) = id else {
        return Ok(None);
    };
    let cwd_value = cwd.unwrap_or_default();
    let title = custom_title
        .or(session_title)
        .or(ai_title)
        .or(summary_title)
        .or(subagent_description)
        .or_else(|| first_user_message.clone())
        .or(last_prompt)
        .or(tail_summary)
        .or_else(|| path_basename(&cwd_value))
        .unwrap_or_else(|| id.clone());
    let bytes = fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    let resume_id = if is_subagent {
        parent_session_id.as_deref().unwrap_or(&id)
    } else {
        id.as_str()
    };
    let resume_command = fs_ops::claude_resume_command(resume_id, Some(&cwd_value));

    Ok(Some(SessionSummary {
        provider: PROVIDER.to_string(),
        id: id.clone(),
        rollout_path: path.to_string_lossy().into_owned(),
        cwd: paths::strip_verbatim(&cwd_value),
        cwd_display: paths::basename_display(&cwd_value),
        title: truncate_summary(&title, TITLE_MAX_CHARS),
        first_user_message: first_user_message.unwrap_or_default(),
        model,
        reasoning_effort,
        source: if is_subagent {
            Some(SUBAGENT_SOURCE.to_string())
        } else {
            None
        },
        agent_nickname: if is_subagent { agent_id } else { None },
        agent_role: if is_subagent { agent_role } else { None },
        conversion_origin: None,
        tokens_used,
        created_at: created_at.unwrap_or(0),
        updated_at: updated_at.or(created_at).unwrap_or(0),
        activity_at_ms: None,
        archived: false,
        git_branch,
        rollout_bytes: bytes,
        logs_count: 0,
        has_backup: false,
        resume_command,
    }))
}

fn preview_kind(raw: &Value) -> Option<&str> {
    let kind = raw.get("type").and_then(Value::as_str).unwrap_or("message");
    (!is_claude_internal_noise_type(kind)).then_some(kind)
}

pub(crate) fn preview_page_from_parsed(
    parsed: &[Option<Value>],
    offset: usize,
    limit: usize,
) -> Vec<PreviewEvent> {
    // 分页和时间线都按预览事件计数。保留原始行号，只复制当前页的数据。
    parsed
        .iter()
        .enumerate()
        .filter_map(|(index, row)| {
            let raw = row.as_ref()?;
            Some((index, raw, preview_kind(raw)?))
        })
        .skip(offset)
        .take(limit)
        .map(|(index, raw, kind)| build_preview(index, raw.clone(), kind.to_owned()))
        .collect()
}

pub(crate) fn classify_preview(index: usize, raw: Value) -> Option<PreviewEvent> {
    let kind = preview_kind(&raw)?.to_owned();
    Some(build_preview(index, raw, kind))
}

fn build_preview(index: usize, raw: Value, kind: String) -> PreviewEvent {
    let timestamp = raw
        .get("timestamp")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if raw.get("isMeta").and_then(Value::as_bool) == Some(true) {
        return PreviewEvent {
            index,
            timestamp,
            role: "meta".into(),
            kind,
            text_summary: claude_non_message_summary(&raw),
            raw,
        };
    }
    let Some(message) = raw
        .get("message")
        .filter(|_| matches!(kind.as_str(), "user" | "assistant" | "message"))
    else {
        return PreviewEvent {
            index,
            timestamp,
            role: if matches!(kind.as_str(), "summary" | "custom-title" | "ai-title") {
                "meta".into()
            } else {
                "other".into()
            },
            kind,
            text_summary: claude_non_message_summary(&raw),
            raw,
        };
    };
    let mut role = message
        .get("role")
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .to_string();
    let content = message.get("content");
    if role == "user" && content_is_all_tool_results(content) {
        role = "tool_result".into();
    } else if role == "assistant" && content_has_tool_use(content) {
        role = "tool_call".into();
    } else if role == "assistant" && content_is_only_thinking(content) {
        role = "reasoning".into();
    }
    let text = if role == "reasoning" {
        extract_thinking_text(content)
    } else {
        content.map(extract_text).unwrap_or_default()
    };
    PreviewEvent {
        index,
        timestamp,
        role,
        kind,
        text_summary: truncate_summary(&text, 120),
        raw,
    }
}

fn claude_non_message_summary(raw: &Value) -> String {
    for key in [
        "customTitle",
        "aiTitle",
        "sessionTitle",
        "summary",
        "content",
        "text",
        "stdout",
        "stderr",
        "command",
    ] {
        if let Some(value) = raw.get(key) {
            let text = match value {
                Value::String(s) => s.trim().to_string(),
                _ if key == "content" => extract_text(value).trim().to_string(),
                _ => String::new(),
            };
            if !text.is_empty() {
                return truncate_summary(&text, 120);
            }
        }
    }
    if let Some(message) = raw.get("message") {
        let text = match message {
            Value::String(s) => s.trim().to_string(),
            _ => message
                .get("content")
                .map(extract_text)
                .unwrap_or_default()
                .trim()
                .to_string(),
        };
        if !text.is_empty() {
            return truncate_summary(&text, 120);
        }
    }
    raw.get("type")
        .and_then(Value::as_str)
        .unwrap_or("事件")
        .to_string()
}

fn collect_jsonl_files(
    root: &Path,
    files: &mut Vec<PathBuf>,
    cancel: Option<&AtomicBool>,
) -> AppResult<()> {
    for entry in fs::read_dir(root)? {
        ensure_not_cancelled(cancel)?;
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            collect_jsonl_files(&path, files, cancel)?;
        } else if path.extension().and_then(|ext| ext.to_str()) == Some("jsonl") {
            files.push(path);
        }
    }
    Ok(())
}

fn infer_session_id_from_filename(path: &Path) -> Option<String> {
    path.file_stem()
        .and_then(|stem| stem.to_str())
        .map(String::from)
}

fn infer_agent_id_from_filename(path: &Path) -> Option<String> {
    path.file_stem()
        .and_then(|stem| stem.to_str())
        .and_then(|stem| stem.strip_prefix("agent-"))
        .map(String::from)
}

fn is_agent_session(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .map(|name| name.starts_with("agent-"))
        .unwrap_or(false)
}

pub(crate) fn is_generated_user_prompt(text: &str) -> bool {
    let trimmed = text.trim_start();
    trimmed.starts_with("Caveat:")
        || trimmed.starts_with('/')
        || trimmed.starts_with("# AGENTS.md")
        || trimmed.starts_with("<system-reminder>")
        || trimmed.starts_with("<command-name>")
        || trimmed.starts_with("<command-message>")
        || trimmed.starts_with("<command-args>")
        || trimmed.starts_with("<local-command-caveat>")
        || trimmed.starts_with("<local-command-stdout>")
        || trimmed.starts_with("<local-command-stderr>")
        || trimmed.starts_with("<bash-input>")
        || trimmed.starts_with("<bash-stdout>")
        || trimmed.starts_with("<bash-stderr>")
}

fn parse_effort_level(text: &str) -> Option<String> {
    parse_effort_command_args(text).or_else(|| parse_effort_stdout(text))
}

fn parse_effort_command_args(text: &str) -> Option<String> {
    if tag_content(text, "command-name")?.trim() != "/effort" {
        return None;
    }
    let args = tag_content(text, "command-args")?;
    normalize_effort_level(args)
}

fn parse_effort_stdout(text: &str) -> Option<String> {
    let marker = "Set effort level to ";
    let idx = text.find(marker)?;
    let rest = &text[idx + marker.len()..];
    let level = rest
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect::<String>();
    normalize_effort_level(&level)
}

fn normalize_effort_level(level: &str) -> Option<String> {
    let trimmed = level.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn tag_content<'a>(text: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = text.find(&open)? + open.len();
    let end = text[start..].find(&close)? + start;
    Some(&text[start..end])
}

fn string_field(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
}

fn first_string_field(value: &Value, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|key| string_field(value, key))
}

fn assign_if_some(slot: &mut Option<String>, value: Option<String>) {
    if let Some(value) = value {
        *slot = Some(value);
    }
}

fn hook_session_title(value: &Value) -> Option<String> {
    hook_output_title(value)
        .or_else(|| value.get("attachment").and_then(hook_output_title))
        .or_else(|| {
            value
                .get("attachment")
                .and_then(|attachment| attachment.get("stdout"))
                .and_then(Value::as_str)
                .and_then(parse_hook_stdout_session_title)
        })
        .or_else(|| {
            value
                .get("stdout")
                .and_then(Value::as_str)
                .and_then(parse_hook_stdout_session_title)
        })
}

fn hook_output_title(value: &Value) -> Option<String> {
    string_field(value, "sessionTitle").or_else(|| {
        value
            .get("hookSpecificOutput")
            .and_then(|output| string_field(output, "sessionTitle"))
    })
}

fn parse_hook_stdout_session_title(stdout: &str) -> Option<String> {
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return None;
    }
    let value: Value = serde_json::from_str(trimmed).ok()?;
    hook_output_title(&value)
}

fn parse_timestamp_to_seconds(value: &Value) -> Option<i64> {
    if let Some(n) = value.as_i64() {
        return Some(if n > 1_000_000_000_000 { n / 1000 } else { n });
    }
    if let Some(n) = value.as_f64() {
        let n = n as i64;
        return Some(if n > 1_000_000_000_000 { n / 1000 } else { n });
    }
    let raw = value.as_str()?;
    DateTime::parse_from_rfc3339(raw)
        .ok()
        .map(|dt: DateTime<FixedOffset>| dt.timestamp())
}

fn usage_tokens(value: Option<&Value>) -> i64 {
    let Some(Value::Object(map)) = value else {
        return 0;
    };
    [
        "input_tokens",
        "output_tokens",
        "cache_creation_input_tokens",
        "cache_read_input_tokens",
    ]
    .iter()
    .filter_map(|key| map.get(*key).and_then(Value::as_i64))
    .sum()
}

fn content_is_all_tool_results(content: Option<&Value>) -> bool {
    match content {
        Some(Value::Array(items)) if !items.is_empty() => items
            .iter()
            .all(|item| item.get("type").and_then(Value::as_str) == Some("tool_result")),
        _ => false,
    }
}

fn content_has_tool_use(content: Option<&Value>) -> bool {
    match content {
        Some(Value::Array(items)) => items
            .iter()
            .any(|item| item.get("type").and_then(Value::as_str) == Some("tool_use")),
        _ => false,
    }
}

fn content_is_only_thinking(content: Option<&Value>) -> bool {
    match content {
        Some(Value::Array(items)) if !items.is_empty() => {
            let mut has_thinking = false;
            for item in items {
                match item.get("type").and_then(Value::as_str) {
                    Some("thinking") | Some("redacted_thinking") => has_thinking = true,
                    _ => return false,
                }
            }
            has_thinking
        }
        _ => false,
    }
}

fn extract_thinking_text(content: Option<&Value>) -> String {
    let Some(Value::Array(items)) = content else {
        return String::new();
    };
    let mut parts = Vec::new();
    for item in items {
        let kind = item.get("type").and_then(Value::as_str).unwrap_or("");
        match kind {
            "thinking" => {
                if let Some(text) = item.get("thinking").and_then(Value::as_str) {
                    let trimmed = text.trim();
                    if !trimmed.is_empty() {
                        parts.push(trimmed.to_string());
                    }
                }
            }
            "redacted_thinking" => {
                parts.push("(加密推理)".to_string());
            }
            _ => {}
        }
    }
    if parts.is_empty() {
        "(加密推理)".to_string()
    } else {
        parts.join("\n\n")
    }
}

pub(crate) fn extract_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Array(items) => items
            .iter()
            .filter_map(extract_text_from_item)
            .filter(|text| !text.trim().is_empty())
            .collect::<Vec<_>>()
            .join("\n"),
        Value::Object(map) => map
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        _ => String::new(),
    }
}

fn extract_text_from_item(item: &Value) -> Option<String> {
    let item_type = item.get("type").and_then(Value::as_str).unwrap_or("");
    if item_type == "tool_use" {
        let name = item
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        return Some(format!("[Tool: {name}]"));
    }
    if item_type == "tool_addition" {
        return item
            .get("name")
            .and_then(Value::as_str)
            .filter(|name| !name.trim().is_empty())
            .map(|name| format!("[Tool Added: {name}]"));
    }
    if item_type == "image" {
        return Some("[Image]".to_string());
    }
    if item_type == "tool_result" {
        if let Some(content) = item.get("content") {
            let text = extract_text(content);
            if !text.is_empty() {
                return Some(text);
            }
        }
        return None;
    }
    if let Some(text) = item.get("text").and_then(Value::as_str) {
        return Some(text.to_string());
    }
    if let Some(content) = item.get("content") {
        let text = extract_text(content);
        if !text.is_empty() {
            return Some(text);
        }
    }
    None
}

fn truncate_summary(text: &str, max_chars: usize) -> String {
    let trimmed = text.trim();
    if trimmed.chars().count() <= max_chars {
        return trimmed.to_string();
    }
    let mut out: String = trimmed.chars().take(max_chars).collect();
    out.push_str("...");
    out
}

fn path_basename(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    trimmed
        .trim_end_matches(['/', '\\'])
        .split(['/', '\\'])
        .next_back()
        .filter(|segment| !segment.is_empty())
        .map(String::from)
}

#[allow(dead_code)]
fn read_head_tail_lines(
    path: &Path,
    head_n: usize,
    tail_n: usize,
) -> AppResult<(Vec<String>, Vec<String>)> {
    let file = File::open(path)?;
    let mut head = Vec::new();
    let mut tail = VecDeque::with_capacity(tail_n);
    for (idx, line) in BufReader::new(file).lines().enumerate() {
        let line = line?;
        if idx < head_n {
            head.push(line.clone());
        }
        if tail.len() == tail_n {
            tail.pop_front();
        }
        tail.push_back(line);
    }
    Ok((head, tail.into_iter().collect()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn temp_dir(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "{name}-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap()
        ))
    }

    fn write_sample_session(claude: &Path) -> AppResult<PathBuf> {
        let session_dir = claude.join("projects").join("sample-project");
        fs::create_dir_all(&session_dir)?;
        let file = session_dir.join("claude-1.jsonl");
        let mut out = File::create(&file)?;
        for value in [
            serde_json::json!({
                "sessionId": "claude-1",
                "cwd": "F:\\work\\sample-project",
                "timestamp": "2026-04-20T10:00:00Z",
                "type": "user",
                "isMeta": true,
                "message": {
                    "role": "user",
                    "content": "<local-command-caveat>Caveat: The messages below were generated by the user while running local commands.</local-command-caveat>"
                }
            }),
            serde_json::json!({
                "sessionId": "claude-1",
                "cwd": "F:\\work\\sample-project",
                "timestamp": "2026-04-20T10:00:30Z",
                "type": "user",
                "message": {
                    "role": "user",
                    "content": "<command-name>/effort</command-name>\n            <command-message>effort</command-message>\n            <command-args>max</command-args>"
                }
            }),
            serde_json::json!({
                "sessionId": "claude-1",
                "cwd": "F:\\work\\sample-project",
                "timestamp": "2026-04-20T10:01:00Z",
                "type": "user",
                "message": {
                    "role": "user",
                    "content": "<local-command-stdout>Set effort level to max (this session only): Maximum capability with deepest reasoning</local-command-stdout>"
                }
            }),
            serde_json::json!({
                "sessionId": "claude-1",
                "cwd": "F:\\work\\sample-project",
                "timestamp": "2026-04-20T10:01:30Z",
                "type": "user",
                "message": {"role": "user", "content": "hello claude"}
            }),
            serde_json::json!({
                "sessionId": "claude-1",
                "cwd": "F:\\work\\sample-project",
                "timestamp": "2026-04-20T10:02:00Z",
                "type": "assistant",
                "message": {
                    "role": "assistant",
                    "model": "claude-3-5-sonnet",
                    "usage": {"input_tokens": 10, "output_tokens": 5},
                    "content": [{"type": "text", "text": "answer"}]
                }
            }),
            serde_json::json!({
                "sessionId": "claude-1",
                "timestamp": "2026-04-20T10:02:30Z",
                "type": "ai-title",
                "aiTitle": "AI Claude Title"
            }),
            serde_json::json!({
                "sessionId": "claude-1",
                "timestamp": "2026-04-20T10:02:40Z",
                "type": "last-prompt",
                "lastPrompt": "hello claude"
            }),
            serde_json::json!({
                "sessionId": "claude-1",
                "timestamp": "2026-04-20T10:03:00Z",
                "type": "user",
                "message": {
                    "role": "user",
                    "content": [{"type": "tool_result", "content": "tool ok"}]
                }
            }),
        ] {
            writeln!(out, "{}", serde_json::to_string(&value)?)?;
        }
        Ok(file)
    }

    fn write_session_values(
        claude: &Path,
        file_name: &str,
        values: Vec<Value>,
    ) -> AppResult<PathBuf> {
        let session_dir = claude.join("projects").join("sample-project");
        fs::create_dir_all(&session_dir)?;
        let file = session_dir.join(file_name);
        let mut out = File::create(&file)?;
        for value in values {
            writeln!(out, "{}", serde_json::to_string(&value)?)?;
        }
        Ok(file)
    }

    fn write_agent_session(claude: &Path) -> AppResult<PathBuf> {
        let session_dir = claude
            .join("projects")
            .join("sample-project")
            .join("parent-session")
            .join("subagents");
        fs::create_dir_all(&session_dir)?;
        let file = session_dir.join("agent-aabbccddeeff0011.jsonl");
        let mut out = File::create(&file)?;
        for value in [
            serde_json::json!({
                "sessionId": "parent-session",
                "agentId": "aabbccddeeff0011",
                "attributionAgent": "general-purpose",
                "cwd": "F:\\work\\sample-project",
                "timestamp": "2026-04-20T10:00:00Z",
                "type": "user",
                "isSidechain": true,
                "message": {"role": "user", "content": "inspect this subsystem"}
            }),
            serde_json::json!({
                "sessionId": "parent-session",
                "agentId": "aabbccddeeff0011",
                "attributionAgent": "general-purpose",
                "cwd": "F:\\work\\sample-project",
                "timestamp": "2026-04-20T10:00:10Z",
                "type": "assistant",
                "isSidechain": true,
                "message": {
                    "role": "assistant",
                    "model": "claude-3-5-sonnet",
                    "usage": {"input_tokens": 4, "output_tokens": 6},
                    "content": "subagent result"
                }
            }),
        ] {
            writeln!(out, "{}", serde_json::to_string(&value)?)?;
        }
        Ok(file)
    }

    #[test]
    fn skips_slash_command_wrapper_in_first_user_message() {
        let raw = "<command-name>/effort</command-name>\n            <command-message>effort</command-message>\n            <command-args>max</command-args>";
        assert!(is_generated_user_prompt(raw));
        assert!(is_generated_user_prompt(
            "<local-command-caveat>Caveat: generated by local commands.</local-command-caveat>"
        ));
        assert!(is_generated_user_prompt(
            "<local-command-stdout>Set effort level to max</local-command-stdout>"
        ));
        assert!(is_generated_user_prompt("<bash-input>ls</bash-input>"));
        assert!(!is_generated_user_prompt("hello claude"));
    }

    #[test]
    fn extracts_text_from_tool_result() {
        let value = serde_json::json!([
            {"type": "tool_result", "content": "File written"}
        ]);
        assert_eq!(extract_text(&value), "File written");
    }

    #[test]
    fn extracts_effort_level_from_local_command_stdout() {
        let command = "<command-name>/effort</command-name>\n            <command-message>effort</command-message>\n            <command-args>xhigh</command-args>";
        assert_eq!(parse_effort_level(command).as_deref(), Some("xhigh"));

        let text = "<local-command-stdout>Set effort level to max (this session only): Maximum capability with deepest reasoning</local-command-stdout>";
        assert_eq!(parse_effort_level(text).as_deref(), Some("max"));

        let text2 = "<local-command-stdout>Set effort level to xhigh (this session only): Extra capability</local-command-stdout>";
        assert_eq!(parse_effort_level(text2).as_deref(), Some("xhigh"));

        assert_eq!(parse_effort_level("hello world"), None);
    }

    #[test]
    fn classifies_thinking_only_assistant_as_reasoning() {
        let raw = serde_json::json!({
            "type": "assistant",
            "timestamp": "2026-04-28T04:22:06.430Z",
            "message": {
                "role": "assistant",
                "content": [
                    {"type": "thinking", "thinking": "let me think about this", "signature": "x"}
                ]
            }
        });
        let event = classify_preview(0, raw).expect("event");
        assert_eq!(event.role, "reasoning");
        assert_eq!(event.text_summary, "let me think about this");
    }

    #[test]
    fn keeps_assistant_when_thinking_mixed_with_text() {
        let raw = serde_json::json!({
            "type": "assistant",
            "timestamp": "2026-04-28T04:22:06.430Z",
            "message": {
                "role": "assistant",
                "content": [
                    {"type": "thinking", "thinking": "...", "signature": "x"},
                    {"type": "text", "text": "final answer"}
                ]
            }
        });
        let event = classify_preview(0, raw).expect("event");
        assert_eq!(event.role, "assistant");
        assert!(event.text_summary.contains("final answer"));
    }

    #[test]
    fn redacted_thinking_is_reasoning_with_placeholder() {
        let raw = serde_json::json!({
            "type": "assistant",
            "timestamp": "2026-04-28T04:22:06.430Z",
            "message": {
                "role": "assistant",
                "content": [
                    {"type": "redacted_thinking", "data": "encrypted"}
                ]
            }
        });
        let event = classify_preview(0, raw).expect("event");
        assert_eq!(event.role, "reasoning");
        assert_eq!(event.text_summary, "(加密推理)");
    }

    #[test]
    fn parses_rfc3339_to_seconds() {
        assert_eq!(
            parse_timestamp_to_seconds(&serde_json::json!("1970-01-01T00:00:01Z")),
            Some(1)
        );
    }

    #[test]
    fn scans_claude_jsonl_and_builds_preview() -> AppResult<()> {
        let claude = temp_dir("cc-session-manager-claude-scan-test");
        let file = write_sample_session(&claude)?;

        let sessions = scan_sessions(&claude)?;

        assert_eq!(sessions.len(), 1);
        let session = &sessions[0];
        assert_eq!(session.provider, PROVIDER);
        assert_eq!(session.id, "claude-1");
        assert_eq!(session.title, "AI Claude Title");
        assert_eq!(session.first_user_message, "hello claude");
        assert_eq!(session.model.as_deref(), Some("claude-3-5-sonnet"));
        assert_eq!(session.reasoning_effort.as_deref(), Some("max"));
        assert_eq!(session.tokens_used, 15);
        assert_eq!(
            session.resume_command,
            fs_ops::claude_resume_command("claude-1", Some("F:\\work\\sample-project"))
        );

        let events = preview_range(&file.to_string_lossy(), 0, 10)?;
        fs::remove_dir_all(&claude).ok();
        assert!(events.iter().any(|event| event.role == "tool_result"));
        Ok(())
    }

    #[test]
    fn scans_claude_agent_jsonl_as_subagent_session() -> AppResult<()> {
        let claude = temp_dir("cc-session-manager-claude-subagent-scan-test");
        let file = write_agent_session(&claude)?;

        let sessions = scan_sessions(&claude)?;

        assert_eq!(sessions.len(), 1);
        let session = &sessions[0];
        assert_eq!(session.provider, PROVIDER);
        assert_eq!(session.id, "agent-aabbccddeeff0011");
        assert_eq!(session.source.as_deref(), Some(SUBAGENT_SOURCE));
        assert_eq!(session.agent_nickname.as_deref(), Some("aabbccddeeff0011"));
        assert_eq!(session.agent_role.as_deref(), Some("general-purpose"));
        assert_eq!(session.first_user_message, "inspect this subsystem");
        assert_eq!(session.title, "inspect this subsystem");
        assert_eq!(session.tokens_used, 10);
        assert_eq!(
            session.resume_command,
            fs_ops::claude_resume_command("parent-session", Some("F:\\work\\sample-project"))
        );

        let events = preview_range(&file.to_string_lossy(), 0, 10)?;
        fs::remove_dir_all(&claude).ok();
        assert!(events.iter().any(|event| event.role == "assistant"));
        Ok(())
    }

    #[test]
    fn preserves_ai_title_when_later_title_event_is_empty() -> AppResult<()> {
        let claude = temp_dir("cc-session-manager-claude-ai-title-test");
        write_session_values(
            &claude,
            "claude-title.jsonl",
            vec![
                serde_json::json!({
                    "sessionId": "claude-title",
                    "cwd": "F:\\work\\sample-project",
                    "timestamp": "2026-04-20T10:00:00Z",
                    "type": "user",
                    "message": {"role": "user", "content": "first user prompt"}
                }),
                serde_json::json!({
                    "sessionId": "claude-title",
                    "timestamp": "2026-04-20T10:00:10Z",
                    "type": "ai-title",
                    "aiTitle": "Generated Claude Title"
                }),
                serde_json::json!({
                    "sessionId": "claude-title",
                    "timestamp": "2026-04-20T10:00:20Z",
                    "type": "ai-title"
                }),
            ],
        )?;

        let sessions = scan_sessions(&claude)?;
        fs::remove_dir_all(&claude).ok();

        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].title, "Generated Claude Title");
        Ok(())
    }

    #[test]
    fn custom_title_overrides_ai_title() -> AppResult<()> {
        let claude = temp_dir("cc-session-manager-claude-custom-title-test");
        write_session_values(
            &claude,
            "claude-custom.jsonl",
            vec![
                serde_json::json!({
                    "sessionId": "claude-custom",
                    "cwd": "F:\\work\\sample-project",
                    "timestamp": "2026-04-20T10:00:00Z",
                    "type": "user",
                    "message": {"role": "user", "content": "first user prompt"}
                }),
                serde_json::json!({
                    "sessionId": "claude-custom",
                    "timestamp": "2026-04-20T10:00:10Z",
                    "type": "ai-title",
                    "aiTitle": "Generated Claude Title"
                }),
                serde_json::json!({
                    "sessionId": "claude-custom",
                    "timestamp": "2026-04-20T10:00:20Z",
                    "type": "custom-title",
                    "customTitle": "Manual Claude Title"
                }),
            ],
        )?;

        let sessions = scan_sessions(&claude)?;
        fs::remove_dir_all(&claude).ok();

        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].title, "Manual Claude Title");
        Ok(())
    }

    #[test]
    fn reads_hook_session_title_from_stdout() -> AppResult<()> {
        let claude = temp_dir("cc-session-manager-claude-hook-title-test");
        let stdout = serde_json::json!({
            "hookSpecificOutput": {
                "hookEventName": "UserPromptSubmit",
                "sessionTitle": "Hook Claude Title"
            }
        })
        .to_string();
        write_session_values(
            &claude,
            "claude-hook-title.jsonl",
            vec![
                serde_json::json!({
                    "sessionId": "claude-hook-title",
                    "cwd": "F:\\work\\sample-project",
                    "timestamp": "2026-04-20T10:00:00Z",
                    "type": "user",
                    "message": {"role": "user", "content": "first user prompt"}
                }),
                serde_json::json!({
                    "sessionId": "claude-hook-title",
                    "timestamp": "2026-04-20T10:00:10Z",
                    "type": "user",
                    "attachment": {
                        "type": "hook_success",
                        "hookEvent": "UserPromptSubmit",
                        "stdout": stdout
                    }
                }),
            ],
        )?;

        let sessions = scan_sessions(&claude)?;
        fs::remove_dir_all(&claude).ok();

        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].title, "Hook Claude Title");
        Ok(())
    }

    #[test]
    fn falls_back_to_first_user_message_without_explicit_title() -> AppResult<()> {
        let claude = temp_dir("cc-session-manager-claude-first-user-title-test");
        write_session_values(
            &claude,
            "claude-first-user.jsonl",
            vec![serde_json::json!({
                "sessionId": "claude-first-user",
                "cwd": "F:\\work\\sample-project",
                "timestamp": "2026-04-20T10:00:00Z",
                "type": "user",
                "message": {"role": "user", "content": "first user prompt"}
            })],
        )?;

        let sessions = scan_sessions(&claude)?;
        fs::remove_dir_all(&claude).ok();

        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].title, "first user prompt");
        Ok(())
    }

    #[test]
    fn paginates_preview_by_events_not_raw_lines() -> AppResult<()> {
        let claude = temp_dir("cc-session-manager-claude-pagination-test");
        let session_dir = claude.join("projects").join("sample-project");
        fs::create_dir_all(&session_dir)?;
        let file = session_dir.join("claude-page.jsonl");
        let mut out = File::create(&file)?;
        for i in 0..226 {
            let value = if i % 10 == 0 {
                serde_json::json!({
                    "sessionId": "claude-page",
                    "timestamp": "2026-04-20T10:00:00Z",
                    "type": "custom-title",
                    "customTitle": format!("title {i}")
                })
            } else {
                serde_json::json!({
                    "sessionId": "claude-page",
                    "timestamp": "2026-04-20T10:00:00Z",
                    "type": "assistant",
                    "message": {"role": "assistant", "content": format!("event {i}")}
                })
            };
            writeln!(out, "{}", serde_json::to_string(&value)?)?;
        }

        let first = preview_range(&file.to_string_lossy(), 0, 200)?;
        let second = preview_range(&file.to_string_lossy(), first.len(), 200)?;
        fs::remove_dir_all(&claude).ok();

        assert_eq!(first.len(), 200);
        assert_eq!(second.len(), 26);
        assert_eq!(second.last().map(|event| event.index), Some(225));
        Ok(())
    }

    #[test]
    fn performance_exact_resolution_does_not_parse_unrelated_sessions() -> AppResult<()> {
        let root = temp_dir("claude-exact-resolution");
        let target = write_sample_session(&root)?;
        write_session_values(
            &root,
            "unrelated.jsonl",
            vec![serde_json::json!({
                "sessionId": "unrelated", "type": "user", "message": {"role": "user", "content": "other"}
            })],
        )?;
        let (result, counters) = crate::operation_metrics::measured(|| {
            resolve_session_summary(&root, "claude-1", Some(target.to_string_lossy().as_ref()))
        });
        assert_eq!(result?.id, "claude-1");
        assert!(resolve_session_summary(
            &root,
            "wrong-id",
            Some(target.to_string_lossy().as_ref())
        )
        .is_err());
        let companion = target.with_extension("json");
        fs::copy(&target, &companion)?;
        assert!(
            resolve_session_summary(
                &root,
                "claude-1",
                Some(companion.to_string_lossy().as_ref())
            )
            .is_err(),
            "a companion JSON must not become a transcript target"
        );
        let outside = root.join("outside.jsonl");
        fs::copy(&target, &outside)?;
        assert!(resolve_session_summary(
            &root,
            "claude-1",
            Some(outside.to_string_lossy().as_ref())
        )
        .is_err());
        fs::remove_dir_all(root)?;
        assert_eq!(counters.parsed_files, 1);
        Ok(())
    }

    #[test]
    fn performance_unchanged_claude_refresh_reuses_summaries() -> AppResult<()> {
        let root = temp_dir("claude-summary-cache");
        let file = write_sample_session(&root)?;
        let first = scan_sessions(&root)?;
        let (second, counters) = crate::operation_metrics::measured(|| scan_sessions(&root));
        assert_eq!(second?[0].title, first[0].title);
        let mut append = fs::OpenOptions::new().append(true).open(&file)?;
        writeln!(
            append,
            "{}",
            serde_json::json!({"type":"custom-title", "customTitle":"New title"})
        )?;
        drop(append);
        assert_eq!(scan_sessions(&root)?[0].title, "New title");
        fs::remove_dir_all(root)?;
        assert_eq!(counters.parsed_files, 0);
        assert_eq!(counters.cache_hits, 1);
        Ok(())
    }

    #[test]
    fn summary_cache_detects_replacement_with_same_length_and_mtime() -> AppResult<()> {
        let root = temp_dir("claude-cache-replacement");
        let file = write_session_values(
            &root,
            "same.jsonl",
            vec![serde_json::json!({
                "sessionId":"same", "type":"custom-title", "customTitle":"Title A"
            })],
        )?;
        assert_eq!(scan_sessions(&root)?[0].title, "Title A");
        let modified = fs::metadata(&file)?.modified()?;
        let replacement = file.with_extension("replacement");
        fs::write(
            &replacement,
            fs::read_to_string(&file)?.replace("Title A", "Title B"),
        )?;
        fs::OpenOptions::new()
            .write(true)
            .open(&replacement)?
            .set_modified(modified)?;
        fs::rename(&replacement, &file)?;
        assert_eq!(scan_sessions(&root)?[0].title, "Title B");
        assert_eq!(
            resolve_session_summary(&root, "same", Some(file.to_string_lossy().as_ref()))?.title,
            "Title B"
        );
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn preview_range_accepts_unbounded_limit_without_unbounded_preallocation() -> AppResult<()> {
        let claude = temp_dir("cc-session-manager-claude-unbounded-limit-test");
        let file = write_session_values(
            &claude,
            "claude-unbounded.jsonl",
            vec![
                serde_json::json!({
                    "sessionId": "claude-unbounded",
                    "timestamp": "2026-04-20T10:00:00Z",
                    "type": "user",
                    "message": {"role": "user", "content": "hello"}
                }),
                serde_json::json!({
                    "sessionId": "claude-unbounded",
                    "timestamp": "2026-04-20T10:00:10Z",
                    "type": "assistant",
                    "message": {"role": "assistant", "content": "answer"}
                }),
            ],
        )?;

        let events = preview_range(&file.to_string_lossy(), 0, usize::MAX)?;
        fs::remove_dir_all(&claude).ok();

        assert_eq!(events.len(), 2);
        assert_eq!(
            events.last().map(|event| event.text_summary.as_str()),
            Some("answer")
        );
        Ok(())
    }

    #[test]
    fn ignores_api_request_blob_and_internal_wire_events_in_scan_meta_and_preview() -> AppResult<()>
    {
        let claude = temp_dir("cc-session-manager-claude-21339-test");
        let giant_blob = "x".repeat(64 * 1024);
        let file = write_session_values(
            &claude,
            "claude-21339.jsonl",
            vec![
                serde_json::json!({
                    "type": "session-owner",
                    "accountUuid": "acct-1",
                    "sessionId": "claude-21339"
                }),
                serde_json::json!({
                    "type": "api-request-blob",
                    "sessionId": "claude-21339",
                    "message": {
                        "role": "user",
                        "content": format!("<system-reminder>hijack {giant_blob}</system-reminder>")
                    }
                }),
                serde_json::json!({
                    "type": "api-request-shape",
                    "sessionId": "claude-21339",
                    "shape": giant_blob
                }),
                serde_json::json!({
                    "type": "api-request",
                    "sessionId": "claude-21339"
                }),
                serde_json::json!({
                    "type": "atis-latch",
                    "sessionId": "claude-21339"
                }),
                serde_json::json!({
                    "type": "mode",
                    "sessionId": "claude-21339",
                    "mode": "default"
                }),
                serde_json::json!({
                    "type": "file-history-delta",
                    "sessionId": "claude-21339"
                }),
                serde_json::json!({
                    "type": "tools-used",
                    "sessionId": "claude-21339"
                }),
                serde_json::json!({
                    "sessionId": "claude-21339",
                    "cwd": "F:\\work\\claude-21339",
                    "gitBranch": "feat/adapt-21339",
                    "version": "2.1.339",
                    "timestamp": "2026-12-15T01:00:00Z",
                    "type": "user",
                    "message": {
                        "role": "user",
                        "content": "please fix {\"type\":\"api-request-blob\"} handling"
                    }
                }),
                serde_json::json!({
                    "sessionId": "claude-21339",
                    "cwd": "F:\\work\\claude-21339",
                    "gitBranch": "feat/adapt-21339",
                    "effort": "high",
                    "timestamp": "2026-12-15T01:00:10Z",
                    "type": "assistant",
                    "message": {
                        "role": "assistant",
                        "model": "claude-sonnet-4-5",
                        "usage": {"input_tokens": 20, "output_tokens": 10},
                        "content": [{"type": "text", "text": "working on it"}]
                    }
                }),
                serde_json::json!({
                    "sessionId": "claude-21339",
                    "timestamp": "2026-12-15T01:00:15Z",
                    "type": "assistant",
                    "message": {
                        "role": "assistant",
                        "model": "<synthetic>",
                        "content": [{"type": "text", "text": "synthetic notice"}]
                    }
                }),
                serde_json::json!({
                    "sessionId": "claude-21339",
                    "perTurnEffort": "max",
                    "timestamp": "2026-12-15T01:00:20Z",
                    "type": "assistant",
                    "message": {
                        "role": "assistant",
                        "model": "claude-opus-4-6",
                        "usage": {"input_tokens": 5, "output_tokens": 5},
                        "content": [{"type": "text", "text": "done"}]
                    }
                }),
                serde_json::json!({
                    "sessionId": "claude-21339",
                    "timestamp": "2026-12-15T01:00:25Z",
                    "type": "last-prompt",
                    "lastPrompt": "please fix api-request-blob"
                }),
            ],
        )?;

        let sessions = scan_sessions(&claude)?;
        assert_eq!(sessions.len(), 1);
        let session = &sessions[0];
        assert_eq!(
            session.first_user_message,
            "please fix {\"type\":\"api-request-blob\"} handling"
        );
        assert_eq!(
            session.title,
            "please fix {\"type\":\"api-request-blob\"} handling"
        );
        assert_eq!(session.git_branch.as_deref(), Some("feat/adapt-21339"));
        assert_eq!(session.reasoning_effort.as_deref(), Some("max"));
        assert_eq!(session.model.as_deref(), Some("claude-opus-4-6"));
        assert_eq!(session.tokens_used, 40);

        let meta = preview_meta(&file.to_string_lossy())?;
        assert_eq!(meta.id.as_deref(), Some("claude-21339"));
        assert_eq!(meta.cwd.as_deref(), Some("F:\\work\\claude-21339"));
        assert_eq!(meta.cli_version.as_deref(), Some("2.1.339"));
        assert_eq!(meta.timestamp.as_deref(), Some("2026-12-15T01:00:00Z"));

        let events = preview_range(&file.to_string_lossy(), 0, 50)?;
        fs::remove_dir_all(&claude).ok();
        let roles = events.iter().map(|e| e.role.as_str()).collect::<Vec<_>>();
        assert_eq!(roles, vec!["user", "assistant", "assistant", "assistant"]);
        assert_eq!(
            events[0].text_summary,
            "please fix {\"type\":\"api-request-blob\"} handling"
        );
        Ok(())
    }

    #[test]
    fn non_message_summary_extracts_message_content_for_meta_and_antigravity_events() {
        let system_msg = serde_json::json!({
            "type": "system_message",
            "timestamp": "2026-12-15T01:00:00Z",
            "isMeta": true,
            "message": {
                "role": "system",
                "content": [{"type": "text", "text": "Antigravity system instructions"}]
            }
        });
        let event = classify_preview(0, system_msg).expect("system_message event");
        assert_eq!(event.role, "meta");
        assert_eq!(event.text_summary, "Antigravity system instructions");

        let checkpoint = serde_json::json!({
            "type": "checkpoint",
            "timestamp": "2026-12-15T01:01:00Z",
            "isMeta": true,
            "message": {
                "role": "system",
                "content": "Checkpoint saved before refactor"
            }
        });
        let cp_event = classify_preview(1, checkpoint).expect("checkpoint event");
        assert_eq!(cp_event.role, "meta");
        assert_eq!(cp_event.text_summary, "Checkpoint saved before refactor");

        let claude_meta = serde_json::json!({
            "type": "user",
            "isMeta": true,
            "message": {
                "role": "user",
                "content": "Local command caveat note"
            }
        });
        let meta_event = classify_preview(2, claude_meta).expect("meta event");
        assert_eq!(meta_event.role, "meta");
        assert_eq!(meta_event.text_summary, "Local command caveat note");
    }

    #[test]
    fn reads_subagent_sibling_meta_json_for_role_description_and_model() -> AppResult<()> {
        let claude = temp_dir("cc-session-manager-claude-subagent-meta-test");
        let subagents_dir = claude
            .join("projects")
            .join("sample-project")
            .join("parent-1")
            .join("subagents");
        fs::create_dir_all(&subagents_dir)?;
        let transcript = subagents_dir.join("agent-sub001.jsonl");
        fs::write(
            &transcript,
            format!(
                "{}\n",
                serde_json::json!({
                    "sessionId": "parent-1",
                    "agentId": "sub001",
                    "cwd": "F:\\work\\sample-project",
                    "timestamp": "2026-12-15T01:00:00Z",
                    "type": "user",
                    "isSidechain": true,
                    "message": {"role": "user", "content": "very long boilerplate prompt"}
                })
            ),
        )?;
        fs::write(
            subagents_dir.join("agent-sub001.meta.json"),
            serde_json::json!({
                "agentType": "trellis-implement",
                "description": "Implement provider backend fixes",
                "pickedEffortModel": "claude-opus-4-6"
            })
            .to_string(),
        )?;

        let sessions = scan_sessions(&claude)?;
        fs::remove_dir_all(&claude).ok();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].agent_role.as_deref(), Some("trellis-implement"));
        assert_eq!(sessions[0].title, "Implement provider backend fixes");
        assert_eq!(sessions[0].model.as_deref(), Some("claude-opus-4-6"));
        Ok(())
    }
}
