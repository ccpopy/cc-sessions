//! Antigravity 会话单向转出到 Claude / Codex 两种写入形态的适配。
//!
//! 严格保持 Antigravity 数据目录只读，仅读取 `transcript_full.jsonl`（与可选摘要元信息）
//! 并转换为中立对话表示，复用 `write_claude_session` / `write_codex_session` 写入目标目录：
//!
//! - 仅支持主会话（子会话明确拒绝，避免转换出空对话或误导续聊）；
//! - 推理文本（`thinking`）丢弃并计入 `dropped_reasoning`；
//! - 支持将本地用户图片附件（及工具返回中的图片）按魔数与体积校验后内嵌迁移；
//! - `native` 模式把 Antigravity 工具名/参数归一成 Claude 标准形态，两个目标方向共用一张映射表；
//! - 未配对的异步 `GENERIC` 工具返回不会破坏其他调用配对，记录告警后安全跳过。

use std::collections::VecDeque;

use serde_json::{json, Value};

use super::*;

pub(super) struct ParsedAntigravitySession {
    pub source_id: String,
    pub cwd: Option<String>,
    pub title: Option<String>,
    pub model: Option<String>,
    pub messages: Vec<ConvMessage>,
    pub items: Vec<AntigravityItem>,
    pub stats: ExtractStats,
    pub warnings: Vec<String>,
}

pub(super) enum AntigravityItem {
    Message(ConvMessage),
    Tool(AntigravityTool),
}

pub(super) struct AntigravityTool {
    /// 已经归一成 Claude 标准工具名（未收录工具保留原名透传）。
    name: String,
    input: Value,
    output: String,
    images: Vec<ImportedImage>,
    is_error: bool,
    timestamp: Option<String>,
}

/// 读取一个 Antigravity 主会话并归一化。
pub(super) fn parse(locator: &str) -> AppResult<ParsedAntigravitySession> {
    let decoded = crate::antigravity_sessions::decode_locator(locator)?;
    let summary = crate::antigravity_sessions::summary_for_locator(&decoded)?;

    if let Some(ref found) = summary {
        if crate::sessions::session_is_subagent(found) {
            return Err(AppError::Other(
                "Antigravity 子会话暂不支持转换，请选择主会话".into(),
            ));
        }
    }

    let meta = crate::antigravity_sessions::preview_meta(locator).ok();
    let cwd = summary
        .as_ref()
        .map(|s| s.cwd.clone())
        .filter(|s| !s.trim().is_empty())
        .or_else(|| meta.as_ref().and_then(|m| m.cwd.clone()));
    let title = summary
        .as_ref()
        .map(|s| s.title.clone())
        .filter(|s| !s.trim().is_empty());
    let model = summary
        .as_ref()
        .and_then(|s| s.model.clone())
        .or_else(|| meta.as_ref().and_then(|m| m.model_provider.clone()));

    let mut out = ParsedAntigravitySession {
        source_id: summary
            .as_ref()
            .map(|s| s.id.clone())
            .unwrap_or(decoded.session),
        cwd,
        title,
        model,
        messages: Vec::new(),
        items: Vec::new(),
        stats: ExtractStats::default(),
        warnings: Vec::new(),
    };

    let events = crate::antigravity_sessions::load_preview_events_from_locator(locator)?;
    absorb(&mut out, events);
    Ok(out)
}

