//! Explicit, in-process conversation content search.
//!
//! Data flow:
//! 1. The UI starts one job with an explicit provider and visibility scope.
//! 2. A single worker streams matching rollout files without creating an index.
//! 3. Existing preview classifiers decide which JSONL rows are real conversation messages.
//! 4. The UI polls a bounded status snapshot and may cancel the active job.

use std::collections::HashSet;
use std::io::BufRead;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;

use serde_json::Value;

use crate::error::{AppError, AppResult};
use crate::models::{
    ContentSearchMatch, ContentSearchResult, ContentSearchStart, ContentSearchStatus, ProviderDirs,
    SessionSummary,
};
use crate::{rollout, sessions};

const MAX_MATCHING_SESSIONS: usize = 100;
const MAX_MATCHES_PER_SESSION: usize = 3;
const MAX_QUERY_CHARS: usize = 256;
const PROGRESS_STEP_BYTES: u64 = 4 * 1024 * 1024;
const SNIPPET_BEFORE_CHARS: usize = 72;
const SNIPPET_AFTER_CHARS: usize = 160;

#[derive(Clone)]
struct SearchJob {
    id: u64,
    cancel: Arc<AtomicBool>,
    status: Arc<Mutex<ContentSearchStatus>>,
}

struct SearchManager {
    next_id: AtomicU64,
    active: Mutex<Option<SearchJob>>,
}

struct SearchRequest {
    raw_events: bool,
    provider: String,
    dirs: ProviderDirs,
    query: String,
    rollout_paths: Vec<String>,
}

struct FileScanOutcome {
    matches: Vec<ContentSearchMatch>,
    bytes_read: u64,
    cancelled: bool,
    missing: bool,
}

impl SearchManager {
    fn new() -> Self {
        Self {
            next_id: AtomicU64::new(1),
            active: Mutex::new(None),
        }
    }

    fn start(&self, request: SearchRequest) -> AppResult<ContentSearchStart> {
        validate_request(&request)?;

        let mut active = self
            .active
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some(job) = active.as_ref() {
            let status = job.status.lock().unwrap_or_else(|error| error.into_inner());
            if status.state == "running" {
                return Err(AppError::Other(
                    "已有全文搜索正在运行，请先停止当前搜索".to_string(),
                ));
            }
        }

        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let job = SearchJob {
            id,
            cancel: Arc::new(AtomicBool::new(false)),
            status: Arc::new(Mutex::new(ContentSearchStatus {
                job_id: id,
                state: "running".to_string(),
                query: request.query.clone(),
                scanned_files: 0,
                total_files: 0,
                skipped_files: 0,
                unreadable_files: 0,
                scanned_bytes: 0,
                total_bytes: 0,
                results: Vec::new(),
                truncated: false,
                error: None,
            })),
        };
        let worker_job = job.clone();
        thread::Builder::new()
            .name("cc-sessions-content-search".to_string())
            .spawn(move || run_job(worker_job, request))
            .map_err(|error| AppError::Other(format!("无法启动全文搜索任务: {error}")))?;
        *active = Some(job);
        Ok(ContentSearchStart { job_id: id })
    }

    fn status(&self, job_id: u64) -> AppResult<ContentSearchStatus> {
        let active = self
            .active
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let job = active
            .as_ref()
            .filter(|job| job.id == job_id)
            .ok_or_else(|| AppError::NotFound(format!("全文搜索任务 {job_id}")))?;
        let snapshot = job
            .status
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        Ok(snapshot)
    }

    fn active(&self) -> Option<ContentSearchStart> {
        let active = self
            .active
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let job = active.as_ref()?;
        let status = job.status.lock().unwrap_or_else(|error| error.into_inner());
        (status.state == "running").then_some(ContentSearchStart { job_id: job.id })
    }

    fn cancel(&self, job_id: u64) -> AppResult<()> {
        let active = self
            .active
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let job = active
            .as_ref()
            .filter(|job| job.id == job_id)
            .ok_or_else(|| AppError::NotFound(format!("全文搜索任务 {job_id}")))?;
        let status = job.status.lock().unwrap_or_else(|error| error.into_inner());
        if status.state == "running" {
            job.cancel.store(true, Ordering::Release);
        }
        Ok(())
    }
}

fn manager() -> &'static SearchManager {
    static MANAGER: OnceLock<SearchManager> = OnceLock::new();
    MANAGER.get_or_init(SearchManager::new)
}

pub fn start_content_search(
    provider: String,
    dirs: ProviderDirs,
    query: String,
    rollout_paths: Vec<String>,
    raw_events: bool,
) -> AppResult<ContentSearchStart> {
    manager().start(SearchRequest {
        raw_events,
        provider,
        dirs,
        query: query.trim().to_string(),
        rollout_paths,
    })
}

pub fn content_search_status(job_id: u64) -> AppResult<ContentSearchStatus> {
    manager().status(job_id)
}

pub fn active_content_search() -> AppResult<Option<ContentSearchStart>> {
    Ok(manager().active())
}

pub fn cancel_content_search(job_id: u64) -> AppResult<()> {
    manager().cancel(job_id)
}

fn validate_request(request: &SearchRequest) -> AppResult<()> {
    if !matches!(
        request.provider.as_str(),
        "codex" | "claude" | "opencode" | "cursor" | "antigravity"
    ) {
        return Err(AppError::Other(format!(
            "不支持的 provider: {}",
            request.provider
        )));
    }
    if request.query.chars().count() < 2 {
        return Err(AppError::Other(
            "全文搜索关键词至少需要 2 个字符".to_string(),
        ));
    }
    if request.query.chars().count() > MAX_QUERY_CHARS {
        return Err(AppError::Other(format!(
            "全文搜索关键词不能超过 {MAX_QUERY_CHARS} 个字符"
        )));
    }
    // 目录为空时后端会退回默认值，只有 Codex 没有可用默认目录，必须显式给出。
    if request.provider == "codex" && request.dirs.codex_dir.trim().is_empty() {
        return Err(AppError::Other("Codex 目录不能为空".to_string()));
    }
    if request.query.chars().any(char::is_control) {
        return Err(AppError::Other(
            "全文搜索关键词不能包含控制字符".to_string(),
        ));
    }
    Ok(())
}

