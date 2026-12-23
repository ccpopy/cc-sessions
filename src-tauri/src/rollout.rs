use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Mutex, OnceLock};
use std::time::SystemTime;

use serde_json::Value;

use crate::error::{ensure_not_cancelled, AppResult};
use crate::models::{
    PreviewEvent, SessionMetaBrief, TimelineMessageBrief, UserPromptBrief, UserPromptList,
};

const PREVIEW_CAPACITY_HINT_MAX: usize = 1024;

#[derive(Clone, Copy)]
struct TokenTotalCacheEntry {
    file_len: u64,
    modified: Option<SystemTime>,
    total: i64,
}

fn token_total_cache() -> &'static Mutex<HashMap<PathBuf, TokenTotalCacheEntry>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, TokenTotalCacheEntry>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}
fn classify(index: usize, raw: Value) -> PreviewEvent {
    let timestamp = raw
        .get("timestamp")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let outer_type = raw
        .get("type")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let payload_type = raw
        .get("payload")
        .and_then(|p| p.get("type"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    let (role, kind, text_summary) = match (outer_type.as_str(), payload_type.as_str()) {
        ("event_msg", "item_completed") => {
            let item = &raw["payload"]["item"];
            let role = match item["type"].as_str() {
                Some("UserMessage") => "user",
                Some("AgentMessage") => "assistant",
                Some(
                    "CommandExecution"
                    | "McpToolCall"
                    | "FileChange"
                    | "WebSearch"
                    | "ImageView"
                    | "CollabAgentToolCall"
                    | "DynamicToolCall"
                    | "ImageGeneration"
                    | "Extension",
                ) => "tool_call",
                Some("SubAgentActivity") => "subagent",
                Some("Reasoning") => "reasoning",
                Some("Plan" | "ContextCompaction" | "Sleep") => "meta",
                _ => "other",
            };
            (
                role.into(),
                "item_completed".into(),
                trim(&canonical_item_text(item), 120),
            )
        }
        ("token_usage_record", _) => {
            let total = token_total_from_value(&raw).unwrap_or(0);
            (
                "meta".into(),
                "token_usage_record".into(),
                format!("tokens: {}", total),
            )
        }
        ("event_msg", "task_complete") if raw["payload"]["error"]["message"].is_string() => (
            "error".into(),
            "turn_error".into(),
            raw["payload"]["error"]["message"]
                .as_str()
                .unwrap()
                .to_string(),
        ),
        ("session_meta", _) => ("meta".into(), "session_meta".into(), "会话元数据".into()),
        ("event_msg", "task_started") => ("meta".into(), "task_started".into(), "任务开始".into()),
        ("event_msg", "token_count") => {
            let total = token_total_from_value(&raw).unwrap_or(0);
            (
                "meta".into(),
                "token_count".into(),
                format!("tokens: {}", total),
            )
        }
        ("event_msg", "agent_message") => {
            let text = raw
                .get("payload")
                .and_then(|p| p.get("message"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            ("assistant".into(), "agent_message".into(), trim(&text, 120))
        }
        ("event_msg", "user_message") => {
            let text = raw
                .get("payload")
                .and_then(|p| p.get("message"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            ("user".into(), "user_message".into(), trim(&text, 120))
        }
        ("event_msg", "sub_agent_activity") => (
            "subagent".into(),
            "sub_agent_activity".into(),
            subagent_activity_summary(&raw),
        ),
        ("response_item", "message") => {
            let role_name = raw
                .get("payload")
                .and_then(|p| p.get("role"))
                .and_then(|v| v.as_str())
                .unwrap_or("assistant")
                .to_string();
            let text = flatten_content(raw.get("payload").and_then(|p| p.get("content")));
            (role_name, "message".into(), trim(&text, 120))
        }
        ("response_item", "agent_message") => (
            "subagent".into(),
            "agent_message".into(),
            subagent_message_summary(&raw),
        ),
        ("response_item", "reasoning") => {
            let text = flatten_content(raw.get("payload").and_then(|p| p.get("content")));
            ("reasoning".into(), "reasoning".into(), trim(&text, 80))
        }
        ("response_item", "function_call") => {
            let name = raw
                .get("payload")
                .and_then(|p| p.get("name"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            ("tool_call".into(), "function_call".into(), name)
        }
        ("response_item", "function_call_output") => (
            "tool_result".into(),
            "function_call_output".into(),
            "工具返回".into(),
        ),
        _ => (
            "other".into(),
            format!("{}/{}", outer_type, payload_type),
            String::new(),
        ),
    };

    PreviewEvent {
        index,
        timestamp,
        role,
        kind,
        text_summary,
        raw,
    }
}

pub(crate) fn classify_preview(index: usize, raw: Value) -> PreviewEvent {
    classify(index, raw)
}

pub(crate) fn classify_history(index: usize, raw: Value, canonical: bool) -> PreviewEvent {
    let mut event = classify(index, raw);
    if canonical && raw_type(&event) == "response_item" && payload_type(&event) == "message" {
        event.role = "context".into();
    }
    event
}

fn subagent_activity_summary(raw: &Value) -> String {
    let payload = raw.get("payload");
    let agent = payload
        .and_then(|value| value.get("agent_path"))
        .and_then(Value::as_str)
        .map(short_agent_name)
        .filter(|value| !value.is_empty())
        .unwrap_or("子智能体");
    let kind = payload
        .and_then(|value| value.get("kind"))
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let activity = match kind {
        "started" => "已启动".to_string(),
        "interacted" => "有新活动".to_string(),
        "interrupted" => "已中断".to_string(),
        other => format!("活动：{other}"),
    };
    format!("{agent} {activity}")
}

fn subagent_message_summary(raw: &Value) -> String {
    let payload = raw.get("payload");
    let author = payload
        .and_then(|value| value.get("author"))
        .and_then(Value::as_str)
        .map(short_agent_name)
        .filter(|value| !value.is_empty())
        .unwrap_or("子智能体");
    let message_type = flatten_content(payload.and_then(|value| value.get("content")));
    if message_type.contains("Message Type: FINAL_ANSWER") {
        format!("{author} 已完成")
    } else {
        format!("{author} 发来更新")
    }
}

fn short_agent_name(path: &str) -> &str {
    path.trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or(path)
}

fn flatten_content(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(|x| {
                x.get("text")
                    .and_then(|t| t.as_str())
                    .map(|s| s.to_string())
                    .or_else(|| x.as_str().map(|s| s.to_string()))
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn trim(s: &str, n: usize) -> String {
    let flat: String = s.chars().filter(|c| *c != '\n').collect();
    if flat.chars().count() <= n {
        flat
    } else {
        let mut out: String = flat.chars().take(n).collect();
        out.push('…');
        out
    }
}

pub fn preview_event_is_conversation(event: &PreviewEvent) -> bool {
    if is_internal_codex_context_message(event) {
        return false;
    }
    if !matches!(event.role.as_str(), "user" | "assistant") {
        return false;
    }

    let raw_message_role = event
        .raw
        .get("message")
        .and_then(|message| message.get("role"))
        .and_then(Value::as_str);
    if raw_message_role.is_some() {
        return true;
    }

    (raw_type(event) == "response_item" && payload_type(event) == "message")
        || (raw_type(event) == "event_msg" && payload_type(event) == "item_completed")
}

pub(crate) fn preview_event_has_assistant_text_tool_use(event: &PreviewEvent) -> bool {
    if event.role != "tool_call" {
        return false;
    }
    let Some(message) = event.raw.get("message") else {
        return false;
    };
    if message.get("role").and_then(Value::as_str) != Some("assistant") {
        return false;
    }
    message
        .get("content")
        .and_then(Value::as_array)
        .is_some_and(|items| {
            let has_tool_use = items
                .iter()
                .any(|item| item.get("type").and_then(Value::as_str) == Some("tool_use"));
            let has_text = items.iter().any(|item| {
                item.get("type").and_then(Value::as_str) == Some("text")
                    && item
                        .get("text")
                        .and_then(Value::as_str)
                        .is_some_and(|text| !text.trim().is_empty())
            });
            has_tool_use && has_text
        })
}

pub fn preview_event_is_conversation_or_reasoning(event: &PreviewEvent) -> bool {
    preview_event_is_conversation(event) || event.role == "reasoning"
}

fn assistant_message_phase(event: &PreviewEvent) -> Option<&str> {
    if event.role != "assistant" {
        return None;
    }
    event
        .raw
        .get("payload")
        .and_then(|payload| {
            payload
                .get("phase")
                .or_else(|| payload.get("item").and_then(|item| item.get("phase")))
        })
        .and_then(Value::as_str)
        .or_else(|| {
            event
                .raw
                .get("message")
                .and_then(|message| message.get("phase"))
                .and_then(Value::as_str)
        })
}

/// CLI 对话预览的流式规整器。
///
/// Codex 用 `phase=commentary/final_answer` 区分过程播报与最终答复；旧版 Codex
/// 和 Claude 没有 phase，此时保留每轮最后一条 assistant 消息。推理消息会保持
/// 原有顺序，只有中间 assistant 消息会被省略。
#[derive(Default)]
pub struct ConversationDisplayReducer {
    pending_turn: Vec<PreviewEvent>,
}

impl ConversationDisplayReducer {
    pub fn push(&mut self, event: PreviewEvent, out: &mut Vec<PreviewEvent>) {
        if event.role == "user" && preview_event_is_conversation(&event) {
            self.flush_pending_turn(out);
            out.push(event);
        } else {
            let is_final = assistant_message_phase(&event) == Some("final_answer");
            self.pending_turn.push(event);
            if is_final {
                self.flush_pending_turn(out);
            }
        }
    }

    pub fn finish(&mut self, out: &mut Vec<PreviewEvent>) {
        self.flush_pending_turn(out);
    }

    fn flush_pending_turn(&mut self, out: &mut Vec<PreviewEvent>) {
        if self.pending_turn.is_empty() {
            return;
        }

        let has_explicit_phase = self
            .pending_turn
            .iter()
            .any(|event| event.role == "assistant" && assistant_message_phase(event).is_some());
        let final_index = if has_explicit_phase {
            self.pending_turn.iter().rposition(|event| {
                event.role == "assistant" && assistant_message_phase(event) == Some("final_answer")
            })
        } else {
            self.pending_turn
                .iter()
                .rposition(|event| event.role == "assistant")
        };

        for (index, event) in self.pending_turn.drain(..).enumerate() {
            if event.role != "assistant" || final_index == Some(index) {
                out.push(event);
            }
        }
    }
}

fn is_internal_codex_context_message(event: &PreviewEvent) -> bool {
    if payload_type(event) == "item_completed" {
        return false;
    }
    if event.role != "user" {
        return false;
    }
    let text = preview_event_text(event).trim().to_string();
    if text.is_empty() {
        return false;
    }
    let first_line = normalize_prompt_heading(text.lines().next().unwrap_or(""));
    is_internal_codex_context_text(&first_line, &text)
}

fn is_internal_codex_context_text(first_line: &str, text: &str) -> bool {
    (first_line.starts_with("AGENTS.md instructions") && text.contains("<INSTRUCTIONS>"))
        || (first_line == "<environment_context>" && text.contains("</environment_context>"))
        || (first_line == "<recommended_plugins>" && text.contains("</recommended_plugins>"))
}

fn normalize_prompt_heading(line: &str) -> String {
    line.trim().trim_start_matches('#').trim_start().to_string()
}

fn raw_type(event: &PreviewEvent) -> &str {
    event.raw.get("type").and_then(Value::as_str).unwrap_or("")
}

fn payload_type(event: &PreviewEvent) -> &str {
    event
        .raw
        .get("payload")
        .and_then(|payload| payload.get("type"))
        .and_then(Value::as_str)
        .unwrap_or("")
}

pub fn preview_event_text(event: &PreviewEvent) -> String {
    if payload_type(event) == "item_completed" {
        return canonical_item_text(&event.raw["payload"]["item"]);
    }
    if let Some(message) = event.raw.get("message") {
        let content = message.get("content");
        let text = flatten_rich_content(content);
        if !text.is_empty() {
            return text;
        }
    }

    let payload = event.raw.get("payload");
    if let Some(message) = payload
        .and_then(|payload| payload.get("message"))
        .and_then(Value::as_str)
    {
        return message.to_string();
    }
    if let Some(text) = payload
        .and_then(|payload| payload.get("text"))
        .and_then(Value::as_str)
    {
        return text.to_string();
    }

    let text = flatten_rich_content(payload.and_then(|payload| payload.get("content")));
    if text.is_empty() {
        event.text_summary.clone()
    } else {
        text
    }
}

fn canonical_item_text(item: &Value) -> String {
    match item["type"].as_str() {
        Some("CommandExecution") => item["command"]
            .as_array()
            .map(|parts| {
                parts
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .or_else(|| item["command"].as_str().map(str::to_string))
            .unwrap_or_default(),
        Some("McpToolCall") => {
            let server = item.get("server").and_then(Value::as_str).unwrap_or("");
            let tool = item.get("tool").and_then(Value::as_str).unwrap_or("");
            match (server.is_empty(), tool.is_empty()) {
                (false, false) => format!("MCP {server}.{tool}"),
                (false, true) => format!("MCP {server}"),
                (true, false) => format!("MCP {tool}"),
                (true, true) => "MCP 工具调用".into(),
            }
        }
        Some("FileChange") => "文件修改".into(),
        Some("WebSearch") => {
            let query = item
                .get("query")
                .or_else(|| item.get("action").and_then(|a| a.get("query")))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|q| !q.is_empty());
            match query {
                Some(q) => format!("网页搜索：{q}"),
                None => "网页搜索".into(),
            }
        }
        Some("SubAgentActivity") => {
            let agent = item
                .get("agent_path")
                .or_else(|| item.get("agentPath"))
                .and_then(Value::as_str)
                .map(short_agent_name)
                .filter(|v| !v.is_empty())
                .unwrap_or("子智能体");
            let kind = item
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            let activity = match kind {
                "started" => "已启动".to_string(),
                "interacted" => "有新活动".to_string(),
                "interrupted" => "已中断".to_string(),
                other => format!("活动：{other}"),
            };
            format!("{agent} {activity}")
        }
        Some("Plan") => {
            let text = item
                .get("text")
                .and_then(Value::as_str)
                .map(str::to_string)
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| flatten_rich_content(item.get("content")));
            if text.trim().is_empty() {
                "计划".into()
            } else {
                text
            }
        }
        Some("ImageView") => {
            let path = item
                .get("path")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|p| !p.is_empty());
            match path {
                Some(p) => format!("查看图片：{p}"),
                None => "查看图片".into(),
            }
        }
        Some("ContextCompaction") => "上下文压缩".into(),
        Some("CollabAgentToolCall") => {
            let tool = item
                .get("tool")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|t| !t.is_empty());
            match tool {
                Some(t) => format!("协作代理：{t}"),
                None => "协作代理工具".into(),
            }
        }
        Some("DynamicToolCall") => {
            let ns = item.get("namespace").and_then(Value::as_str).unwrap_or("");
            let tool = item.get("tool").and_then(Value::as_str).unwrap_or("");
            match (ns.is_empty(), tool.is_empty()) {
                (false, false) => format!("工具 {ns}.{tool}"),
                (true, false) => format!("工具 {tool}"),
                (false, true) => format!("工具 {ns}"),
                (true, true) => "动态工具调用".into(),
            }
        }
        Some("ImageGeneration") => {
            let prompt = item
                .get("revised_prompt")
                .or_else(|| item.get("revisedPrompt"))
                .or_else(|| item.get("prompt"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|p| !p.is_empty());
            match prompt {
                Some(p) => format!("生成图片：{p}"),
                None => "生成图片".into(),
            }
        }
        Some("Sleep") => {
            let ms = item
                .get("duration_ms")
                .or_else(|| item.get("durationMs"))
                .and_then(Value::as_u64);
            match ms {
                Some(ms) if ms >= 1000 => format!("等待 {:.1}s", ms as f64 / 1000.0),
                Some(ms) => format!("等待 {ms}ms"),
                None => "等待".into(),
            }
        }
        Some("Extension") => {
            let kind = item.get("kind").and_then(Value::as_str).unwrap_or("");
            let query = item
                .get("query")
                .or_else(|| item.get("action").and_then(|a| a.get("query")))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|q| !q.is_empty());
            if kind == "web.search" {
                match query {
                    Some(q) => format!("网页搜索：{q}"),
                    None => "网页搜索".into(),
                }
            } else if !kind.is_empty() {
                match query {
                    Some(q) => format!("{kind}：{q}"),
                    None => kind.to_string(),
                }
            } else {
                flatten_rich_content(item.get("content"))
            }
        }
        _ => flatten_rich_content(item.get("content")),
    }
}

fn flatten_rich_content(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(flatten_rich_content_item)
            .collect::<Vec<_>>()
            .join("\n\n"),
        _ => String::new(),
    }
}

fn flatten_rich_content_item(item: &Value) -> Option<String> {
    if let Some(text) = item.as_str() {
        return Some(text.to_string());
    }
    if let Some(text) = item.get("text").and_then(Value::as_str) {
        return Some(text.to_string());
    }
    if let Some(text) = item.get("content").and_then(Value::as_str) {
        return Some(text.to_string());
    }
    let nested = flatten_rich_content(item.get("content"));
    if nested.is_empty() {
        None
    } else {
        Some(nested)
    }
}

pub fn preview_session_head(
    provider: Option<String>,
    rollout_path: String,
    limit: usize,
) -> AppResult<Vec<PreviewEvent>> {
    preview_range_by_provider(provider, &rollout_path, 0, limit)
}

pub fn preview_session_range(
    provider: Option<String>,
    rollout_path: String,
    offset: usize,
    limit: usize,
) -> AppResult<Vec<PreviewEvent>> {
    let _measurement = crate::operation_metrics::Measurement::for_session(
        "session_preview",
        provider.as_deref().unwrap_or("codex"),
        &rollout_path,
    );
    let result = preview_range_by_provider(provider, &rollout_path, offset, limit);
    if let Ok(events) = &result {
        _measurement.response(events);
    }
    result
}

/// Versioned preview for mutations. Keep the existing range API for read-only callers.
pub fn preview_session_page(
    provider: String,
    rollout_path: String,
    offset: usize,
    limit: usize,
    expected_revision: Option<String>,
) -> AppResult<crate::models::PreviewPage> {
    if provider == "codex" {
        return crate::edit::codex_preview_page(
            &rollout_path,
            offset,
            limit,
            expected_revision.as_deref(),
        );
    }
    if provider == "opencode" {
        return crate::opencode_edit::preview_page(
            &rollout_path,
            offset,
            limit,
            expected_revision.as_deref(),
        );
    }
    if provider != "claude" {
        let events = preview_session_range(Some(provider), rollout_path, offset, limit)?;
        return Ok(crate::models::PreviewPage {
            events,
            capability: None,
        });
    }
    let path = PathBuf::from(crate::paths::strip_verbatim(&rollout_path));
    let (loaded, capability) =
        crate::edit::preview_capability(&provider, &path, expected_revision.as_deref())?;
    // Classify the exact immutable bytes already validated for this revision.
    // Reopening the range reparses its entire prefix and requires another full
    // hash to reconcile two observations of a live file.
    let events = crate::claude_sessions::preview_page_from_parsed(&loaded.parsed, offset, limit);
    Ok(crate::models::PreviewPage {
        events,
        capability: Some(capability),
    })
}

fn preview_range_by_provider(
    provider: Option<String>,
    path: &str,
    offset: usize,
    limit: usize,
) -> AppResult<Vec<PreviewEvent>> {
    match provider.as_deref().unwrap_or("codex") {
        "codex" => preview_range_impl(path, offset, limit),
        "claude" => crate::claude_sessions::preview_range(path, offset, limit),
        "opencode" => crate::opencode_sessions::preview_range(path, offset, limit),
        "cursor" => crate::cursor_sessions::preview_range(path, offset, limit),
        "antigravity" => crate::antigravity_sessions::preview_range(path, offset, limit),
        other => Err(crate::error::AppError::Other(format!(
            "不支持的 provider: {other}"
        ))),
    }
}

fn preview_range_impl(path: &str, offset: usize, limit: usize) -> AppResult<Vec<PreviewEvent>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    if crate::logical_history::is_paginated(Path::new(path))? {
        let history = crate::logical_history::read(Path::new(path), None)?;
        return Ok(history.raw_events_range(offset, limit).collect());
    }
    let reader = crate::rollout_io::reader(Path::new(path))?;
    let mut out = Vec::with_capacity(preview_capacity_hint(limit));
    let mut event_index = 0usize;
    let mut canonical = false;
    for (i, line) in reader.lines().enumerate() {
        let line = line?;
        crate::operation_metrics::record(|c| {
            c.read_bytes += line.len() as u64;
            c.parsed_lines += 1;
        });
        if line.trim().is_empty() {
            continue;
        }
        // 预览允许跳过损坏行，完整修复功能会负责诊断这类文件。
        if let Ok(raw) = serde_json::from_str::<Value>(&line) {
            if raw["type"] == "session_meta" {
                canonical = raw["payload"]["history_mode"] == "paginated";
            }
            if event_index < offset {
                event_index += 1;
                continue;
            }
            out.push(classify_history(i, raw, canonical));
            event_index += 1;
            if out.len() >= limit {
                break;
            }
        }
    }
    Ok(out)
}

fn preview_capacity_hint(limit: usize) -> usize {
    limit.min(PREVIEW_CAPACITY_HINT_MAX)
}

/// 时间线消息预览的最大字符数：悬浮卡片/列表只需要开头片段。
const TIMELINE_MESSAGE_PREVIEW_CHARS: usize = 400;

/// 扫描整个会话文件，以真实用户提问作为时间线刻度，并附带 Agent 回复摘要。
/// 优先使用最终答复；如果一轮在最终答复前被用户引导或中断，则使用最后一条过程
/// 消息证明该轮已经得到响应。出现下一条真实提问时，如果上一轮完全没有 Agent
/// 活动，才从对话时间线隐藏上一条提问；会话末尾的待处理提问仍然保留。
/// 不携带 raw，负载远小于全量 preview_session_range。
pub fn preview_session_user_prompts(
    provider: Option<String>,
    rollout_path: String,
) -> AppResult<UserPromptList> {
    match provider.as_deref().unwrap_or("codex") {
        "codex" => {
            if crate::logical_history::is_paginated(Path::new(&rollout_path))? {
                let history = crate::logical_history::read(Path::new(&rollout_path), None)?;
                Ok(user_prompts_from_events(
                    history.raw_events(),
                    codex_event_is_agent_activity,
                ))
            } else {
                user_prompts_impl(
                    &rollout_path,
                    |index, raw| Some(classify(index, raw)),
                    codex_event_is_agent_activity,
                )
            }
        }
        "claude" => user_prompts_impl(
            &rollout_path,
            crate::claude_sessions::classify_preview,
            claude_event_is_agent_activity,
        ),
        "opencode" => crate::opencode_sessions::preview_user_prompts(&rollout_path),
        "cursor" => crate::cursor_sessions::preview_user_prompts(&rollout_path),
        "antigravity" => crate::antigravity_sessions::preview_user_prompts(&rollout_path),
        other => Err(crate::error::AppError::Other(format!(
            "不支持的 provider: {other}"
        ))),
    }
}

fn codex_event_is_agent_activity(event: &PreviewEvent) -> bool {
    event.kind == "turn_error"
        || (raw_type(event) == "event_msg" && payload_type(event) == "agent_message")
        || (event.role == "assistant"
            && preview_event_is_conversation(event)
            && !preview_event_text(event).trim().is_empty())
}

fn claude_event_is_agent_activity(event: &PreviewEvent) -> bool {
    matches!(
        event.raw.get("type").and_then(Value::as_str),
        Some("user" | "assistant")
    ) && event
        .raw
        .get("message")
        .and_then(|message| message.get("role"))
        .and_then(Value::as_str)
        == Some("assistant")
}

fn user_prompts_impl(
    path: &str,
    classify_line: impl Fn(usize, Value) -> Option<PreviewEvent>,
    event_is_agent_activity: impl Fn(&PreviewEvent) -> bool,
) -> AppResult<UserPromptList> {
    let reader = crate::rollout_io::reader(Path::new(path))?;
    let mut events = Vec::new();
    let mut canonical = false;
    for (i, line) in reader.lines().enumerate() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let Ok(raw) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if raw["type"] == "session_meta" {
            canonical = raw["payload"]["history_mode"] == "paginated";
        }
        let Some(mut event) = classify_line(i, raw) else {
            continue;
        };
        if canonical && raw_type(&event) == "response_item" && payload_type(&event) == "message" {
            event.role = "context".into();
        }
        events.push(event);
    }
    Ok(user_prompts_from_events(events, event_is_agent_activity))
}

pub(crate) fn user_prompts_from_events(
    events: Vec<PreviewEvent>,
    event_is_agent_activity: impl Fn(&PreviewEvent) -> bool,
) -> UserPromptList {
    let total_events = events.len();
    let key = |event: &PreviewEvent| -> Option<(String, String)> {
        (payload_type(event) == "item_completed").then(|| {
            Some((
                event.raw["payload"]["turn_id"].as_str()?.into(),
                event.raw["payload"]["item"]["id"].as_str()?.into(),
            ))
        })?
    };
    let latest: HashMap<_, _> = events
        .iter()
        .enumerate()
        .filter_map(|(i, event)| key(event).map(|key| (key, i)))
        .collect();
    let mut shown = std::collections::HashSet::new();
    let mut prompts = Vec::new();
    let mut current_has_agent_activity = false;
    let mut current_has_explicit_assistant_phase = false;
    let mut current_has_final_answer = false;
    for (offset, source) in events.iter().enumerate() {
        let mut event = source.clone();
        if let Some(key) = key(source) {
            if !shown.insert(key.clone()) {
                continue;
            }
            event = events[latest[&key]].clone();
            event.index = source.index;
            event.timestamp = source.timestamp.clone();
        }
        let is_conversation = preview_event_is_conversation(&event);
        if is_conversation && event.role == "user" {
            discard_inactive_current_prompt(&mut prompts, current_has_agent_activity);
            let text = clip_timeline_preview(&timeline_user_text(&preview_event_text(&event)));
            prompts.push(UserPromptBrief {
                index: event.index,
                offset,
                timestamp: event.timestamp.clone(),
                text,
                response: None,
            });
            current_has_agent_activity = false;
            current_has_explicit_assistant_phase = false;
            current_has_final_answer = false;
            continue;
        }

        if !prompts.is_empty() && event_is_agent_activity(&event) {
            current_has_agent_activity = true;
        }
        if !is_conversation {
            continue;
        }

        let event_text = preview_event_text(&event);
        let text = clip_timeline_preview(&event_text);
        match event.role.as_str() {
            "assistant" if !text.is_empty() => {
                let phase = assistant_message_phase(&event);
                if phase.is_some() && !current_has_explicit_assistant_phase {
                    current_has_explicit_assistant_phase = true;
                    // 一旦发现 Codex phase，就不能再把之前的无 phase 消息当作回复摘要。
                    if let Some(prompt) = prompts.last_mut() {
                        prompt.response = None;
                    }
                }
                if let Some(prompt) = prompts.last_mut() {
                    let should_use_response = match phase {
                        // 最终答复始终覆盖之前作为兜底的过程消息。
                        Some("final_answer") => {
                            current_has_final_answer = true;
                            true
                        }
                        // 最终答复出现前持续更新，以本轮最后一条过程消息作为兜底。
                        Some(_) => !current_has_final_answer,
                        // 旧版 Codex 与 Claude 没有 phase，继续保留每轮最后一条。
                        None => !current_has_explicit_assistant_phase,
                    };
                    if should_use_response {
                        prompt.response = Some(TimelineMessageBrief {
                            index: event.index,
                            offset,
                            timestamp: event.timestamp.clone(),
                            text,
                        });
                    }
                }
            }
            _ => {}
        }
    }
    UserPromptList {
        prompts,
        total_events,
    }
}

fn discard_inactive_current_prompt(
    prompts: &mut Vec<UserPromptBrief>,
    current_has_agent_activity: bool,
) {
    if !current_has_agent_activity {
        prompts.pop();
    }
}

/// 保留换行的截断：与 trim() 的单行摘要不同，悬浮卡片需要多行预览。
fn clip_timeline_preview(text: &str) -> String {
    let trimmed = text.trim();
    if trimmed.chars().count() <= TIMELINE_MESSAGE_PREVIEW_CHARS {
        return trimmed.to_string();
    }
    let mut out: String = trimmed
        .chars()
        .take(TIMELINE_MESSAGE_PREVIEW_CHARS)
        .collect();
    out.push('…');
    out
}

/// Codex 带附件的用户消息会把文件清单和真实请求包装在同一段文本中。
/// 时间线只展示 `My request for Codex:` 标题后的正文，避免附件元数据占满卡片。
fn timeline_user_text(text: &str) -> String {
    let mut lines = text.lines();
    while let Some(line) = lines.next() {
        let heading = line.trim().trim_start_matches('#').trim();
        if heading.eq_ignore_ascii_case("My request for Codex:") {
            return lines
                .filter(|line| {
                    let trimmed = line.trim_start();
                    !trimmed.starts_with("<image") && !trimmed.starts_with("</image")
                })
                .collect::<Vec<_>>()
                .join("\n")
                .trim()
                .to_string();
        }
    }
    text.to_string()
}

pub fn read_rollout_token_total(path: &Path) -> AppResult<i64> {
    read_rollout_token_total_impl(path, None)
}

pub(crate) fn read_rollout_token_total_cancellable(
    path: &Path,
    cancel: &AtomicBool,
) -> AppResult<i64> {
    read_rollout_token_total_impl(path, Some(cancel))
}

fn read_rollout_token_total_impl(path: &Path, cancel: Option<&AtomicBool>) -> AppResult<i64> {
    const REVERSE_SCAN_CHUNK_BYTES: usize = 64 * 1024;

    ensure_not_cancelled(cancel)?;
    let physical = crate::rollout_io::resolve(path)?;
    let path = physical.as_path();
    let metadata = path.metadata()?;
    let file_len = metadata.len();
    let modified = metadata.modified().ok();
    if let Ok(cache) = token_total_cache().lock() {
        if let Some(entry) = cache.get(path) {
            if entry.file_len == file_len && entry.modified == modified {
                return Ok(entry.total);
            }
        }
    }

    if crate::rollout_io::is_compressed(path) {
        let mut total = 0;
        for line in crate::rollout_io::reader(path)?.lines() {
            ensure_not_cancelled(cancel)?;
            if let Ok(raw) = serde_json::from_str::<Value>(&line?) {
                if let Some(value) = token_total_from_value(&raw) {
                    total = value;
                }
            }
        }
        cache_rollout_token_total(path, file_len, modified, total);
        return Ok(total);
    }
    let mut file = File::open(path)?;
    let mut scan_end = file_len;
    let mut line_end = scan_end;
    let mut chunk = vec![0u8; REVERSE_SCAN_CHUNK_BYTES];

    while scan_end > 0 {
        ensure_not_cancelled(cancel)?;
        let chunk_start = scan_end.saturating_sub(REVERSE_SCAN_CHUNK_BYTES as u64);
        let chunk_len = usize::try_from(scan_end - chunk_start).map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::InvalidData, "rollout 扫描窗口过大")
        })?;
        file.seek(SeekFrom::Start(chunk_start))?;
        file.read_exact(&mut chunk[..chunk_len])?;

        for offset in (0..chunk_len).rev() {
            if chunk[offset] != b'\n' {
                continue;
            }
            ensure_not_cancelled(cancel)?;
            let separator = chunk_start + offset as u64;
            if let Some(total) = read_token_total_from_range(&mut file, separator + 1, line_end)? {
                cache_rollout_token_total(path, file_len, modified, total);
                return Ok(total);
            }
            line_end = separator;
        }
        scan_end = chunk_start;
    }

    let total = read_token_total_from_range(&mut file, 0, line_end)?.unwrap_or(0);
    cache_rollout_token_total(path, file_len, modified, total);
    Ok(total)
}

fn cache_rollout_token_total(path: &Path, file_len: u64, modified: Option<SystemTime>, total: i64) {
    if let Ok(mut cache) = token_total_cache().lock() {
        cache.insert(
            path.to_path_buf(),
            TokenTotalCacheEntry {
                file_len,
                modified,
                total,
            },
        );
    }
}

fn read_token_total_from_range(file: &mut File, start: u64, end: u64) -> AppResult<Option<i64>> {
    if end <= start {
        return Ok(None);
    }
    let line_len = usize::try_from(end - start).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "rollout 单行长度超出平台限制",
        )
    })?;
    let mut bytes = vec![0u8; line_len];
    file.seek(SeekFrom::Start(start))?;
    file.read_exact(&mut bytes)?;
    let line = std::str::from_utf8(&bytes).map_err(|error| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("rollout 行不是有效 UTF-8: {error}"),
        )
    })?;
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let Ok(raw) = serde_json::from_str::<Value>(trimmed) else {
        return Ok(None);
    };
    Ok(token_total_from_value(&raw))
}