fn absorb(out: &mut ParsedAntigravitySession, events: Vec<crate::models::PreviewEvent>) {
    // Antigravity 单步可发起多个并行工具调用，保持 FIFO/ID 匹配队列。
    let mut pending: VecDeque<(String, String, Value, Option<String>)> = VecDeque::new();
    let mut unpaired_results = 0u32;
    let mut skipped_images = 0u32;

    for event in events {
        let timestamp = Some(event.timestamp.clone()).filter(|value| !value.is_empty());
        match event.role.as_str() {
            "user" | "assistant" => {
                flush_all_pending(out, &mut pending);
                let text = event_text(&event.raw);
                let images = if event.role == "user" {
                    load_antigravity_images(&event.raw, &mut skipped_images)
                } else {
                    Vec::new()
                };
                if text.trim().is_empty() && images.is_empty() {
                    continue;
                }
                let role = if event.role == "user" {
                    Role::User
                } else {
                    Role::Assistant
                };
                let message = ConvMessage {
                    role,
                    text,
                    timestamp,
                    phase: None,
                    images,
                };
                out.messages.push(message.clone());
                out.items.push(AntigravityItem::Message(message));
            }
            "reasoning" => {
                out.stats.dropped_reasoning += 1;
            }
            "tool_call" => {
                let Some(block) = content_block(&event.raw) else {
                    continue;
                };
                let raw_name = block.get("name").and_then(Value::as_str).unwrap_or("");
                let id = block
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let raw_input = block.get("input").cloned().unwrap_or_else(|| json!({}));
                let (mapped_name, mapped_input) = map_antigravity_tool(raw_name, raw_input);
                pending.push_back((id, mapped_name, mapped_input, timestamp));
            }
            "tool_result" => {
                let Some(block) = content_block(&event.raw) else {
                    continue;
                };
                let result_id = block
                    .get("tool_use_id")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let matched = if !result_id.is_empty() {
                    pending
                        .iter()
                        .position(|(pid, ..)| pid == result_id)
                        .and_then(|pos| pending.remove(pos))
                } else {
                    None
                };
                let Some((_, name, input, call_ts)) = matched else {
                    unpaired_results += 1;
                    out.stats.tool_notes += 1;
                    continue;
                };
                let images = load_antigravity_images(&event.raw, &mut skipped_images);
                out.stats.tool_notes += 1;
                out.items.push(AntigravityItem::Tool(AntigravityTool {
                    name,
                    input,
                    output: block
                        .get("content")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    images,
                    is_error: block.get("is_error").and_then(Value::as_bool) == Some(true),
                    timestamp: call_ts.or(timestamp),
                }));
            }
            _ => {}
        }
    }
    flush_all_pending(out, &mut pending);

    if unpaired_results > 0 {
        out.warnings
            .push(format!("已跳过 {unpaired_results} 条未配对的异步工具返回"));
    }
    if skipped_images > 0 {
        out.warnings.push(format!(
            "有 {skipped_images} 张本地图片附件无法读取或超限，已跳过"
        ));
    }

    // 首条用户消息之前的内容不构成有效对话轮次。
    if let Some(first) = out.messages.iter().position(|m| m.role == Role::User) {
        out.messages.drain(..first);
    }
    if let Some(first) = out.items.iter().position(
        |item| matches!(item, AntigravityItem::Message(message) if message.role == Role::User),
    ) {
        out.items.drain(..first);
    }
}

fn flush_all_pending(
    out: &mut ParsedAntigravitySession,
    pending: &mut VecDeque<(String, String, Value, Option<String>)>,
) {
    while let Some((_, name, input, timestamp)) = pending.pop_front() {
        out.stats.tool_notes += 1;
        out.items.push(AntigravityItem::Tool(AntigravityTool {
            name,
            input,
            output: String::new(),
            images: Vec::new(),
            is_error: false,
            timestamp,
        }));
    }
}

fn content_block(raw: &Value) -> Option<&Value> {
    raw.get("message")?.get("content")?.as_array()?.first()
}