fn run_job(job: SearchJob, request: SearchRequest) {
    let result = execute_search(&job, &request);
    let mut status = job.status.lock().unwrap_or_else(|error| error.into_inner());
    match result {
        Ok(()) if job.cancel.load(Ordering::Acquire) => {
            status.state = "cancelled".to_string();
        }
        Ok(()) => {
            status.state = "completed".to_string();
        }
        Err(AppError::Cancelled) => {
            status.state = "cancelled".to_string();
        }
        Err(error) => {
            status.state = "failed".to_string();
            status.error = Some(error.to_string());
        }
    }
}

fn execute_search(job: &SearchJob, request: &SearchRequest) -> AppResult<()> {
    let rollout_paths = request
        .rollout_paths
        .iter()
        .map(|path| {
            if request.provider == "codex" {
                path.strip_suffix(".zst").unwrap_or(path)
            } else {
                path.as_str()
            }
        })
        .collect::<HashSet<_>>();
    let sessions = sessions::list_sessions_cancellable_with_dirs(
        Some(request.provider.clone()),
        request.dirs.clone(),
        &job.cancel,
    )?
    .into_iter()
    .filter(|session| session_matches_scope(session, &rollout_paths))
    .collect::<Vec<_>>();

    if job.cancel.load(Ordering::Acquire) {
        return Ok(());
    }
    scan_sessions(job, sessions, &request.query, request.raw_events)
}

fn scan_sessions(
    job: &SearchJob,
    sessions: Vec<SessionSummary>,
    query: &str,
    raw_events: bool,
) -> AppResult<()> {
    // Cursor 的 Composer 会话拿不到便宜的体积估计（`rollout_bytes` 为 0），
    // 每个会话至少记 1，进度条就退化成"扫到第几个会话"而不是原地不动。
    let total_bytes = sessions
        .iter()
        .map(|session| session.rollout_bytes.max(1))
        .sum();
    {
        let mut status = job.status.lock().unwrap_or_else(|error| error.into_inner());
        status.total_files = sessions.len();
        status.total_bytes = total_bytes;
    }

    let mut completed_bytes = 0u64;
    for session in sessions {
        if job.cancel.load(Ordering::Acquire) {
            return Ok(());
        }
        // 单个会话读取失败（坏行、继承源缺失等）只跳过该会话，不中断整次搜索。
        let outcome = match scan_session_mode(job, &session, query, completed_bytes, raw_events) {
            Ok(outcome) => outcome,
            Err(AppError::Cancelled) => return Err(AppError::Cancelled),
            Err(error) => {
                completed_bytes = completed_bytes.saturating_add(session.rollout_bytes.max(1));
                let mut status = job.status.lock().unwrap_or_else(|error| error.into_inner());
                if status.unreadable_files == 0 {
                    eprintln!("内容搜索跳过无法读取的会话 {}: {error}", session.id);
                }
                status.scanned_files += 1;
                status.unreadable_files += 1;
                status.scanned_bytes = completed_bytes.min(status.total_bytes);
                continue;
            }
        };
        if outcome.cancelled {
            return Ok(());
        }
        completed_bytes = completed_bytes.saturating_add(
            if outcome.missing {
                session.rollout_bytes
            } else {
                outcome.bytes_read
            }
            .max(1),
        );

        let mut status = job.status.lock().unwrap_or_else(|error| error.into_inner());
        status.scanned_files += 1;
        status.scanned_bytes = completed_bytes.min(status.total_bytes);
        if outcome.missing {
            status.skipped_files += 1;
            continue;
        }
        if !outcome.matches.is_empty() {
            status.results.push(ContentSearchResult {
                session,
                matches: outcome.matches,
            });
            if status.results.len() >= MAX_MATCHING_SESSIONS {
                status.truncated = status.scanned_files < status.total_files;
                return Ok(());
            }
        }
    }
    Ok(())
}

fn session_matches_scope(session: &SessionSummary, rollout_paths: &HashSet<&str>) -> bool {
    let path = session.rollout_path.as_str();
    let path = if session.provider == "codex" {
        path.strip_suffix(".zst").unwrap_or(path)
    } else {
        path
    };
    rollout_paths.contains(path)
}

#[cfg(test)]
fn scan_session(
    job: &SearchJob,
    session: &SessionSummary,
    query: &str,
    completed_bytes: u64,
) -> AppResult<FileScanOutcome> {
    scan_session_mode(job, session, query, completed_bytes, false)
}