pub fn token_total_from_value(raw: &Value) -> Option<i64> {
    let outer = raw.get("type").and_then(Value::as_str)?;
    let payload = raw.get("payload")?;
    if outer == "token_usage_record" {
        return nonnegative_i64(
            payload
                .get("thread_token_usage")
                .and_then(|usage| usage.get("total_tokens")),
        )
        .or_else(|| {
            nonnegative_i64(
                payload
                    .get("turn_token_usage")
                    .and_then(|usage| usage.get("total_tokens")),
            )
        })
        .or_else(|| {
            nonnegative_i64(
                payload
                    .get("usage")
                    .and_then(|usage| usage.get("total_tokens")),
            )
        })
        .or_else(|| nonnegative_i64(payload.get("total_tokens")))
        .or_else(|| nonnegative_i64(raw.get("total_tokens")));
    }
    if outer != "event_msg" {
        return None;
    }
    if payload.get("type").and_then(Value::as_str) != Some("token_count") {
        return None;
    }

    nonnegative_i64(
        payload
            .get("info")
            .and_then(|info| info.get("total_token_usage"))
            .and_then(|usage| usage.get("total_tokens")),
    )
    .or_else(|| {
        nonnegative_i64(
            payload
                .get("info")
                .and_then(|info| info.get("total_tokens")),
        )
    })
    .or_else(|| nonnegative_i64(payload.get("total_tokens")))
    .or_else(|| nonnegative_i64(raw.get("total_tokens")))
}