fn event_text(raw: &Value) -> String {
    let Some(blocks) = raw.get("message").and_then(|m| m.get("content")) else {
        return String::new();
    };
    blocks
        .as_array()
        .into_iter()
        .flatten()
        .filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
        .filter_map(|block| block.get("text").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join("\n")
}

fn load_antigravity_images(raw: &Value, skipped: &mut u32) -> Vec<ImportedImage> {
    let Some(items) = raw.pointer("/antigravity/media").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut images = Vec::new();
    for item in items {
        let mime = item.get("mime_type").and_then(Value::as_str).unwrap_or("");
        if !mime.starts_with("image/") {
            continue;
        }
        let Some(path) = item
            .get("path")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        match crate::fs_ops::read_preview_image(path.to_string()) {
            Ok(preview) => {
                if let Some((_, data)) = preview.data_url.split_once(";base64,") {
                    images.push(ImportedImage {
                        media_type: preview.mime,
                        data: data.to_string(),
                    });
                } else {
                    *skipped += 1;
                }
            }
            Err(_) => {
                *skipped += 1;
            }
        }
    }
    images
}

/// 将 Antigravity 工具名和常见 PascalCase 参数归一为 Claude 标准形态，
/// 便于 `native_tool_call`（写 Claude）与 `native_codex_tool_call`（写 Codex）复用。
fn map_antigravity_tool(raw_name: &str, input: Value) -> (String, Value) {
    let trimmed = raw_name.trim();
    let lower = trimmed.to_ascii_lowercase();
    match lower.as_str() {
        "run_command" => ("Bash".to_string(), normalize_run_command_input(input)),
        "read_file" => ("Read".to_string(), normalize_read_file_input(input)),
        "write_file" | "write_to_file" => ("Write".to_string(), normalize_write_file_input(input)),
        "edit_file" | "replace_file_content" | "multi_replace_file_content" => {
            ("Edit".to_string(), normalize_edit_file_input(input))
        }
        "grep_search" => ("Grep".to_string(), input),
        "find_by_name" => ("Glob".to_string(), input),
        "search_web" => ("WebSearch".to_string(), input),
        "ask_question" => ("AskUserQuestion".to_string(), input),
        "invoke_subagent" => ("Agent".to_string(), input),
        "" => ("unknown".to_string(), input),
        _ => (trimmed.to_string(), input),
    }
}

fn normalize_run_command_input(input: Value) -> Value {
    let Value::Object(mut map) = input else {
        return json!({ "command": input.to_string() });
    };
    let mut out = serde_json::Map::new();
    if let Some(cmd) = map
        .remove("CommandLine")
        .or_else(|| map.remove("command"))
        .or_else(|| map.remove("cmd"))
    {
        out.insert("command".into(), cmd);
    }
    if let Some(cwd) = map
        .remove("Cwd")
        .or_else(|| map.remove("workdir"))
        .or_else(|| map.remove("cwd"))
    {
        out.insert("workdir".into(), cwd);
    }
    if let Some(desc) = map
        .remove("toolSummary")
        .or_else(|| map.remove("description"))
    {
        out.insert("description".into(), desc);
    }
    if let Some(timeout) = map
        .remove("WaitMsBeforeAsync")
        .or_else(|| map.remove("timeout_ms"))
    {
        out.insert("timeout_ms".into(), timeout);
    }
    if !out.contains_key("command") {
        // 保留原始字段防止丢信息
        for (k, v) in map {
            out.insert(k, v);
        }
    }
    Value::Object(out)
}

fn normalize_read_file_input(input: Value) -> Value {
    let Value::Object(mut map) = input else {
        return input;
    };
    if let Some(path) = map.remove("Path").or_else(|| map.remove("TargetFile")) {
        map.entry("file_path").or_insert(path);
    }
    if let Some(start) = map.remove("StartLine") {
        map.entry("offset").or_insert(start);
    }
    Value::Object(map)
}

fn normalize_write_file_input(input: Value) -> Value {
    let Value::Object(mut map) = input else {
        return input;
    };
    if let Some(path) = map.remove("Path").or_else(|| map.remove("TargetFile")) {
        map.entry("file_path").or_insert(path);
    }
    if let Some(content) = map.remove("Content").or_else(|| map.remove("CodeContent")) {
        map.entry("content").or_insert(content);
    }
    Value::Object(map)
}

fn normalize_edit_file_input(input: Value) -> Value {
    let Value::Object(mut map) = input else {
        return input;
    };
    if let Some(path) = map.remove("Path").or_else(|| map.remove("TargetFile")) {
        map.entry("file_path").or_insert(path);
    }
    if let Some(old) = map.remove("Target").or_else(|| map.remove("TargetContent")) {
        map.entry("old_string").or_insert(old);
    }
    if let Some(new) = map
        .remove("Replacement")
        .or_else(|| map.remove("ReplacementContent"))
    {
        map.entry("new_string").or_insert(new);
    }
    Value::Object(map)
}

// ---------------------------------------------------------------------------
// 目标形态包装
// ---------------------------------------------------------------------------

fn tool_seed(parsed: &ParsedAntigravitySession, index: usize, tool: &AntigravityTool) -> String {
    format!("ag:{}:{index}:{}", parsed.source_id, tool.name)
}

fn tool_result_content_value(tool: &AntigravityTool) -> Value {
    let text = truncate_chars(&tool.output, NATIVE_TOOL_RESULT_MAX_LEN);
    if tool.images.is_empty() {
        return Value::String(text);
    }
    let mut blocks = Vec::new();
    if !text.trim().is_empty() {
        blocks.push(json!({ "type": "text", "text": text }));
    }
    for image in &tool.images {
        blocks.push(json!({
            "type": "image",
            "source": {
                "type": "base64",
                "media_type": image.media_type,
                "data": image.data,
            },
        }));
    }
    Value::Array(blocks)
}

/// 包装成 Claude 事件流，供 `write_codex_session` 使用。
pub(super) fn as_claude(parsed: &ParsedAntigravitySession) -> ParsedClaudeSession {
    let mut events = Vec::new();
    for (index, item) in parsed.items.iter().enumerate() {
        match item {
            AntigravityItem::Message(message) => events.push(ClaudeEvent::Message(message.clone())),
            AntigravityItem::Tool(tool) => {
                let id = claude_native_id("toolu_", &tool_seed(parsed, index, tool));
                events.push(ClaudeEvent::ToolCall(ClaudeToolEvent {
                    tool_use_id: Some(id.clone()),
                    payload: json!({
                        "type": "tool_use",
                        "id": id,
                        "name": tool.name,
                        "input": tool.input,
                    }),
                    timestamp: tool.timestamp.clone(),
                }));
                events.push(ClaudeEvent::ToolResult(ClaudeToolEvent {
                    tool_use_id: Some(id.clone()),
                    payload: json!({
                        "type": "tool_result",
                        "tool_use_id": id,
                        "content": tool_result_content_value(tool),
                        "is_error": tool.is_error,
                    }),
                    timestamp: tool.timestamp.clone(),
                }));
            }
        }
    }
    classify_claude_assistant_phases(&mut events);
    ParsedClaudeSession {
        source_id: Some(parsed.source_id.clone()),
        cwd: parsed.cwd.clone(),
        title: parsed.title.clone(),
        messages: parsed.messages.clone(),
        events,
        stats: ExtractStats {
            dropped_reasoning: parsed.stats.dropped_reasoning,
            tool_notes: parsed.stats.tool_notes,
        },
    }
}

/// 包装成 Codex 事件流，供 `write_claude_session` 使用。
pub(super) fn as_codex(parsed: &ParsedAntigravitySession) -> ParsedCodexRollout {
    let mut events = Vec::new();
    let mut messages = Vec::new();
    for (index, item) in parsed.items.iter().enumerate() {
        match item {
            AntigravityItem::Message(message) => {
                messages.push(message.clone());
                events.push(CodexEvent::Message(message.clone()));
            }
            AntigravityItem::Tool(tool) => {
                let call_id = codex_native_id("call_", &tool_seed(parsed, index, tool));
                let note = ConvMessage {
                    role: Role::Assistant,
                    text: format!("[tool_call: {}]", tool.name),
                    timestamp: tool.timestamp.clone(),
                    phase: Some("commentary".into()),
                    images: Vec::new(),
                };
                messages.push(note);
                events.push(CodexEvent::ToolCall(CodexToolEvent {
                    call_id: Some(call_id.clone()),
                    payload: json!({
                        "type": "function_call",
                        "name": tool.name,
                        "arguments": tool.input.to_string(),
                        "call_id": call_id,
                    }),
                    timestamp: tool.timestamp.clone(),
                }));
                events.push(CodexEvent::ToolResult(CodexToolEvent {
                    call_id: Some(call_id.clone()),
                    payload: json!({
                        "type": "function_call_output",
                        "call_id": call_id,
                        "output": truncate_chars(&tool.output, NATIVE_TOOL_RESULT_MAX_LEN),
                        "is_error": tool.is_error,
                    }),
                    timestamp: tool.timestamp.clone(),
                }));
            }
        }
    }
    classify_turn_phases(&mut messages);
    ParsedCodexRollout {
        history_warnings: Vec::new(),
        source_id: Some(parsed.source_id.clone()),
        cwd: parsed.cwd.clone(),
        git_branch: None,
        model: parsed.model.clone(),
        title: parsed.title.clone(),
        messages,
        events,
        stats: ExtractStats {
            dropped_reasoning: parsed.stats.dropped_reasoning,
            tool_notes: parsed.stats.tool_notes,
        },
    }
}

fn classify_turn_phases(messages: &mut [ConvMessage]) {
    let mut last_assistant: Option<usize> = None;
    for index in 0..messages.len() {
        match messages[index].role {
            Role::User => {
                if let Some(previous) = last_assistant.take() {
                    messages[previous].phase = Some("final_answer".into());
                }
            }
            Role::Assistant => {
                if messages[index].phase.is_none() {
                    messages[index].phase = Some("commentary".into());
                    last_assistant = Some(index);
                }
            }
        }
    }
    if let Some(previous) = last_assistant {
        messages[previous].phase = Some("final_answer".into());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_root(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "cc-sessions-convert-ag-{label}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn setup_codex_dir(dir: &Path) {
        fs::create_dir_all(dir.join("sessions")).unwrap();
        fs::write(dir.join("config.toml"), "model_provider = \"openai\"\n").unwrap();
        let db = Connection::open(dir.join("state_5.sqlite")).unwrap();
        db.execute_batch(
            "CREATE TABLE threads (
                id TEXT PRIMARY KEY, rollout_path TEXT, created_at INTEGER, updated_at INTEGER,
                source TEXT, model_provider TEXT, cwd TEXT, title TEXT, sandbox_policy TEXT,
                approval_mode TEXT, tokens_used INTEGER, has_user_event INTEGER, archived INTEGER,
                archived_at INTEGER, git_sha TEXT, git_branch TEXT, git_origin_url TEXT,
                cli_version TEXT, first_user_message TEXT, agent_nickname TEXT, agent_role TEXT,
                memory_mode TEXT
            );",
        )
        .unwrap();
    }

    fn write_ag_store(
        store_dir: &Path,
        project_dir: &Path,
        id: &str,
        parent_id: &str,
        lines: &[Value],
    ) -> PathBuf {
        let logs = store_dir
            .join("brain")
            .join(id)
            .join(".system_generated")
            .join("logs");
        fs::create_dir_all(&logs).unwrap();
        let transcript = logs.join("transcript_full.jsonl");
        let body = lines
            .iter()
            .map(|v| serde_json::to_string(v).unwrap())
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(&transcript, format!("{body}\n")).unwrap();

        let uri = format!(
            "file:///{}",
            project_dir.to_string_lossy().replace('\\', "/")
        );
        let conn = Connection::open(store_dir.join("conversation_summaries.db")).unwrap();
        conn.execute(
            "CREATE TABLE IF NOT EXISTS conversation_summaries (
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
            "INSERT OR REPLACE INTO conversation_summaries VALUES (?1, 'Antigravity Demo', '', 4, '2026-12-01 01:00:00+00:00', '2026-12-01 01:00:00+00:00', ?2, ?3, '', '', 'antigravity')",
            rusqlite::params![id, serde_json::to_string(&vec![uri]).unwrap(), parent_id],
        )
        .unwrap();
        transcript
    }

    #[test]
    fn converts_antigravity_main_session_to_claude_and_codex_preserving_images_and_tools() {
        let root = temp_root("main");
        let project = root.join("project");
        let codex_dir = root.join("codex");
        let claude_dir = root.join("claude");
        let ag_cli = root.join("ag-cli");
        let ag_app = root.join("ag-app");
        fs::create_dir_all(&project).unwrap();
        fs::create_dir_all(&claude_dir).unwrap();
        setup_codex_dir(&codex_dir);

        // Write a tiny valid PNG header image
        let img_path = root.join("shot.png");
        fs::write(&img_path, b"\x89PNG\r\n\x1a\nfake-png-bytes").unwrap();
        let pkg_json = r#"{"name":"demo","private":true}"#;
        let id = "99999999-9999-9999-9999-999999999999";

        write_ag_store(
            &ag_app,
            &project,
            id,
            "",
            &[
                json!({
                    "step_index": 0,
                    "type": "USER_INPUT",
                    "created_at": "2026-12-01T00:00:00Z",
                    "content": "<USER_REQUEST>\nUpdate package.json from screenshot\n</USER_REQUEST>",
                    "media": [{"mime_type": "image/png", "uri": img_path.to_string_lossy()}]
                }),
                json!({
                    "step_index": 1,
                    "type": "PLANNER_RESPONSE",
                    "created_at": "2026-12-01T00:00:01Z",
                    "model": "gemini-4-neon-xhigh",
                    "thinking": "need to run command and write package.json",
                    "tool_calls": [
                        {"name": "run_command", "args": {"CommandLine": "git status", "toolSummary": "Check git"}},
                        {"name": "write_file", "args": {"Path": "/project/package.json", "Content": pkg_json}}
                    ]
                }),
                json!({
                    "step_index": 2,
                    "type": "GENERIC",
                    "created_at": "2026-12-01T00:00:02Z",
                    "content": "On branch main"
                }),
                json!({
                    "step_index": 3,
                    "type": "GENERIC",
                    "created_at": "2026-12-01T00:00:03Z",
                    "content": "wrote file"
                }),
                json!({
                    "step_index": 4,
                    "type": "GENERIC",
                    "created_at": "2026-12-01T00:00:04Z",
                    "content": "unpaired async background completion"
                }),
                json!({
                    "step_index": 5,
                    "type": "PLANNER_RESPONSE",
                    "created_at": "2026-12-01T00:00:05Z",
                    "content": "All done!"
                }),
            ],
        );

        let sessions = crate::antigravity_sessions::list_sessions(&ag_cli, &ag_app).unwrap();
        let locator = sessions[0].rollout_path.clone();
        let dirs = ProviderDirs {
            codex_dir: codex_dir.to_string_lossy().into_owned(),
            claude_dir: Some(claude_dir.to_string_lossy().into_owned()),
            antigravity_dir: Some(ag_cli.to_string_lossy().into_owned()),
            antigravity_app_dir: Some(ag_app.to_string_lossy().into_owned()),
            ..ProviderDirs::default()
        };
        let lock = family::FamilyLock::default();

        // 1. Antigravity -> Claude (native)
        let claude_report = convert_session_with_target(
            dirs.clone(),
            "antigravity".into(),
            Some("claude".into()),
            locator.clone(),
            Some("native".into()),
            &lock,
        )
        .unwrap();
        assert_eq!(claude_report.source_provider, "antigravity");
        assert_eq!(claude_report.target_provider, "claude");
        assert_eq!(claude_report.dropped_reasoning, 1);
        assert!(claude_report.warnings.iter().any(|w| w.contains("未配对")));
        let claude_content = fs::read_to_string(&claude_report.new_path).unwrap();
        assert!(claude_content.contains("\"name\":\"Bash\""));
        assert!(claude_content.contains("\"command\":\"git status\""));
        assert!(claude_content.contains("\"name\":\"Write\""));
        assert!(claude_content.contains("\"media_type\":\"image/png\""));
        // Verify write_file.Content remained a string, not a JSON object
        assert!(claude_content.contains("\\\"name\\\":\\\"demo\\\""));

        // 2. Antigravity -> Codex (native)
        let codex_report = convert_session_with_target(
            dirs,
            "antigravity".into(),
            Some("codex".into()),
            locator,
            Some("native".into()),
            &lock,
        )
        .unwrap();
        assert_eq!(codex_report.source_provider, "antigravity");
        assert_eq!(codex_report.target_provider, "codex");
        assert_eq!(codex_report.dropped_reasoning, 1);
        let codex_content = fs::read_to_string(&codex_report.new_path).unwrap();
        assert!(codex_content.contains("\"name\":\"shell_command\""));
        assert!(codex_content.contains("data:image/png;base64,"));

        // Antigravity source directory must stay strictly untouched (no lock file created)
        assert!(!ag_app.join(".cc-sessions.lock").exists());
        assert!(!ag_cli.exists());

        fs::remove_dir_all(root).ok();
    }

    #[test]
    fn rejects_antigravity_subagent_conversion() {
        let root = temp_root("subagent");
        let project = root.join("project");
        let codex_dir = root.join("codex");
        let claude_dir = root.join("claude");
        let ag_cli = root.join("ag-cli");
        let ag_app = root.join("ag-app");
        fs::create_dir_all(&project).unwrap();
        fs::create_dir_all(&claude_dir).unwrap();
        setup_codex_dir(&codex_dir);

        let sub_id = "abababab-abab-abab-abab-abababababab";
        let transcript = write_ag_store(
            &ag_app,
            &project,
            sub_id,
            "parent-main-id",
            &[json!({
                "step_index": 0,
                "type": "SYSTEM_MESSAGE",
                "created_at": "2026-12-01T00:00:00Z",
                "content": "subagent task"
            })],
        );

        let sessions = crate::antigravity_sessions::list_sessions(&ag_cli, &ag_app).unwrap();
        let locator = sessions[0].rollout_path.clone();
        let dirs = ProviderDirs {
            codex_dir: codex_dir.to_string_lossy().into_owned(),
            claude_dir: Some(claude_dir.to_string_lossy().into_owned()),
            antigravity_dir: Some(ag_cli.to_string_lossy().into_owned()),
            antigravity_app_dir: Some(ag_app.to_string_lossy().into_owned()),
            ..ProviderDirs::default()
        };
        let err = convert_session_with_target(
            dirs,
            "antigravity".into(),
            Some("claude".into()),
            locator,
            Some("simple".into()),
            &family::FamilyLock::default(),
        )
        .unwrap_err();
        assert!(err.to_string().contains("子会话"));

        // A plain transcript can come from a store outside both configured directories.
        let result = parse(transcript.to_str().unwrap());
        assert!(matches!(result, Err(error) if error.to_string().contains("子会话")));
        fs::remove_dir_all(root).ok();
    }
}