fn scan_session_mode(
    job: &SearchJob,
    session: &SessionSummary,
    query: &str,
    completed_bytes: u64,
    raw_events: bool,
) -> AppResult<FileScanOutcome> {
    if session.provider == "codex"
        && crate::rollout_io::resolve(std::path::Path::new(&session.rollout_path)).is_ok()
        && (raw_events
            || crate::logical_history::is_paginated(std::path::Path::new(&session.rollout_path))?)
    {
        let history = crate::logical_history::read(
            std::path::Path::new(&session.rollout_path),
            Some(&job.cancel),
        )?;
        if history.paginated || raw_events {
            let events = if raw_events {
                history.raw_events()
            } else {
                history.events()
            };
            return scan_event_sequence(job, session, query, completed_bytes, events, raw_events);
        }
    }
    // 这两个 provider 的会话不是可逐行扫描的文件，先还原成事件序列再匹配。
    match session.provider.as_str() {
        "opencode" => {
            let events =
                crate::opencode_sessions::load_preview_events_from_locator(&session.rollout_path)?;
            return scan_event_sequence(job, session, query, completed_bytes, events, false);
        }
        "cursor" => {
            let events =
                crate::cursor_sessions::load_preview_events_from_locator(&session.rollout_path)?;
            return scan_event_sequence(job, session, query, completed_bytes, events, false);
        }
        "antigravity" => {
            return scan_antigravity_session(job, session, query, completed_bytes);
        }
        _ => {}
    }
    let mut reader = match crate::rollout_io::reader(std::path::Path::new(&session.rollout_path)) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(FileScanOutcome {
                matches: Vec::new(),
                bytes_read: 0,
                cancelled: false,
                missing: true,
            });
        }
        Err(error) => return Err(error.into()),
    };
    let mut line = String::new();
    let mut line_index = 0usize;
    let mut event_offset = 0usize;
    let mut bytes_read = 0u64;
    let mut reported_bytes = 0u64;
    let mut matches = Vec::new();
    let escaped_query = json_string_content(query);

    loop {
        if job.cancel.load(Ordering::Acquire) {
            return Ok(FileScanOutcome {
                matches,
                bytes_read,
                cancelled: true,
                missing: false,
            });
        }
        line.clear();
        let count = reader.read_line(&mut line)?;
        if count == 0 {
            break;
        }
        bytes_read = bytes_read.saturating_add(count as u64);
        if bytes_read.saturating_sub(reported_bytes) >= PROGRESS_STEP_BYTES {
            reported_bytes = bytes_read;
            let mut status = job.status.lock().unwrap_or_else(|error| error.into_inner());
            status.scanned_bytes = completed_bytes
                .saturating_add(bytes_read)
                .min(status.total_bytes);
        }

        let current_line_index = line_index;
        line_index += 1;
        if line.trim().is_empty() {
            continue;
        }
        let current_offset = event_offset;
        event_offset += 1;
        if matches.len() >= MAX_MATCHES_PER_SESSION
            || !line_might_contain_query(&line, query, &escaped_query)
        {
            continue;
        }

        let Ok(raw) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let Some(event) = classify_event(&session.provider, current_line_index, raw) else {
            continue;
        };
        let mixed_assistant_text = rollout::preview_event_has_assistant_text_tool_use(&event);
        if !rollout::preview_event_is_conversation(&event) && !mixed_assistant_text {
            continue;
        }
        let text = rollout::preview_event_text(&event);
        if find_query(&text, query).is_none() {
            continue;
        }
        matches.push(ContentSearchMatch {
            event_key: search_event_key(&event, false),
            raw_event: false,
            event_index: event.index,
            event_offset: current_offset,
            timestamp: event.timestamp,
            role: if mixed_assistant_text {
                "assistant".to_string()
            } else {
                event.role
            },
            snippet: make_snippet(&text, query),
        });
    }

    Ok(FileScanOutcome {
        matches,
        bytes_read,
        cancelled: false,
        missing: false,
    })
}