fn nonnegative_i64(value: Option<&Value>) -> Option<i64> {
    let value = value?;
    if let Some(n) = value.as_i64() {
        return (n >= 0).then_some(n);
    }
    if let Some(n) = value.as_u64() {
        return i64::try_from(n).ok();
    }
    None
}

pub fn preview_session_meta(
    provider: Option<String>,
    rollout_path: String,
) -> AppResult<SessionMetaBrief> {
    match provider.as_deref().unwrap_or("codex") {
        "claude" => return crate::claude_sessions::preview_meta(&rollout_path),
        "opencode" => return crate::opencode_sessions::preview_meta(&rollout_path),
        "cursor" => return crate::cursor_sessions::preview_meta(&rollout_path),
        "antigravity" => return crate::antigravity_sessions::preview_meta(&rollout_path),
        "codex" => {}
        other => {
            return Err(crate::error::AppError::Other(format!(
                "不支持的 provider: {other}"
            )))
        }
    }
    let mut reader = crate::rollout_io::reader(Path::new(&rollout_path))?;
    let mut first = String::new();
    reader.read_line(&mut first)?;
    let raw: Value = serde_json::from_str(first.trim())?;
    let payload = raw.get("payload");
    let brief = SessionMetaBrief {
        id: payload
            .and_then(|p| p.get("id"))
            .and_then(|v| v.as_str())
            .map(String::from),
        timestamp: payload
            .and_then(|p| p.get("timestamp"))
            .and_then(|v| v.as_str())
            .map(String::from),
        cwd: payload
            .and_then(|p| p.get("cwd"))
            .and_then(|v| v.as_str())
            .map(String::from),
        originator: payload
            .and_then(|p| p.get("originator"))
            .and_then(|v| v.as_str())
            .map(String::from),
        cli_version: payload
            .and_then(|p| p.get("cli_version"))
            .and_then(|v| v.as_str())
            .map(String::from),
        source: payload
            .and_then(|p| p.get("source"))
            .and_then(|v| v.as_str())
            .map(String::from),
        model_provider: payload
            .and_then(|p| p.get("model_provider"))
            .and_then(|v| v.as_str())
            .map(String::from),
    };
    Ok(brief)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::Write;

    #[test]
    fn canonical_tool_has_actionable_role_and_summary() {
        let event = classify_preview(
            5,
            serde_json::json!({"type":"event_msg","payload":{"type":"item_completed","item":{"type":"CommandExecution","id":"tool","command":["echo","fixture"]}}}),
        );
        assert_eq!(event.role, "tool_call");
        assert_eq!(event.text_summary, "echo fixture");
        assert_eq!(preview_event_text(&event), "echo fixture");
    }

    #[test]
    fn paginated_timeline_uses_latest_snapshot_at_original_offset() {
        let raw = |kind: &str, id: &str, text: &str| serde_json::json!({"type":"event_msg","payload":{"type":"item_completed","turn_id":"turn","item":{"type":kind,"id":id,"phase":"final_answer","content":[{"type":"Text","text":text}]}}});
        let events = vec![
            raw("UserMessage", "u", "old"),
            raw("AgentMessage", "a", "answer"),
            raw("UserMessage", "u", "latest"),
        ]
        .into_iter()
        .enumerate()
        .map(|(i, v)| classify_preview(i, v))
        .collect();
        let prompts = user_prompts_from_events(events, |_| true);
        assert_eq!(prompts.prompts.len(), 1);
        assert_eq!(prompts.prompts[0].text, "latest");
        assert_eq!(prompts.prompts[0].index, 0);
        assert_eq!(prompts.prompts[0].offset, 0);
        assert_eq!(prompts.total_events, 3);
    }

    #[test]
    fn claude_versioned_pages_reuse_parses_and_preserve_line_indexes() -> AppResult<()> {
        let path = temp_file("claude-cached-pages");
        fs::write(&path, "\n{broken}\n{\"type\":\"user\",\"uuid\":\"u1\",\"message\":{\"role\":\"user\",\"content\":\"one\"}}\n{\"type\":\"assistant\",\"uuid\":\"a1\",\"message\":{\"role\":\"assistant\",\"content\":\"two\"}}\n")?;
        let locator = path.to_string_lossy().into_owned();
        let reference = crate::claude_sessions::preview_range(&locator, 0, usize::MAX)?;
        let first = preview_session_page("claude".into(), locator.clone(), 0, 1, None)?;
        let (second, work) = crate::operation_metrics::measured(|| {
            preview_session_page(
                "claude".into(),
                locator.clone(),
                1,
                1,
                Some(first.capability.as_ref().unwrap().revision.clone()),
            )
        });
        let second = second?;
        assert_eq!(
            serde_json::to_value(&first.events[0])?,
            serde_json::to_value(&reference[0])?
        );
        assert_eq!(
            serde_json::to_value(&second.events[0])?,
            serde_json::to_value(&reference[1])?
        );
        assert_eq!(second.events[0].index, 3);
        assert_eq!(
            work.parsed_lines, 0,
            "later Claude pages must not reparse the prefix"
        );
        assert_eq!(
            work.read_bytes,
            fs::metadata(&path)?.len(),
            "one byte validation per page"
        );
        assert!(preview_session_page("claude".into(), locator, 0, 0, None)?
            .events
            .is_empty());
        fs::remove_file(path)?;
        Ok(())
    }

    #[test]
    fn claude_versioned_pages_count_only_preview_events_like_the_timeline() -> AppResult<()> {
        let path = temp_file("claude-page-offsets");
        fs::write(
            &path,
            r#"{"type":"session-owner"}
{"type":"user","uuid":"u1","message":{"role":"user","content":"first"}}
{"type":"api-request-blob"}
{"type":"assistant","uuid":"a1","message":{"role":"assistant","content":"answer"}}
{"type":"file-history-snapshot"}
{"type":"user","uuid":"u2","message":{"role":"user","content":"last"}}
{"type":"tools-used"}
"#,
        )?;
        let locator = path.to_string_lossy().into_owned();
        let timeline = preview_session_user_prompts(Some("claude".into()), locator.clone())?;
        let first = preview_session_page("claude".into(), locator.clone(), 0, 2, None)?;
        let second = preview_session_page(
            "claude".into(),
            locator.clone(),
            first.events.len(),
            2,
            first.capability.map(|c| c.revision),
        )?;
        let reference = crate::claude_sessions::preview_range(&locator, 0, usize::MAX)?;
        fs::remove_file(path)?;

        assert_eq!(first.events.len(), 2, "a short page signals end of session");
        assert_eq!(second.events.len(), 1);
        let events = [first.events, second.events].concat();
        assert_eq!(
            serde_json::to_value(&events)?,
            serde_json::to_value(reference)?
        );
        assert_eq!(timeline.total_events, events.len());
        assert_eq!(timeline.prompts.len(), 2);
        assert_eq!(events[timeline.prompts[1].offset].index, 5);
        Ok(())
    }

    #[test]
    #[ignore = "synthetic long Claude preview benchmark; requires CC_PREVIEW_PERF_REPORT"]
    fn claude_long_preview_measurement() -> AppResult<()> {
        let path = temp_file("claude-long-preview");
        let mut file = File::create(&path)?;
        for index in 0..35_801 {
            let role = if index % 2 == 0 { "user" } else { "assistant" };
            writeln!(
                file,
                "{}",
                serde_json::json!({"type":role,"uuid":format!("synthetic-{index}"),"sessionId":"synthetic","message":{"role":role,"content":format!("message {index} {}", "synthetic ".repeat(100))}})
            )?;
        }
        drop(file);
        let locator = path.to_string_lossy().into_owned();
        let mut revision = None;
        let mut measurements = Vec::new();
        for (name, offset, limit) in [
            ("first_page", 0, 200),
            ("middle_page", 18_000, 200),
            ("last_page", 35_600, 201),
            ("full_history", 0, usize::MAX),
        ] {
            let start = std::time::Instant::now();
            let (page, work) = crate::operation_metrics::measured(|| {
                preview_session_page(
                    "claude".into(),
                    locator.clone(),
                    offset,
                    limit,
                    revision.clone(),
                )
            });
            let page = page?;
            revision = page.capability.map(|c| c.revision);
            measurements.push(serde_json::json!({"scenario":name,"elapsed_us":start.elapsed().as_micros(),"events":page.events.len(),"counters":work}));
        }
        let report = serde_json::json!({"records":35_801,"file_bytes":fs::metadata(&path)?.len(),"measurements":measurements,"scope":"synthetic Claude versioned preview; no private conversations"});
        fs::write(
            std::env::var("CC_PREVIEW_PERF_REPORT").unwrap(),
            serde_json::to_vec_pretty(&report)?,
        )?;
        fs::remove_file(path)?;
        Ok(())
    }

    #[test]
    fn live_append_keeps_versioned_paging_but_rewrite_conflicts() -> AppResult<()> {
        for provider in ["codex", "claude"] {
            let path = temp_file(&format!("live-append-{provider}"));
            let lines = if provider == "codex" {
                vec![
                    serde_json::json!({"type":"session_meta","payload":{"id":"live","cwd":"/w"}}),
                    serde_json::json!({"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"one"}]}}),
                    serde_json::json!({"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"two"}]}}),
                ]
            } else {
                vec![
                    serde_json::json!({"type":"user","sessionId":"live","uuid":"u1","message":{"role":"user","content":"one"}}),
                    serde_json::json!({"type":"assistant","sessionId":"live","uuid":"a1","message":{"role":"assistant","content":"two"}}),
                ]
            };
            let mut file = File::create(&path)?;
            for line in &lines {
                writeln!(file, "{line}")?;
            }
            drop(file);
            let first =
                preview_session_page(provider.into(), path.to_string_lossy().into(), 0, 1, None)?;
            let revision = first.capability.unwrap().revision;
            // A running native session appends complete records between pages.
            let appended = if provider == "codex" {
                serde_json::json!({"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"three"}]}})
            } else {
                serde_json::json!({"type":"user","sessionId":"live","uuid":"u2","message":{"role":"user","content":"three"}})
            };
            fs::OpenOptions::new()
                .append(true)
                .open(&path)?
                .write_all(format!("{appended}\n").as_bytes())?;
            let next = preview_session_page(
                provider.into(),
                path.to_string_lossy().into(),
                1,
                50,
                Some(revision.clone()),
            )?;
            assert!(!next.events.is_empty());
            let latest = next.capability.unwrap().revision;
            assert_ne!(latest, revision);
            assert!(crate::edit::plan_delete(
                provider,
                path.to_str().unwrap(),
                &[1],
                Some(&revision)
            )
            .unwrap_err()
            .to_string()
            .contains("EDIT_CONFLICT"));
            // Rewriting already displayed records still invalidates the preview.
            let text = fs::read_to_string(&path)?.replacen("one", "ONE", 1);
            fs::write(&path, text)?;
            for stale in [revision, latest] {
                assert!(preview_session_page(
                    provider.into(),
                    path.to_string_lossy().into(),
                    1,
                    50,
                    Some(stale)
                )
                .is_err());
            }
            fs::remove_file(path)?;
        }
        Ok(())
    }

    #[test]
    fn paginated_preview_uses_canonical_messages_and_keeps_failed_turns() -> AppResult<()> {
        let path = temp_file("canonical-preview");
        let mut file = File::create(&path)?;
        for raw in [
            serde_json::json!({"type":"session_meta","payload":{"id":"test","history_mode":"paginated"}}),
            serde_json::json!({"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"context duplicate"}]}}),
            serde_json::json!({"type":"event_msg","payload":{"type":"item_completed","turn_id":"a","item":{"type":"UserMessage","id":"u1","content":[{"type":"text","text":"question"}]}}}),
            serde_json::json!({"type":"event_msg","payload":{"type":"item_completed","turn_id":"a","item":{"type":"AgentMessage","id":"a1","phase":"commentary","content":[{"type":"Text","text":"working"}]}}}),
            serde_json::json!({"type":"event_msg","payload":{"type":"item_completed","turn_id":"a","item":{"type":"AgentMessage","id":"a2","phase":"final_answer","content":[{"type":"Text","text":"answer"}]}}}),
            serde_json::json!({"type":"event_msg","payload":{"type":"item_completed","turn_id":"b","item":{"type":"UserMessage","id":"u2","content":[{"type":"text","text":"continue"}]}}}),
            serde_json::json!({"type":"event_msg","payload":{"type":"task_complete","turn_id":"b","error":{"message":"429 Too Many Requests"}}}),
            serde_json::json!({"type":"event_msg","payload":{"type":"item_completed","turn_id":"c","item":{"type":"UserMessage","id":"u3","content":[{"type":"text","text":"continue"}]}}}),
        ] {
            writeln!(file, "{raw}")?;
        }
        drop(file);
        let page = preview_session_page("codex".into(), path.to_string_lossy().into(), 0, 3, None)?;
        let capability = page.capability.unwrap();
        assert_eq!(capability.format, "paginated");
        assert!(!capability.blocked_reasons.is_empty());
        assert!(!preview_event_is_conversation(&page.events[1]));
        assert_eq!(preview_event_text(&page.events[2]), "question");
        let next = preview_session_page(
            "codex".into(),
            path.to_string_lossy().into(),
            3,
            50,
            Some(capability.revision.clone()),
        )?;
        assert_eq!(
            assistant_message_phase(&next.events[1]),
            Some("final_answer")
        );
        assert_eq!(next.events[3].kind, "turn_error");
        let prompts =
            preview_session_user_prompts(Some("codex".into()), path.to_string_lossy().into())?;
        assert_eq!(prompts.prompts.len(), 3, "失败回合的重复提问也必须保留");
        assert_eq!(prompts.prompts[0].response.as_ref().unwrap().text, "answer");
        let rewritten = fs::read_to_string(&path)?.replacen("question", "QUESTION", 1);
        fs::write(&path, rewritten)?;
        assert!(preview_session_page(
            "codex".into(),
            path.to_string_lossy().into(),
            3,
            50,
            Some(capability.revision)
        )
        .is_err());
        fs::remove_file(path)?;
        Ok(())
    }

    fn temp_file(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "{name}-{}-{}.jsonl",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap()
        ))
    }

    #[test]
    fn reads_latest_nested_token_count() -> AppResult<()> {
        let file = temp_file("cc-session-manager-rollout-token-test");
        {
            let mut out = File::create(&file)?;
            for value in [
                serde_json::json!({
                    "type": "event_msg",
                    "payload": {
                        "type": "token_count",
                        "info": {
                            "total_token_usage": {
                                "total_tokens": 12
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
                                "total_tokens": 3456789
                            }
                        }
                    }
                }),
            ] {
                writeln!(out, "{}", serde_json::to_string(&value)?)?;
            }
        }

        let total = read_rollout_token_total(&file)?;
        fs::remove_file(file).ok();

        assert_eq!(total, 3_456_789);
        Ok(())
    }

    #[test]
    fn latest_token_count_does_not_require_parsing_earlier_rollout_bytes() -> AppResult<()> {
        let file = temp_file("cc-session-manager-rollout-token-tail-test");
        {
            let mut out = File::create(&file)?;
            out.write_all(&vec![0xff; 2 * 1024 * 1024])?;
            out.write_all(b"\n")?;
            writeln!(
                out,
                "{}",
                serde_json::json!({
                    "type": "event_msg",
                    "payload": {
                        "type": "token_count",
                        "info": {
                            "total_token_usage": {
                                "total_tokens": 7_654_321
                            }
                        }
                    }
                })
            )?;
        }

        let total = read_rollout_token_total(&file)?;
        fs::remove_file(file).ok();

        assert_eq!(total, 7_654_321);
        Ok(())
    }

    #[test]
    fn token_cache_is_invalidated_when_rollout_grows() -> AppResult<()> {
        let file = temp_file("cc-session-manager-rollout-token-cache-test");
        let token_line = |total| {
            serde_json::json!({
                "type": "event_msg",
                "payload": {
                    "type": "token_count",
                    "info": { "total_token_usage": { "total_tokens": total } }
                }
            })
        };
        {
            let mut out = File::create(&file)?;
            writeln!(out, "{}", token_line(123))?;
        }
        assert_eq!(read_rollout_token_total(&file)?, 123);

        {
            let mut out = fs::OpenOptions::new().append(true).open(&file)?;
            writeln!(out, "{}", token_line(456))?;
        }
        let total = read_rollout_token_total(&file)?;
        fs::remove_file(file).ok();

        assert_eq!(total, 456);
        Ok(())
    }

    #[test]
    fn token_preview_uses_nested_total_token_usage() {
        let raw = serde_json::json!({
            "type": "event_msg",
            "payload": {
                "type": "token_count",
                "info": {
                    "total_token_usage": {
                        "total_tokens": 42
                    }
                }
            }
        });

        let event = classify(0, raw);

        assert_eq!(event.text_summary, "tokens: 42");
    }

    #[test]
    fn classifies_subagent_activity_as_non_conversation_event() {
        let raw = serde_json::json!({
            "timestamp": "2026-07-10T00:00:00Z",
            "type": "event_msg",
            "payload": {
                "type": "sub_agent_activity",
                "event_id": "call-activity",
                "occurred_at_ms": 1_783_626_366_052_i64,
                "agent_thread_id": "019f486a-54b2-77a2-8576-ec5148028d3b",
                "agent_path": "/root/audit_backend",
                "kind": "started"
            }
        });

        let event = classify(0, raw);

        assert_eq!(event.role, "subagent");
        assert_eq!(event.kind, "sub_agent_activity");
        assert_eq!(event.text_summary, "audit_backend 已启动");
        assert!(!preview_event_is_conversation(&event));
    }

    #[test]
    fn classifies_subagent_message_without_exposing_encrypted_content() {
        let raw = serde_json::json!({
            "timestamp": "2026-07-10T00:00:00Z",
            "type": "response_item",
            "payload": {
                "type": "agent_message",
                "author": "/root/audit_backend",
                "recipient": "/root",
                "content": [
                    {
                        "type": "input_text",
                        "text": "Message Type: FINAL_ANSWER\nTask name: /root\nSender: /root/audit_backend\nPayload:\n"
                    },
                    {
                        "type": "encrypted_content",
                        "encrypted_content": "encrypted-secret"
                    }
                ]
            }
        });

        let event = classify(0, raw);

        assert_eq!(event.role, "subagent");
        assert_eq!(event.kind, "agent_message");
        assert_eq!(event.text_summary, "audit_backend 已完成");
        assert!(!event.text_summary.contains("encrypted-secret"));
        assert!(!preview_event_is_conversation(&event));
    }

    #[test]
    fn preserves_unknown_subagent_activity_kind_in_summary() {
        let raw = serde_json::json!({
            "type": "event_msg",
            "payload": {
                "type": "sub_agent_activity",
                "agent_path": "/root/audit_backend",
                "kind": "future_kind"
            }
        });

        let event = classify(0, raw);

        assert_eq!(event.text_summary, "audit_backend 活动：future_kind");
    }

    #[test]
    fn recommended_plugins_context_is_not_a_conversation_message() {
        let raw = serde_json::json!({
            "type": "response_item",
            "payload": {
                "type": "message",
                "role": "user",
                "content": [
                    {
                        "type": "input_text",
                        "text": "<recommended_plugins>\nInternal plugin catalog\n</recommended_plugins>"
                    },
                    {
                        "type": "input_text",
                        "text": "# AGENTS.md instructions\n<INSTRUCTIONS>internal</INSTRUCTIONS>"
                    }
                ]
            }
        });

        let event = classify(0, raw);

        assert!(!preview_event_is_conversation(&event));
    }

    #[test]
    fn user_prompts_collects_only_real_user_questions() -> AppResult<()> {
        let file = temp_file("cc-session-manager-rollout-user-prompts-test");
        {
            let mut out = File::create(&file)?;
            for value in [
                serde_json::json!({
                    "type": "session_meta",
                    "payload": {"id": "session-1"}
                }),
                // 内部上下文消息：不应计入提问
                serde_json::json!({
                    "type": "response_item",
                    "payload": {
                        "type": "message",
                        "role": "user",
                        "content": [{"type": "input_text", "text": "<environment_context>\nfoo\n</environment_context>"}]
                    }
                }),
                // 展示层事件消息：与「仅看对话消息」一致，不计入提问
                serde_json::json!({
                    "type": "event_msg",
                    "payload": {"type": "user_message", "message": "第一个问题"}
                }),
                serde_json::json!({
                    "type": "response_item",
                    "timestamp": "2026-07-21T10:00:00Z",
                    "payload": {
                        "type": "message",
                        "role": "user",
                        "content": [{
                            "type": "input_text",
                            "text": "# Files mentioned by the user:\n\n## My request for Codex:\n第一个问题\n<image name=[Image #1]>\n</image>"
                        }]
                    }
                }),
                serde_json::json!({
                    "type": "response_item",
                    "payload": {
                        "type": "message",
                        "role": "assistant",
                        "content": [{"type": "output_text", "text": "回答"}]
                    }
                }),
                serde_json::json!({
                    "type": "response_item",
                    "payload": {
                        "type": "message",
                        "role": "user",
                        "content": [{"type": "input_text", "text": "第二个问题"}]
                    }
                }),
            ] {
                writeln!(out, "{}", serde_json::to_string(&value)?)?;
            }
        }

        let list = preview_session_user_prompts(
            Some("codex".to_string()),
            file.to_string_lossy().into_owned(),
        )?;
        fs::remove_file(file).ok();

        assert_eq!(list.total_events, 6);
        assert_eq!(list.prompts.len(), 2);
        assert_eq!(list.prompts[0].text, "第一个问题");
        assert_eq!(list.prompts[0].index, 3);
        assert_eq!(list.prompts[0].offset, 3);
        assert_eq!(list.prompts[0].timestamp, "2026-07-21T10:00:00Z");
        let response = list.prompts[0]
            .response
            .as_ref()
            .expect("第一轮应包含 Agent 回复");
        assert_eq!(response.text, "回答");
        assert_eq!(response.index, 4);
        assert_eq!(response.offset, 4);
        assert_eq!(list.prompts[1].text, "第二个问题");
        assert_eq!(list.prompts[1].index, 5);
        assert_eq!(list.prompts[1].offset, 5);
        assert!(list.prompts[1].response.is_none());
        Ok(())
    }

    #[test]
    fn user_prompts_pair_claude_question_with_last_agent_reply() -> AppResult<()> {
        let file = temp_file("cc-session-manager-claude-timeline-test");
        {
            let mut out = File::create(&file)?;
            for value in [
                serde_json::json!({
                    "type": "user",
                    "timestamp": "2026-07-21T10:00:00Z",
                    "message": {
                        "role": "user",
                        "content": [{"type": "text", "text": "帮我检查这个问题"}]
                    }
                }),
                serde_json::json!({
                    "type": "assistant",
                    "timestamp": "2026-07-21T10:00:01Z",
                    "message": {
                        "role": "assistant",
                        "content": [{"type": "text", "text": "我先检查代码。"}]
                    }
                }),
                serde_json::json!({
                    "type": "assistant",
                    "timestamp": "2026-07-21T10:00:02Z",
                    "message": {
                        "role": "assistant",
                        "content": [{"type": "text", "text": "已经定位并修复。"}]
                    }
                }),
            ] {
                writeln!(out, "{}", serde_json::to_string(&value)?)?;
            }
        }

        let list = preview_session_user_prompts(
            Some("claude".to_string()),
            file.to_string_lossy().into_owned(),
        )?;
        fs::remove_file(file).ok();

        assert_eq!(list.total_events, 3);
        assert_eq!(list.prompts.len(), 1);
        assert_eq!(list.prompts[0].text, "帮我检查这个问题");
        let response = list.prompts[0]
            .response
            .as_ref()
            .expect("Claude 对话轮次应包含回复");
        assert_eq!(response.text, "已经定位并修复。");
        assert_eq!(response.index, 2);
        assert_eq!(response.offset, 2);
        Ok(())
    }

    #[test]
    fn user_prompts_uses_codex_final_answer_instead_of_commentary() -> AppResult<()> {
        let file = temp_file("cc-session-manager-codex-final-answer-timeline-test");
        {
            let mut out = File::create(&file)?;
            for value in [
                serde_json::json!({
                    "type": "response_item",
                    "payload": {
                        "type": "message",
                        "role": "user",
                        "content": [{"type": "input_text", "text": "帮我检查"}]
                    }
                }),
                serde_json::json!({
                    "type": "response_item",
                    "payload": {
                        "type": "message",
                        "role": "assistant",
                        "phase": "commentary",
                        "content": [{"type": "output_text", "text": "我先检查。"}]
                    }
                }),
                serde_json::json!({
                    "type": "response_item",
                    "payload": {
                        "type": "message",
                        "role": "assistant",
                        "phase": "final_answer",
                        "content": [{"type": "output_text", "text": "已经修复。"}]
                    }
                }),
            ] {
                writeln!(out, "{}", serde_json::to_string(&value)?)?;
            }
        }

        let list = preview_session_user_prompts(
            Some("codex".to_string()),
            file.to_string_lossy().into_owned(),
        )?;
        fs::remove_file(file).ok();

        assert_eq!(list.prompts.len(), 1);
        let response = list.prompts[0]
            .response
            .as_ref()
            .expect("final_answer 应作为时间线回复");
        assert_eq!(response.text, "已经修复。");
        assert_eq!(response.index, 2);
        Ok(())
    }

    #[test]
    fn user_prompts_uses_last_commentary_when_codex_turn_has_no_final_answer() -> AppResult<()> {
        let file = temp_file("cc-session-manager-codex-commentary-only-timeline-test");
        {
            let mut out = File::create(&file)?;
            for value in [
                serde_json::json!({
                    "type": "response_item",
                    "payload": {
                        "type": "message",
                        "role": "user",
                        "content": [{"type": "input_text", "text": "帮我检查"}]
                    }
                }),
                serde_json::json!({
                    "type": "response_item",
                    "payload": {
                        "type": "message",
                        "role": "assistant",
                        "phase": "commentary",
                        "content": [{"type": "output_text", "text": "正在检查。"}]
                    }
                }),
                serde_json::json!({
                    "type": "response_item",
                    "payload": {
                        "type": "message",
                        "role": "assistant",
                        "phase": "commentary",
                        "content": [{"type": "output_text", "text": "继续检查。"}]
                    }
                }),
                serde_json::json!({
                    "type": "response_item",
                    "payload": {
                        "type": "message",
                        "role": "user",
                        "content": [{"type": "input_text", "text": "补充一下要求"}]
                    }
                }),
            ] {
                writeln!(out, "{}", serde_json::to_string(&value)?)?;
            }
        }

        let list = preview_session_user_prompts(
            Some("codex".to_string()),
            file.to_string_lossy().into_owned(),
        )?;
        fs::remove_file(file).ok();

        assert_eq!(list.prompts.len(), 2);
        let response = list.prompts[0]
            .response
            .as_ref()
            .expect("有过程消息的轮次不应标记为无回复");
        assert_eq!(response.text, "继续检查。");
        assert_eq!(response.index, 2);
        assert_eq!(list.prompts[1].text, "补充一下要求");
        assert!(list.prompts[1].response.is_none());
        Ok(())
    }

    #[test]
    fn user_prompts_hides_codex_turn_without_any_agent_activity() -> AppResult<()> {
        let file = temp_file("cc-session-manager-codex-no-agent-response-timeline-test");
        {
            let mut out = File::create(&file)?;
            for value in [
                serde_json::json!({
                    "type": "response_item",
                    "payload": {
                        "type": "message",
                        "role": "user",
                        "content": [{"type": "input_text", "text": "帮我检查"}]
                    }
                }),
                serde_json::json!({
                    "type": "response_item",
                    "payload": {
                        "type": "message",
                        "role": "developer",
                        "content": [{"type": "input_text", "text": "内部说明"}]
                    }
                }),
                serde_json::json!({
                    "type": "event_msg",
                    "payload": {"type": "task_started"}
                }),
                serde_json::json!({
                    "type": "event_msg",
                    "payload": {"type": "turn_aborted"}
                }),
                serde_json::json!({
                    "type": "response_item",
                    "payload": {
                        "type": "message",
                        "role": "user",
                        "content": [{"type": "input_text", "text": "继续执行"}]
                    }
                }),
                serde_json::json!({
                    "type": "response_item",
                    "payload": {
                        "type": "message",
                        "role": "assistant",
                        "phase": "final_answer",
                        "content": [{"type": "output_text", "text": "已继续。"}]
                    }
                }),
            ] {
                writeln!(out, "{}", serde_json::to_string(&value)?)?;
            }
        }

        let path = file.to_string_lossy().into_owned();
        let list = preview_session_user_prompts(Some("codex".to_string()), path.clone())?;
        let all_events = preview_session_range(Some("codex".to_string()), path, 0, usize::MAX)?;
        fs::remove_file(file).ok();

        assert_eq!(list.prompts.len(), 1);
        assert_eq!(list.prompts[0].text, "继续执行");
        assert_eq!(
            list.prompts[0]
                .response
                .as_ref()
                .map(|response| response.text.as_str()),
            Some("已继续。")
        );
        assert_eq!(all_events.len(), 6);
        assert_eq!(all_events[0].role, "user");
        assert_eq!(preview_event_text(&all_events[0]), "帮我检查");
        Ok(())
    }

    #[test]
    fn user_prompts_keeps_codex_turn_with_agent_event_message() -> AppResult<()> {
        let file = temp_file("cc-session-manager-codex-agent-event-timeline-test");
        {
            let mut out = File::create(&file)?;
            for value in [
                serde_json::json!({
                    "type": "response_item",
                    "payload": {
                        "type": "message",
                        "role": "user",
                        "content": [{"type": "input_text", "text": "帮我检查"}]
                    }
                }),
                serde_json::json!({
                    "type": "event_msg",
                    "payload": {"type": "agent_message", "message": "正在检查。"}
                }),
                serde_json::json!({
                    "type": "response_item",
                    "payload": {
                        "type": "message",
                        "role": "user",
                        "content": [{"type": "input_text", "text": "下一条问题"}]
                    }
                }),
            ] {
                writeln!(out, "{}", serde_json::to_string(&value)?)?;
            }
        }

        let list = preview_session_user_prompts(
            Some("codex".to_string()),
            file.to_string_lossy().into_owned(),
        )?;
        fs::remove_file(file).ok();

        assert_eq!(list.prompts.len(), 2);
        assert_eq!(list.prompts[0].text, "帮我检查");
        assert!(list.prompts[0].response.is_none());
        assert_eq!(list.prompts[1].text, "下一条问题");
        assert!(list.prompts[1].response.is_none());
        Ok(())
    }

    #[test]
    fn user_prompts_hides_claude_turn_without_assistant_activity() -> AppResult<()> {
        let file = temp_file("cc-session-manager-claude-no-agent-response-timeline-test");
        {
            let mut out = File::create(&file)?;
            for value in [
                serde_json::json!({
                    "type": "user",
                    "message": {"role": "user", "content": "第一个问题"}
                }),
                serde_json::json!({
                    "type": "progress",
                    "data": {"type": "hook_progress"}
                }),
                serde_json::json!({
                    "type": "user",
                    "message": {"role": "user", "content": "第二个问题"}
                }),
                serde_json::json!({
                    "type": "assistant",
                    "message": {"role": "assistant", "content": "第二个回答"}
                }),
            ] {
                writeln!(out, "{}", serde_json::to_string(&value)?)?;
            }
        }

        let list = preview_session_user_prompts(
            Some("claude".to_string()),
            file.to_string_lossy().into_owned(),
        )?;
        fs::remove_file(file).ok();

        assert_eq!(list.prompts.len(), 1);
        assert_eq!(list.prompts[0].text, "第二个问题");
        assert_eq!(
            list.prompts[0]
                .response
                .as_ref()
                .map(|response| response.text.as_str()),
            Some("第二个回答")
        );
        Ok(())
    }

    #[test]
    fn user_prompts_keeps_claude_turn_with_thinking_or_tool_use() -> AppResult<()> {
        let file = temp_file("cc-session-manager-claude-agent-activity-timeline-test");
        {
            let mut out = File::create(&file)?;
            for value in [
                serde_json::json!({
                    "type": "user",
                    "message": {"role": "user", "content": "需要思考的问题"}
                }),
                serde_json::json!({
                    "type": "assistant",
                    "message": {
                        "role": "assistant",
                        "content": [{"type": "thinking", "thinking": "正在分析", "signature": "x"}]
                    }
                }),
                serde_json::json!({
                    "type": "user",
                    "message": {"role": "user", "content": "需要工具的问题"}
                }),
                serde_json::json!({
                    "type": "assistant",
                    "message": {
                        "role": "assistant",
                        "content": [{"type": "tool_use", "id": "tool-1", "name": "Read", "input": {}}]
                    }
                }),
                serde_json::json!({
                    "type": "user",
                    "message": {"role": "user", "content": "没有活动的问题"}
                }),
            ] {
                writeln!(out, "{}", serde_json::to_string(&value)?)?;
            }
        }

        let list = preview_session_user_prompts(
            Some("claude".to_string()),
            file.to_string_lossy().into_owned(),
        )?;
        fs::remove_file(file).ok();

        assert_eq!(
            list.prompts
                .iter()
                .map(|prompt| prompt.text.as_str())
                .collect::<Vec<_>>(),
            vec!["需要思考的问题", "需要工具的问题", "没有活动的问题"]
        );
        assert!(list.prompts.iter().all(|prompt| prompt.response.is_none()));
        Ok(())
    }

    #[test]
    fn user_prompts_keeps_latest_pending_question_without_agent_activity() -> AppResult<()> {
        let file = temp_file("cc-session-manager-latest-pending-timeline-test");
        {
            let mut out = File::create(&file)?;
            for value in [
                serde_json::json!({
                    "type": "response_item",
                    "payload": {
                        "type": "message",
                        "role": "user",
                        "content": [{"type": "input_text", "text": "刚刚提交的问题"}]
                    }
                }),
                serde_json::json!({
                    "type": "event_msg",
                    "payload": {"type": "task_started"}
                }),
            ] {
                writeln!(out, "{}", serde_json::to_string(&value)?)?;
            }
        }

        let list = preview_session_user_prompts(
            Some("codex".to_string()),
            file.to_string_lossy().into_owned(),
        )?;
        fs::remove_file(file).ok();

        assert_eq!(list.prompts.len(), 1);
        assert_eq!(list.prompts[0].text, "刚刚提交的问题");
        assert!(list.prompts[0].response.is_none());
        Ok(())
    }

    #[test]
    fn conversation_display_reducer_keeps_only_the_turn_final_answer() {
        let events = [
            serde_json::json!({
                "type": "response_item",
                "payload": {"type": "message", "role": "user", "content": "问题一"}
            }),
            serde_json::json!({
                "type": "response_item",
                "payload": {
                    "type": "message",
                    "role": "assistant",
                    "phase": "commentary",
                    "content": "过程消息"
                }
            }),
            serde_json::json!({
                "type": "response_item",
                "payload": {
                    "type": "message",
                    "role": "assistant",
                    "phase": "final_answer",
                    "content": "最终答复"
                }
            }),
            serde_json::json!({
                "type": "response_item",
                "payload": {"type": "message", "role": "user", "content": "问题二"}
            }),
            serde_json::json!({
                "type": "response_item",
                "payload": {
                    "type": "message",
                    "role": "assistant",
                    "phase": "commentary",
                    "content": "中断前过程消息"
                }
            }),
        ]
        .into_iter()
        .enumerate()
        .map(|(index, raw)| classify(index, raw));

        let mut reducer = ConversationDisplayReducer::default();
        let mut visible = Vec::new();
        for event in events {
            reducer.push(event, &mut visible);
        }
        reducer.finish(&mut visible);

        assert_eq!(
            visible.iter().map(|event| event.index).collect::<Vec<_>>(),
            vec![0, 2, 3]
        );
    }

    #[test]
    fn preview_range_accepts_unbounded_limit_without_unbounded_preallocation() -> AppResult<()> {
        let file = temp_file("cc-session-manager-rollout-unbounded-limit-test");
        {
            let mut out = File::create(&file)?;
            for value in [
                serde_json::json!({
                    "type": "session_meta",
                    "payload": {"id": "session-1"}
                }),
                serde_json::json!({
                    "type": "response_item",
                    "payload": {
                        "type": "message",
                        "role": "assistant",
                        "content": [{"type": "output_text", "text": "hello"}]
                    }
                }),
            ] {
                writeln!(out, "{}", serde_json::to_string(&value)?)?;
            }
        }

        let events = preview_session_range(
            Some("codex".to_string()),
            file.to_string_lossy().into_owned(),
            0,
            usize::MAX,
        )?;
        fs::remove_file(file).ok();

        assert_eq!(events.len(), 2);
        assert_eq!(
            events.last().map(|event| event.text_summary.as_str()),
            Some("hello")
        );
        Ok(())
    }

    #[test]
    fn classifies_new_codex_item_completed_types_and_token_usage_record() {
        for (item, expected_role, expected_substr) in [
            (
                serde_json::json!({"type":"WebSearch","id":"1","query":"rust sqlite"}),
                "tool_call",
                "rust sqlite",
            ),
            (
                serde_json::json!({"type":"SubAgentActivity","id":"2","kind":"started","agent_path":"/root/audit"}),
                "subagent",
                "audit 已启动",
            ),
            (
                serde_json::json!({"type":"Plan","id":"3","text":"# 实施方案"}),
                "meta",
                "实施方案",
            ),
            (
                serde_json::json!({"type":"ImageView","id":"4","path":"C:/img.png"}),
                "tool_call",
                "img.png",
            ),
            (
                serde_json::json!({"type":"ContextCompaction","id":"5"}),
                "meta",
                "上下文压缩",
            ),
            (
                serde_json::json!({"type":"CollabAgentToolCall","id":"6","tool":"wait"}),
                "tool_call",
                "wait",
            ),
            (
                serde_json::json!({"type":"DynamicToolCall","id":"7","namespace":"codex_app","tool":"deps"}),
                "tool_call",
                "codex_app.deps",
            ),
            (
                serde_json::json!({"type":"ImageGeneration","id":"8","revisedPrompt":"icon"}),
                "tool_call",
                "icon",
            ),
            (
                serde_json::json!({"type":"Sleep","id":"9","durationMs":3500}),
                "meta",
                "3.5s",
            ),
            (
                serde_json::json!({"type":"Extension","kind":"web.search","id":"10","query":"android 17"}),
                "tool_call",
                "android 17",
            ),
        ] {
            let raw = serde_json::json!({
                "timestamp": "2026-12-14T09:54:35Z",
                "type": "event_msg",
                "payload": {"type": "item_completed", "item": item}
            });
            let ev = classify(0, raw);
            assert_eq!(ev.role, expected_role, "item summary={}", ev.text_summary);
            assert!(
                ev.text_summary.contains(expected_substr),
                "expected '{}' in '{}'",
                expected_substr,
                ev.text_summary
            );
        }

        let token_record = serde_json::json!({
            "timestamp": "2026-12-14T09:54:35.110Z",
            "ordinal": 14,
            "type": "token_usage_record",
            "payload": {
                "usage": {"total_tokens": 1200},
                "turn_token_usage": {"total_tokens": 5000},
                "thread_token_usage": {"total_tokens": 107583}
            }
        });
        assert_eq!(token_total_from_value(&token_record), Some(107_583));
        let ev = classify(1, token_record);
        assert_eq!(ev.role, "meta");
        assert_eq!(ev.kind, "token_usage_record");
        assert_eq!(ev.text_summary, "tokens: 107583");
    }

    #[test]
    fn claude_agent_activity_ignores_api_request_blob_with_assistant_message() {
        let blob = PreviewEvent {
            index: 0,
            timestamp: String::new(),
            role: "other".into(),
            kind: "api-request-blob".into(),
            text_summary: String::new(),
            raw: serde_json::json!({
                "type": "api-request-blob",
                "message": {"role": "assistant", "content": "leaked wire payload"}
            }),
        };
        assert!(!claude_event_is_agent_activity(&blob));

        let real = PreviewEvent {
            index: 1,
            timestamp: String::new(),
            role: "assistant".into(),
            kind: "assistant".into(),
            text_summary: "ok".into(),
            raw: serde_json::json!({
                "type": "assistant",
                "message": {"role": "assistant", "content": [{"type": "text", "text": "ok"}]}
            }),
        };
        assert!(claude_event_is_agent_activity(&real));
    }
}