/// 流式逐行扫描 Antigravity `transcript_full.jsonl`，通过字节预筛与跳过非对话行
/// 避免把几十 MB 会话整文件展开进内存，并及时响应取消标记与进度上报。
fn scan_antigravity_session(
    job: &SearchJob,
    session: &SessionSummary,
    query: &str,
    completed_bytes: u64,
) -> AppResult<FileScanOutcome> {
    let decoded = match crate::antigravity_sessions::decode_locator(&session.rollout_path) {
        Ok(locator) => locator,
        Err(AppError::Path(_)) | Err(AppError::NotFound(_)) => {
            return Ok(FileScanOutcome {
                matches: Vec::new(),
                bytes_read: 0,
                cancelled: false,
                missing: true,
            });
        }
        Err(error) => return Err(error),
    };
    let file = match std::fs::File::open(&decoded.transcript) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(FileScanOutcome {
                matches: Vec::new(),
                bytes_read: 0,
                cancelled: false,
                missing: true,
            });
        }
        Err(error) => return Err(error.into()),
    };
    let mut reader = std::io::BufReader::new(file);
    let mut line = String::with_capacity(8192);
    let mut line_index = 0usize;
    let mut event_idx = 0usize;
    let mut pending_tools = std::collections::VecDeque::new();
    let mut step_events = Vec::with_capacity(8);
    let mut bytes_read = 0u64;
    let mut reported_bytes = 0u64;
    let mut matches = Vec::new();
    let escaped_query = json_string_content(query);

    loop {
        if job.cancel.load(Ordering::Acquire) {
            return Ok(FileScanOutcome {
                matches,
                bytes_read,
                cancelled: true,
                missing: false,
            });
        }
        if matches.len() >= MAX_MATCHES_PER_SESSION {
            break;
        }
        line.clear();
        let count = reader.read_line(&mut line)?;
        if count == 0 {
            break;
        }
        bytes_read = bytes_read.saturating_add(count as u64);
        if bytes_read.saturating_sub(reported_bytes) >= PROGRESS_STEP_BYTES {
            reported_bytes = bytes_read;
            let mut status = job.status.lock().unwrap_or_else(|error| error.into_inner());
            status.scanned_bytes = completed_bytes
                .saturating_add(bytes_read)
                .min(status.total_bytes);
        }

        let current_line = line_index;
        line_index += 1;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let header = crate::antigravity_sessions::scan_header_prefix(trimmed);
        // GENERIC / SYSTEM_MESSAGE / CHECKPOINT 均不是对话消息且每行固定产 1 条事件，直接跳过 JSON 解析。
        if crate::antigravity_sessions::is_fast_skippable_generic_line(header) {
            let _ = pending_tools.pop_front();
            event_idx += 1;
            if line.capacity() > 512 * 1024 {
                line = String::with_capacity(64 * 1024);
            }
            continue;
        }
        if header.contains("\"type\":\"SYSTEM_MESSAGE\"")
            || header.contains("\"type\": \"SYSTEM_MESSAGE\"")
            || header.contains("\"type\":\"CHECKPOINT\"")
            || header.contains("\"type\": \"CHECKPOINT\"")
        {
            event_idx += 1;
            if line.capacity() > 512 * 1024 {
                line = String::with_capacity(64 * 1024);
            }
            continue;
        }

        let might_match = line_might_contain_query(&line, query, &escaped_query);
        if !might_match
            && (header.contains("\"type\":\"ERROR_MESSAGE\"")
                || header.contains("\"type\": \"ERROR_MESSAGE\""))
        {
            event_idx += 1;
            continue;
        }
        if !might_match
            && (header.contains("\"type\":\"USER_INPUT\"")
                || header.contains("\"type\": \"USER_INPUT\""))
            && !trimmed.contains("\"content\":\"\"")
            && !trimmed.contains("\"content\": \"\"")
        {
            pending_tools.clear();
            event_idx += 1;
            continue;
        }

        let Ok(raw) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        if !might_match {
            // 非命中 PLANNER_RESPONSE 只推进 event_idx 与 pending_tools，避免构造 PreviewEvent。
            advance_non_matching_antigravity_step(
                &raw,
                current_line,
                &mut event_idx,
                &mut pending_tools,
            );
            if line.capacity() > 512 * 1024 {
                line = String::with_capacity(64 * 1024);
            }
            continue;
        }

        step_events.clear();
        crate::antigravity_sessions::expand_step_value(
            &raw,
            current_line,
            &decoded.store,
            &mut event_idx,
            &mut pending_tools,
            &mut step_events,
        );
        for event in step_events.drain(..) {
            if matches.len() >= MAX_MATCHES_PER_SESSION {
                break;
            }
            let mixed_assistant_text = rollout::preview_event_has_assistant_text_tool_use(&event);
            if !rollout::preview_event_is_conversation(&event) && !mixed_assistant_text {
                continue;
            }
            let text = rollout::preview_event_text(&event);
            if find_query(&text, query).is_none() {
                continue;
            }
            let event_offset = event.index;
            matches.push(ContentSearchMatch {
                event_key: search_event_key(&event, false),
                raw_event: false,
                event_index: event.index,
                event_offset,
                timestamp: event.timestamp,
                role: if mixed_assistant_text {
                    "assistant".to_string()
                } else {
                    event.role
                },
                snippet: make_snippet(&text, query),
            });
        }
        if line.capacity() > 512 * 1024 {
            line = String::with_capacity(64 * 1024);
        }
    }

    Ok(FileScanOutcome {
        matches,
        bytes_read: session.rollout_bytes.max(bytes_read),
        cancelled: false,
        missing: false,
    })
}

fn advance_non_matching_antigravity_step(
    obj: &Value,
    line_idx: usize,
    event_idx: &mut usize,
    pending_tools: &mut std::collections::VecDeque<(String, String)>,
) {
    let step_type = obj.get("type").and_then(Value::as_str).unwrap_or("");
    let step_index = obj
        .get("step_index")
        .and_then(Value::as_u64)
        .unwrap_or(line_idx as u64);
    match step_type {
        "USER_INPUT" => {
            pending_tools.clear();
            let raw_content = obj.get("content").and_then(Value::as_str).unwrap_or("");
            let text = crate::antigravity_sessions::unwrap_user_request(raw_content);
            let has_media = obj
                .get("media")
                .and_then(Value::as_array)
                .is_some_and(|items| {
                    items.iter().any(|item| {
                        item.get("uri")
                            .and_then(Value::as_str)
                            .is_some_and(|u| !u.trim().is_empty())
                    })
                });
            if !text.is_empty() || has_media {
                *event_idx += 1;
            }
        }
        "PLANNER_RESPONSE" => {
            let mut emitted_any = false;
            if obj
                .get("thinking")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty())
            {
                *event_idx += 1;
                emitted_any = true;
            }
            if obj
                .get("content")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty())
            {
                *event_idx += 1;
                emitted_any = true;
            }
            if let Some(calls) = obj.get("tool_calls").and_then(Value::as_array) {
                for (call_idx, call) in calls.iter().enumerate() {
                    let name = call
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown")
                        .to_string();
                    pending_tools.push_back((format!("ag_{step_index}_{call_idx}"), name));
                    *event_idx += 1;
                    emitted_any = true;
                }
            }
            let has_error = obj
                .get("error")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty())
                || (obj
                    .get("status")
                    .and_then(Value::as_str)
                    .is_some_and(|s| s.eq_ignore_ascii_case("ERROR"))
                    && !emitted_any);
            if has_error {
                *event_idx += 1;
            }
        }
        "GENERIC" => {
            let _ = pending_tools.pop_front();
            *event_idx += 1;
        }
        _ => {
            *event_idx += 1;
        }
    }
}

/// 在已经展开好的事件序列上做匹配，供没有行式存储的 provider 复用。
fn scan_event_sequence(
    job: &SearchJob,
    session: &SessionSummary,
    query: &str,
    completed_bytes: u64,
    events: Vec<crate::models::PreviewEvent>,
    raw_events: bool,
) -> AppResult<FileScanOutcome> {
    let total_events = events.len().max(1);
    let mut matches = Vec::new();

    for (event_offset, event) in events.into_iter().enumerate() {
        if job.cancel.load(Ordering::Acquire) {
            return Ok(FileScanOutcome {
                matches,
                bytes_read: 0,
                cancelled: true,
                missing: false,
            });
        }
        if event_offset % 128 == 0 {
            let approximate =
                session.rollout_bytes.saturating_mul(event_offset as u64) / total_events as u64;
            let mut status = job.status.lock().unwrap_or_else(|error| error.into_inner());
            status.scanned_bytes = completed_bytes
                .saturating_add(approximate)
                .min(status.total_bytes);
        }
        if matches.len() >= MAX_MATCHES_PER_SESSION {
            continue;
        }
        let mixed_assistant_text = rollout::preview_event_has_assistant_text_tool_use(&event);
        if !raw_events && !rollout::preview_event_is_conversation(&event) && !mixed_assistant_text {
            continue;
        }
        let text = if raw_events {
            serde_json::to_string(&event.raw)?
        } else {
            rollout::preview_event_text(&event)
        };
        if find_query(&text, query).is_none() {
            continue;
        }
        matches.push(ContentSearchMatch {
            event_key: search_event_key(&event, raw_events),
            raw_event: raw_events,
            event_index: event.index,
            event_offset: if session.provider == "codex" {
                event.index
            } else {
                event_offset
            },
            timestamp: event.timestamp,
            role: if mixed_assistant_text {
                "assistant".to_string()
            } else {
                event.role
            },
            snippet: make_snippet(&text, query),
        });
    }

    Ok(FileScanOutcome {
        matches,
        bytes_read: session.rollout_bytes,
        cancelled: false,
        missing: false,
    })
}

fn search_event_key(event: &crate::models::PreviewEvent, raw: bool) -> Option<String> {
    if raw {
        return event.raw["ordinal"]
            .as_u64()
            .map(|o| format!("ordinal:{o}"));
    }
    if let Some((thread_id, turn_id, item_id)) = crate::logical_history::item_key(&event.raw) {
        let target = crate::models::PaginatedItemTarget {
            thread_id,
            turn_id,
            item_id,
        };
        return Some(format!("item:{}", serde_json::to_string(&target).ok()?));
    }
    event.raw["uuid"].as_str().map(|id| format!("uuid:{id}"))
}

fn classify_event(provider: &str, index: usize, raw: Value) -> Option<crate::models::PreviewEvent> {
    match provider {
        "codex" => Some(rollout::classify_preview(index, raw)),
        // Cursor、OpenCode 与 Antigravity 都会先合成 Claude 形状的记录再分类。
        "claude" | "cursor" | "antigravity" => crate::claude_sessions::classify_preview(index, raw),
        _ => None,
    }
}

fn find_query(text: &str, query: &str) -> Option<usize> {
    if query.is_ascii() {
        text.as_bytes()
            .windows(query.len())
            .position(|window| window.eq_ignore_ascii_case(query.as_bytes()))
    } else {
        text.find(query)
    }
}

fn json_string_content(text: &str) -> String {
    let encoded = serde_json::to_string(text).expect("serializing a string cannot fail");
    encoded[1..encoded.len() - 1].to_string()
}

fn line_might_contain_query(line: &str, query: &str, escaped_query: &str) -> bool {
    find_query(line, query).is_some()
        || (escaped_query != query && find_query(line, escaped_query).is_some())
        // A valid JSON string may encode any character as `\uXXXX`; parse such
        // lines before deciding so the raw-byte prefilter cannot hide content.
        || line.contains("\\u")
}

fn make_snippet(text: &str, query: &str) -> String {
    let Some(position) = find_query(text, query) else {
        return String::new();
    };
    let before = text[..position]
        .chars()
        .rev()
        .take(SNIPPET_BEFORE_CHARS)
        .collect::<String>()
        .chars()
        .rev()
        .collect::<String>();
    let match_and_after = text[position..]
        .chars()
        .take(query.chars().count() + SNIPPET_AFTER_CHARS)
        .collect::<String>();
    let mut snippet = compact_whitespace(&format!("{before}{match_and_after}"));
    if before.chars().count() == SNIPPET_BEFORE_CHARS {
        snippet.insert_str(0, "...");
    }
    if text[position..].chars().count() > query.chars().count() + SNIPPET_AFTER_CHARS {
        snippet.push_str("...");
    }
    snippet
}

fn compact_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    use serde_json::json;

    use super::*;

    fn temp_file(name: &str, lines: &[Value]) -> std::path::PathBuf {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("cc-sessions-search-{name}-{unique}"));
        fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("session.jsonl");
        let body = lines
            .iter()
            .map(|line| serde_json::to_string(line).expect("json"))
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(&path, format!("{body}\n")).expect("fixture");
        path
    }

    fn session(provider: &str, path: &std::path::Path) -> SessionSummary {
        SessionSummary {
            provider: provider.to_string(),
            id: "search-session".to_string(),
            resume_command: String::new(),
            rollout_path: path.to_string_lossy().into_owned(),
            cwd: "/tmp/project".to_string(),
            cwd_display: "project".to_string(),
            title: "Search session".to_string(),
            first_user_message: "first".to_string(),
            model: None,
            reasoning_effort: None,
            source: None,
            agent_nickname: None,
            agent_role: None,
            conversion_origin: None,
            tokens_used: 0,
            created_at: 0,
            updated_at: 0,
            activity_at_ms: None,
            archived: false,
            git_branch: None,
            rollout_bytes: fs::metadata(path).expect("metadata").len(),
            logs_count: 0,
            has_backup: false,
        }
    }

    fn test_job() -> SearchJob {
        SearchJob {
            id: 1,
            cancel: Arc::new(AtomicBool::new(false)),
            status: Arc::new(Mutex::new(ContentSearchStatus {
                job_id: 1,
                state: "running".to_string(),
                query: "needle".to_string(),
                scanned_files: 0,
                total_files: 1,
                skipped_files: 0,
                unreadable_files: 0,
                scanned_bytes: 0,
                total_bytes: u64::MAX,
                results: Vec::new(),
                truncated: false,
                error: None,
            })),
        }
    }

    #[test]
    fn compressed_legacy_content_search_preserves_offsets_and_raw_results() {
        let plain = temp_file(
            "compressed-search",
            &[
                json!({"type":"session_meta","payload":{"id":"compressed"}}),
                json!({"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"needle 中文"}]}}),
            ],
        );
        let bytes = fs::read(&plain).unwrap();
        let packed = plain.with_extension("jsonl.zst");
        fs::write(
            &packed,
            zstd::stream::encode_all(bytes.as_slice(), 3).unwrap(),
        )
        .unwrap();
        fs::remove_file(&plain).unwrap();
        for path in [&plain, &packed] {
            for raw_events in [false, true] {
                let mut target = session("codex", &packed);
                target.rollout_path = path.to_string_lossy().into_owned();
                let outcome =
                    scan_session_mode(&test_job(), &target, "needle", 0, raw_events).unwrap();
                assert_eq!(outcome.matches.len(), 1);
                assert_eq!(outcome.matches[0].event_index, 1);
                assert!(outcome.matches[0].snippet.contains("needle"));
                assert!(!outcome.missing);
            }
        }
        fs::remove_dir_all(plain.parent().unwrap()).unwrap();
    }

    #[test]
    fn unreadable_session_is_skipped_without_failing_the_search() {
        // A fork whose inherited source was deleted cannot be read logically.
        let broken = temp_file(
            "orphan-fork",
            &[
                json!({"type":"session_meta","payload":{"id":"fork","history_mode":"paginated","history_base":{"thread_id":"deleted-parent","end_ordinal_exclusive":1,"end_byte_offset":1}}}),
            ],
        );
        let good = temp_file(
            "readable",
            &[
                json!({"type":"session_meta","payload":{"id":"good"}}),
                json!({"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"needle here"}]}}),
            ],
        );
        for raw_events in [false, true] {
            let job = test_job();
            job.status.lock().unwrap().total_files = 2;
            scan_sessions(
                &job,
                vec![session("codex", &broken), session("codex", &good)],
                "needle",
                raw_events,
            )
            .unwrap();
            let status = job.status.lock().unwrap();
            assert_eq!(status.scanned_files, 2);
            assert_eq!(status.unreadable_files, 1);
            assert_eq!(status.results.len(), 1);
        }
        fs::remove_dir_all(broken.parent().unwrap()).unwrap();
        fs::remove_dir_all(good.parent().unwrap()).unwrap();
    }

    #[test]
    fn r06_paginated_search_does_not_match_context_or_obsolete_snapshots() {
        let path = temp_file(
            "logical",
            &[
                json!({"type":"session_meta","payload":{"id":"s","history_mode":"paginated"}}),
                json!({"type":"response_item","payload":{"type":"message","role":"user","content":[{"text":"needle copy"}]}}),
                json!({"type":"event_msg","payload":{"type":"item_completed","thread_id":"s","turn_id":"t","item":{"id":"u","type":"UserMessage","content":[{"type":"text","text":"needle current"}]}}}),
                json!({"type":"event_msg","payload":{"type":"item_completed","thread_id":"s","turn_id":"t","item":{"id":"a","type":"AgentMessage","content":[{"type":"Text","text":"needle obsolete"}]}}}),
                json!({"type":"event_msg","payload":{"type":"item_completed","thread_id":"s","turn_id":"t","item":{"id":"a","type":"AgentMessage","content":[{"type":"Text","text":"current answer"}]}}}),
            ],
        );
        let result = scan_session(&test_job(), &session("codex", &path), "needle", 0).unwrap();
        assert_eq!(result.matches.len(), 1);
        assert_eq!(result.matches[0].event_index, 2);
        let obsolete = scan_session(&test_job(), &session("codex", &path), "obsolete", 0).unwrap();
        assert!(obsolete.matches.is_empty());
        let raw =
            scan_session_mode(&test_job(), &session("codex", &path), "obsolete", 0, true).unwrap();
        assert_eq!(raw.matches.len(), 1);
        assert!(raw.matches[0].raw_event);
        assert!(result.matches[0]
            .event_key
            .as_ref()
            .unwrap()
            .contains("\"item_id\":\"u\""));
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn searches_later_codex_conversation_messages_only() {
        let path = temp_file(
            "codex",
            &[
                json!({"type":"response_item","payload":{"type":"message","role":"user","content":[{"text":"first prompt"}]}}),
                json!({"type":"event_msg","payload":{"type":"user_message","message":"later needle prompt"}}),
                json!({"type":"response_item","payload":{"type":"message","role":"user","content":[{"text":"later needle prompt"}]}}),
                json!({"type":"response_item","payload":{"type":"function_call_output","output":"needle in tool output"}}),
                json!({"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"text":"later needle answer"}]}}),
            ],
        );
        let result =
            scan_session(&test_job(), &session("codex", &path), "needle", 0).expect("search");
        assert_eq!(result.matches.len(), 2);
        assert_eq!(result.matches[0].role, "user");
        assert_eq!(result.matches[0].event_index, 2);
        assert_eq!(result.matches[1].role, "assistant");
        assert_eq!(result.matches[1].event_index, 4);
        fs::remove_dir_all(path.parent().expect("parent")).ok();
    }

    #[test]
    fn searches_later_claude_user_messages() {
        let path = temp_file(
            "claude",
            &[
                json!({"type":"user","message":{"role":"user","content":"first prompt"}}),
                json!({"type":"assistant","message":{"role":"assistant","content":[{"type":"thinking","thinking":"needle reasoning"}]}}),
                json!({"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","name":"needle_tool","input":{"query":"needle"}}]}}),
                json!({"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"assistant needle answer"},{"type":"tool_use","name":"Search","input":{}}]}}),
                json!({"type":"user","message":{"role":"user","content":"later needle prompt"}}),
            ],
        );
        let result =
            scan_session(&test_job(), &session("claude", &path), "needle", 0).expect("search");
        assert_eq!(result.matches.len(), 2);
        assert_eq!(result.matches[0].role, "assistant");
        assert_eq!(result.matches[0].event_index, 3);
        assert_eq!(result.matches[1].role, "user");
        assert_eq!(result.matches[1].event_index, 4);
        fs::remove_dir_all(path.parent().expect("parent")).ok();
    }

    #[test]
    fn searches_opencode_sqlite_conversation_text_only() -> AppResult<()> {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let root = std::env::temp_dir().join(format!("cc-sessions-search-opencode-{unique}"));
        fs::create_dir_all(&root)?;
        let connection =
            rusqlite::Connection::open(crate::opencode_sessions::database_path(&root))?;
        connection.execute_batch(
            "PRAGMA foreign_keys = ON;
             CREATE TABLE session (id TEXT PRIMARY KEY, project_id TEXT NOT NULL, parent_id TEXT, slug TEXT NOT NULL, directory TEXT NOT NULL, title TEXT NOT NULL, version TEXT NOT NULL, time_created INTEGER NOT NULL, time_updated INTEGER NOT NULL, time_archived INTEGER);
             CREATE TABLE message (id TEXT PRIMARY KEY, session_id TEXT NOT NULL REFERENCES session(id) ON DELETE CASCADE, time_created INTEGER NOT NULL, time_updated INTEGER NOT NULL, data TEXT NOT NULL);
             CREATE TABLE part (id TEXT PRIMARY KEY, message_id TEXT NOT NULL REFERENCES message(id) ON DELETE CASCADE, session_id TEXT NOT NULL REFERENCES session(id) ON DELETE CASCADE, time_created INTEGER NOT NULL, time_updated INTEGER NOT NULL, data TEXT NOT NULL);",
        )?;
        connection.execute(
            "INSERT INTO session VALUES ('ses_search', 'global', NULL, 'slug', 'F:\\project', 'Search', '1.0', 1000, 4000, NULL)",
            [],
        )?;
        connection.execute(
            "INSERT INTO message VALUES ('msg_user', 'ses_search', 1000, 1000, ?1)",
            [json!({"role":"user"}).to_string()],
        )?;
        connection.execute(
            "INSERT INTO message VALUES ('msg_process', 'ses_search', 2000, 2000, ?1)",
            [json!({"role":"assistant","parentID":"msg_user","finish":"tool-calls"}).to_string()],
        )?;
        connection.execute(
            "INSERT INTO message VALUES ('msg_final', 'ses_search', 3000, 3000, ?1)",
            [json!({"role":"assistant","parentID":"msg_user","finish":"stop"}).to_string()],
        )?;
        for (id, message, created, data) in [
            (
                "part_user",
                "msg_user",
                1000,
                json!({"type":"text","text":"visible needle prompt"}),
            ),
            (
                "part_reasoning",
                "msg_process",
                2000,
                json!({"type":"reasoning","text":"hidden needle reasoning"}),
            ),
            (
                "part_tool",
                "msg_process",
                2100,
                json!({"type":"tool","callID":"call_1","tool":"needle_tool","state":{"input":{"query":"needle"}}}),
            ),
            (
                "part_final",
                "msg_final",
                3000,
                json!({"type":"text","text":"visible needle answer"}),
            ),
        ] {
            connection.execute(
                "INSERT INTO part VALUES (?1, ?2, 'ses_search', ?3, ?3, ?4)",
                rusqlite::params![id, message, created, data.to_string()],
            )?;
        }
        drop(connection);

        let session = crate::opencode_sessions::list_sessions(&root)?
            .into_iter()
            .next()
            .expect("OpenCode fixture session");
        let result = scan_session(&test_job(), &session, "needle", 0)?;

        assert_eq!(result.matches.len(), 2);
        assert_eq!(result.matches[0].role, "user");
        assert_eq!(result.matches[0].snippet, "visible needle prompt");
        assert_eq!(result.matches[1].role, "assistant");
        assert_eq!(result.matches[1].snippet, "visible needle answer");
        fs::remove_dir_all(root).ok();
        Ok(())
    }

    #[test]
    fn searches_text_that_is_escaped_in_json() {
        let path = temp_file(
            "escaped",
            &[
                json!({"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"text":"say \"needle\" here"}]}}),
            ],
        );
        let result =
            scan_session(&test_job(), &session("codex", &path), "\"needle\"", 0).expect("search");
        assert_eq!(result.matches.len(), 1);
        assert_eq!(result.matches[0].snippet, "say \"needle\" here");
        fs::remove_dir_all(path.parent().expect("parent")).ok();
    }

    #[test]
    fn searches_unicode_escaped_json_content() {
        let path = temp_file("unicode-escaped", &[]);
        fs::write(
            &path,
            concat!(
                r#"{"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"text":"\u4f60\u597d"}]}}"#,
                "\n"
            ),
        )
        .expect("fixture");

        let result =
            scan_session(&test_job(), &session("codex", &path), "你好", 0).expect("search");
        assert_eq!(result.matches.len(), 1);
        assert_eq!(result.matches[0].snippet, "你好");
        fs::remove_dir_all(path.parent().expect("parent")).ok();
    }

    #[test]
    fn requested_rollout_paths_are_the_authoritative_backend_scope() {
        let included_path = temp_file("scope-included", &[json!({"type":"session_meta"})]);
        let excluded_path = temp_file("scope-excluded", &[json!({"type":"session_meta"})]);
        let mut included = session("codex", &included_path);
        included.archived = true;
        included.agent_role = Some("worker".to_string());
        let excluded = session("codex", &excluded_path);
        let rollout_paths = HashSet::from([included.rollout_path.as_str()]);

        assert!(session_matches_scope(&included, &rollout_paths));
        assert!(!session_matches_scope(&excluded, &rollout_paths));
        fs::remove_dir_all(included_path.parent().expect("parent")).ok();
        fs::remove_dir_all(excluded_path.parent().expect("parent")).ok();
    }

    #[test]
    fn marks_missing_rollout_without_failing_the_search() {
        let path = temp_file("missing", &[json!({"type":"session_meta"})]);
        let missing_session = session("codex", &path);
        fs::remove_dir_all(path.parent().expect("parent")).expect("remove fixture");

        let outcome = scan_session(&test_job(), &missing_session, "needle", 0)
            .expect("missing rollout should be a counted search outcome");

        assert!(outcome.missing);
        assert!(!outcome.cancelled);
        assert_eq!(outcome.bytes_read, 0);
        assert!(outcome.matches.is_empty());
    }

    #[test]
    fn cancellation_stops_before_claude_discovery_reads_session_files() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let root = std::env::temp_dir().join(format!("cc-sessions-cancel-{unique}"));
        let claude_dir = root.join("claude");
        let project_dir = claude_dir.join("projects").join("project");
        fs::create_dir_all(&project_dir).expect("project dir");
        fs::write(project_dir.join("invalid.jsonl"), [0xff]).expect("invalid fixture");

        let job = test_job();
        job.cancel.store(true, Ordering::Release);
        let request = SearchRequest {
            raw_events: false,
            provider: "claude".to_string(),
            dirs: ProviderDirs {
                codex_dir: root.join("codex").to_string_lossy().into_owned(),
                claude_dir: Some(claude_dir.to_string_lossy().into_owned()),
                opencode_dir: Some(root.join("opencode").to_string_lossy().into_owned()),
                cursor_dir: Some(root.join("cursor").to_string_lossy().into_owned()),
                cursor_agent_dir: Some(root.join("cursor-agent").to_string_lossy().into_owned()),
                antigravity_dir: Some(root.join("antigravity-cli").to_string_lossy().into_owned()),
                antigravity_app_dir: Some(root.join("antigravity").to_string_lossy().into_owned()),
            },
            query: "needle".to_string(),
            rollout_paths: Vec::new(),
        };

        let result = execute_search(&job, &request);
        fs::remove_dir_all(root).ok();

        assert!(matches!(result, Err(AppError::Cancelled)));
    }

    #[test]
    fn active_search_is_discoverable_only_while_running() {
        let manager = SearchManager::new();
        let job = test_job();
        *manager
            .active
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(job.clone());

        assert_eq!(manager.active().expect("running job").job_id, job.id);
        job.status
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .state = "completed".to_string();
        assert!(manager.active().is_none());
    }

    #[test]
    fn streams_antigravity_search_skipping_generic_tool_outputs_and_honoring_cancel() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let root = std::env::temp_dir().join(format!("cc-sessions-ag-search-{unique}"));
        let logs = root
            .join("brain")
            .join("ag-search-1")
            .join(".system_generated")
            .join("logs");
        fs::create_dir_all(&logs).expect("logs dir");
        let transcript = logs.join("transcript_full.jsonl");
        let huge_generic_with_needle =
            format!("tool output containing needle {}", "z".repeat(128 * 1024));
        let lines = [
            json!({
                "step_index": 0,
                "type": "USER_INPUT",
                "created_at": "2026-12-01T00:00:00Z",
                "content": "<USER_REQUEST>\nplease find needle in logs\n</USER_REQUEST>"
            }),
            json!({
                "step_index": 1,
                "type": "PLANNER_RESPONSE",
                "created_at": "2026-12-01T00:00:01Z",
                "thinking": "searching needle privately",
                "tool_calls": [{"name": "read_file", "args": {"Path": "/tmp/a.rs"}}]
            }),
            json!({
                "step_index": 2,
                "type": "GENERIC",
                "created_at": "2026-12-01T00:00:02Z",
                "content": huge_generic_with_needle
            }),
            json!({
                "step_index": 3,
                "type": "PLANNER_RESPONSE",
                "created_at": "2026-12-01T00:00:03Z",
                "content": "Found the needle in answer."
            }),
        ];
        fs::write(
            &transcript,
            lines
                .iter()
                .map(|v| serde_json::to_string(v).unwrap())
                .collect::<Vec<_>>()
                .join("\n")
                + "\n",
        )
        .expect("write transcript");

        let locator = crate::antigravity_sessions::encode_locator(
            &crate::antigravity_sessions::SessionLocator {
                store: "app".into(),
                root: root.to_string_lossy().into_owned(),
                transcript: transcript.to_string_lossy().into_owned(),
                session: "ag-search-1".into(),
            },
        )
        .expect("encode locator");

        let mut summary = session("antigravity", &transcript);
        summary.id = "ag-search-1".into();
        summary.rollout_path = locator;

        let outcome = scan_session(&test_job(), &summary, "needle", 0).expect("scan antigravity");
        assert!(!outcome.missing);
        assert!(!outcome.cancelled);
        // Should match ONLY user (event 0) and assistant reply (event 4), NOT thinking (1) or GENERIC (3)
        assert_eq!(outcome.matches.len(), 2);
        assert_eq!(outcome.matches[0].role, "user");
        assert_eq!(outcome.matches[0].event_offset, 0);
        assert_eq!(outcome.matches[1].role, "assistant");
        assert_eq!(outcome.matches[1].event_offset, 4);

        // Verify cancellation immediately aborts scanning
        let cancelled_job = test_job();
        cancelled_job.cancel.store(true, Ordering::Release);
        let cancelled =
            scan_session(&cancelled_job, &summary, "needle", 0).expect("cancelled scan");
        assert!(cancelled.cancelled);
        assert!(cancelled.matches.is_empty());

        fs::remove_dir_all(root).ok();
    }
}
