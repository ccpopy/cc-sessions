use std::collections::HashMap;
use std::env;
use std::error::Error;
use std::fmt;
use std::path::{Path, PathBuf};

use cc_session_manager_lib::error::AppError;
use cc_session_manager_lib::models::{
    BackupSummary, BundleExportTarget, BundleListItem, ConvertReport, ImportMode,
    MarkdownExportHeader, MarkdownExportOptions, ProjectGroup, ProviderDirs, SessionSummary,
    Settings, SwitchStrategy,
};
use cc_session_manager_lib::{
    antigravity_sessions, backup, bundle, convert, family, fs_ops, markdown_export, paths, repair,
    rollout, sessions, settings, stats, webui,
};
use serde::Serialize;

#[path = "../cli_menu.rs"]
mod menu;

type CliResult<T> = Result<T, CliError>;

#[derive(Debug)]
struct CliError(String);

impl CliError {
    fn message(value: impl Into<String>) -> Self {
        Self(value.into())
    }
}

impl fmt::Display for CliError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl Error for CliError {}

impl From<AppError> for CliError {
    fn from(value: AppError) -> Self {
        Self(value.to_string())
    }
}

impl From<serde_json::Error> for CliError {
    fn from(value: serde_json::Error) -> Self {
        Self(value.to_string())
    }
}

impl From<std::io::Error> for CliError {
    fn from(value: std::io::Error) -> Self {
        Self(value.to_string())
    }
}

struct CliContext {
    json: bool,
    provider: Option<String>,
    codex_dir: String,
    codex_dir_explicit: bool,
    claude_dir: String,
    claude_dir_explicit: bool,
    opencode_dir: String,
    opencode_dir_explicit: bool,
    cursor_dir: String,
    cursor_dir_explicit: bool,
    antigravity_dir: String,
    antigravity_dir_explicit: bool,
    antigravity_app_dir: String,
    antigravity_app_dir_explicit: bool,
    codex_sqlite_dir: String,
    codex_sqlite_dir_explicit: bool,
    family_lock: family::FamilyLock,
}

impl CliContext {
    fn dirs(&self) -> ProviderDirs {
        let app_dir = (!self.antigravity_app_dir.trim().is_empty())
            .then(|| self.antigravity_app_dir.trim().to_string());
        ProviderDirs {
            codex_dir: self.codex_dir.clone(),
            claude_dir: Some(self.claude_dir.clone()),
            opencode_dir: Some(self.opencode_dir.clone()),
            cursor_dir: Some(self.cursor_dir.clone()),
            cursor_agent_dir: None,
            antigravity_dir: Some(self.antigravity_dir.clone()),
            antigravity_app_dir: app_dir,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SessionSort {
    Time,
    Size,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SessionScope {
    Main,
    Subagent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PreviewMode {
    Conversation,
    ConversationAndReasoning,
    All,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PreviewFormat {
    Text,
    Summary,
    Raw,
}

fn main() {
    if let Err(err) = run_cli() {
        eprintln!("错误: {err}");
        std::process::exit(1);
    }
}

fn run_cli() -> CliResult<()> {
    let mut args: Vec<String> = env::args().skip(1).collect();

    let help = take_flag(&mut args, "-h") || take_flag(&mut args, "--help");
    let json = take_flag(&mut args, "--json");
    let provider = take_value(&mut args, "--provider")?;
    let codex_dir_arg = take_value(&mut args, "--codex-dir")?;
    let codex_dir_explicit = codex_dir_arg.is_some();
    let codex_dir =
        codex_dir_arg.unwrap_or_else(|| paths::default_codex_dir().to_string_lossy().into_owned());
    let claude_dir_arg = take_value(&mut args, "--claude-dir")?;
    let claude_dir_explicit = claude_dir_arg.is_some();
    let claude_dir = claude_dir_arg
        .unwrap_or_else(|| paths::default_claude_dir().to_string_lossy().into_owned());
    let opencode_dir_arg = take_value(&mut args, "--opencode-dir")?;
    let opencode_dir_explicit = opencode_dir_arg.is_some();
    let opencode_dir = opencode_dir_arg
        .unwrap_or_else(|| paths::default_opencode_dir().to_string_lossy().into_owned());
    let cursor_dir_arg = take_value(&mut args, "--cursor-dir")?;
    let cursor_dir_explicit = cursor_dir_arg.is_some();
    let cursor_dir = cursor_dir_arg
        .unwrap_or_else(|| paths::default_cursor_dir().to_string_lossy().into_owned());
    let antigravity_dir_arg = take_value(&mut args, "--antigravity-dir")?;
    let antigravity_dir_explicit = antigravity_dir_arg.is_some();
    let antigravity_dir = antigravity_dir_arg.unwrap_or_else(|| {
        paths::default_antigravity_dir()
            .to_string_lossy()
            .into_owned()
    });
    let antigravity_app_dir_arg = take_value(&mut args, "--antigravity-app-dir")?;
    let antigravity_app_dir_explicit = antigravity_app_dir_arg.is_some();
    let antigravity_app_dir = antigravity_app_dir_arg.unwrap_or_default();
    let codex_sqlite_dir_arg = take_value(&mut args, "--codex-sqlite-dir")?;
    let codex_sqlite_dir_explicit = codex_sqlite_dir_arg.is_some();
    let codex_sqlite_dir = codex_sqlite_dir_arg.unwrap_or_default();

    if help {
        print_help();
        return Ok(());
    }

    let trimmed_sqlite = codex_sqlite_dir.trim();
    paths::set_codex_sqlite_override(
        Path::new(&codex_dir),
        (!trimmed_sqlite.is_empty()).then(|| Path::new(trimmed_sqlite)),
    );
    let trimmed_ag_app = antigravity_app_dir.trim();
    antigravity_sessions::set_app_dir_override(
        (!trimmed_ag_app.is_empty()).then(|| Path::new(trimmed_ag_app)),
    );

    let ctx = CliContext {
        json,
        provider,
        codex_dir,
        codex_dir_explicit,
        claude_dir,
        claude_dir_explicit,
        opencode_dir,
        opencode_dir_explicit,
        cursor_dir,
        cursor_dir_explicit,
        antigravity_dir,
        antigravity_dir_explicit,
        antigravity_app_dir,
        antigravity_app_dir_explicit,
        codex_sqlite_dir,
        codex_sqlite_dir_explicit,
        family_lock: family::FamilyLock::default(),
    };

    let Some(command) = pop_command(&mut args) else {
        return menu::run(
            ctx.provider.clone(),
            ctx.codex_dir.clone(),
            ctx.claude_dir.clone(),
            ctx.opencode_dir.clone(),
            ctx.cursor_dir.clone(),
            ctx.antigravity_dir.clone(),
            ctx.antigravity_app_dir.clone(),
        )
        .map_err(CliError::message);
    };

    match command.as_str() {
        "menu" => {
            ensure_no_args(&args)?;
            menu::run(
                ctx.provider.clone(),
                ctx.codex_dir.clone(),
                ctx.claude_dir.clone(),
                ctx.opencode_dir.clone(),
                ctx.cursor_dir.clone(),
                ctx.antigravity_dir.clone(),
                ctx.antigravity_app_dir.clone(),
            )
            .map_err(CliError::message)
        }
        "version" => output(&ctx, &settings::app_version(), |version| {
            println!("{version}");
        }),
        "list" => cmd_list(&ctx, args),
        "search" => cmd_search(&ctx, args),
        "projects" => cmd_projects(&ctx, args),
        "preview" => cmd_preview(&ctx, args),
        "export-markdown" => cmd_export_markdown(&ctx, args),
        "webui" => cmd_webui(&ctx, args),
        "meta" => cmd_meta(&ctx, args),
        "resume-command" => cmd_resume_command(&ctx, args),
        "convert" => cmd_convert(&ctx, args),
        "stats" => cmd_stats(&ctx, args),
        "backup" => cmd_backup(&ctx, args),
        "bundle" => cmd_bundle(&ctx, args),
        "repair" => cmd_repair(&ctx, args),
        "family" => cmd_family(&ctx, args),
        "settings" => cmd_settings(&ctx, args),
        other => Err(CliError::message(format!("未知命令: {other}"))),
    }
}

fn print_help() {
    println!(
        r#"cc-sessions - CC Sessions 命令行版本

用法:
  cc-sessions [全局选项] <命令> [命令选项]

不带命令会进入交互菜单，这是日常使用的推荐入口。

全局选项:
  --json                    输出 JSON
  --provider <codex|claude|opencode|cursor|antigravity|all>  会话、统计与 webui 使用的 provider
  --codex-dir <路径>         默认读取 ~/.codex
  --codex-sqlite-dir <路径>  覆盖 Codex SQLite 数据库目录（默认自动识别）
  --claude-dir <路径>        默认读取 ~/.claude
  --opencode-dir <路径>      默认读取 ~/.local/share/opencode
  --cursor-dir <路径>        Cursor 用户数据目录，默认 <配置目录>/Cursor/User
  --antigravity-dir <路径>       Antigravity CLI 数据目录，默认 ~/.gemini/antigravity-cli
  --antigravity-app-dir <路径>   Antigravity 桌面端数据目录，留空默认自动检测 ~/.gemini/antigravity
  -h, --help                显示帮助

常用命令:
  list [--archived] [--limit N] [--sort time|size] [--subagent]
  search <关键词> [--sort time|size] [--subagent]
  projects [--archived] [--subagent]
  preview [<rollout路径或定位符>] [--id <session-id>] [--offset N] [--limit N|0] [--all] [--mode conversation|reasoning|all] [--summary|--raw]
  export-markdown [<rollout路径或定位符>] [--id <session-id>] [--out <file.md>] [--include-tools] [--include-reasoning] [--no-front-matter] [--ai-handoff]
  webui [--host 127.0.0.1] [--port 17888]
  meta [<rollout路径或定位符>] [--id <session-id>]
  resume-command <session-id>
  convert [<会话路径或定位符>] [--id <session-id>] [--mode simple|native] [--to claude|codex]  # --provider 表示来源
  stats <kpi|projects|models|timeseries|heatmap>
  backup <create|list|open|verify|delete|restore|restore-all>
  bundle <export|export-all|list|verify|import|pack|unpack>
  repair <provider-info|project-configs|diagnose|index|threads|prune|claude-history|claude-gui|cursor-residue|clone|batch-clone|fork>
  family <store|verify|overlay|rollback|delete-branch|sync-states|sync-into-active|sync-active-into>
  settings <defaults|read|validate>
  menu

示例:
  cc-sessions
  cc-sessions menu
  # 推荐先使用 menu；需要脚本化或 JSON 输出时再使用下面这些子命令
  cc-sessions list --limit 20 --sort size
  cc-sessions list --subagent --sort time
  cc-sessions --provider claude search "hello"
  cc-sessions --provider claude projects --subagent
  cc-sessions --codex-dir "\\wsl.localhost\Ubuntu\home\me\.codex" list
  cc-sessions preview ~/.codex/sessions/.../rollout-xxx.jsonl --all
  cc-sessions preview ~/.codex/sessions/.../rollout-xxx.jsonl --mode all --limit 40
  cc-sessions webui --host 127.0.0.1 --port 17888
  cc-sessions --provider claude webui --host 127.0.0.1 --port 17888
  cc-sessions --provider opencode webui --host 127.0.0.1 --port 17888
  cc-sessions --provider codex convert ~/.codex/sessions/.../rollout-xxx.jsonl --mode native
  cc-sessions --provider claude convert ~/.claude/projects/.../<session-id>.jsonl --mode simple
  cc-sessions repair diagnose --json
  cc-sessions backup create --backup-dir ./backups --id <session-id> --name first-backup
  cc-sessions --provider opencode backup create --backup-dir ./backups --id <session-id>
  cc-sessions --provider claude bundle export --out-dir ./bundles --id <session-id> --rollout-path <transcript.jsonl>
  cc-sessions --provider opencode bundle export --out-dir ./bundles --id <session-id>
"#
    );
}

fn cmd_list(ctx: &CliContext, mut args: Vec<String>) -> CliResult<()> {
    let include_archived = take_flag(&mut args, "--archived");
    let scope = take_session_scope(&mut args);
    let limit = take_usize(&mut args, "--limit")?.unwrap_or(usize::MAX);
    let sort = parse_session_sort(take_value(&mut args, "--sort")?)?;
    ensure_no_args(&args)?;

    let provider = session_provider(ctx)?;
    let mut list = if sort == SessionSort::Size {
        load_sessions_with_full_tokens(ctx, provider)?
    } else {
        load_sessions(ctx, provider)?
    };
    if !include_archived {
        list.retain(|session| !session.archived);
    }
    retain_session_scope(&mut list, scope);
    sort_sessions(&mut list, sort);
    list.truncate(limit);
    output(ctx, &list, print_sessions)
}

fn cmd_search(ctx: &CliContext, mut args: Vec<String>) -> CliResult<()> {
    let include_archived = take_flag(&mut args, "--archived");
    let scope = take_session_scope(&mut args);
    let sort = parse_session_sort(take_value(&mut args, "--sort")?)?;
    let query = take_value(&mut args, "--query")?.unwrap_or_else(|| args.join(" "));
    if query.trim().is_empty() {
        return Err(CliError::message("search 需要关键词"));
    }
    args.clear();

    let provider = session_provider(ctx)?;
    let mut hits = if provider == "all" {
        let mut all_hits = Vec::new();
        for current in installed_providers(ctx) {
            all_hits.extend(sessions::search_sessions_with_dirs(
                Some(current.to_string()),
                ctx.dirs(),
                query.clone(),
            )?);
        }
        all_hits
    } else {
        sessions::search_sessions_with_dirs(Some(provider), ctx.dirs(), query)?
    };
    if !include_archived {
        hits.retain(|session| !session.archived);
    }
    retain_session_scope(&mut hits, scope);
    sort_sessions(&mut hits, sort);
    output(ctx, &hits, print_sessions)
}

fn cmd_projects(ctx: &CliContext, mut args: Vec<String>) -> CliResult<()> {
    let include_archived = take_flag(&mut args, "--archived");
    let scope = take_session_scope(&mut args);
    ensure_no_args(&args)?;

    let mut list = load_sessions(ctx, session_provider(ctx)?)?;
    retain_session_scope(&mut list, scope);
    let groups = group_projects(list, include_archived);
    output(ctx, &groups, print_project_groups)
}

fn cmd_preview(ctx: &CliContext, mut args: Vec<String>) -> CliResult<()> {
    let offset = take_usize(&mut args, "--offset")?.unwrap_or(0);
    let limit_arg = take_usize(&mut args, "--limit")?;
    let all = take_flag(&mut args, "--all") || limit_arg == Some(0);
    let mode = parse_preview_mode(take_value(&mut args, "--mode")?)?;
    let format = parse_preview_format(&mut args)?;
    let id_arg = take_value(&mut args, "--id")?;
    let path_arg = take_value(&mut args, "--path")?.or_else(|| pop_command(&mut args));
    ensure_no_args(&args)?;
    let provider = concrete_provider(ctx)?;
    let path = resolve_session_rollout_arg(
        ctx,
        &provider,
        id_arg,
        path_arg,
        "preview 需要 rollout 路径或 --id",
    )?;
    let limit = if all {
        None
    } else {
        Some(limit_arg.unwrap_or(40))
    };
    let events = collect_preview_events(provider, path, offset, limit, mode)?;
    output(ctx, &events, |events| {
        print_preview_events(events, format);
    })
}

fn cmd_export_markdown(ctx: &CliContext, mut args: Vec<String>) -> CliResult<()> {
    let id_arg = take_value(&mut args, "--id")?;
    let out_path = take_value(&mut args, "--out")?;
    let include_tools = take_flag(&mut args, "--include-tools");
    let include_reasoning = take_flag(&mut args, "--include-reasoning");
    let include_front_matter = !take_flag(&mut args, "--no-front-matter");
    let ai_handoff_preamble = take_flag(&mut args, "--ai-handoff");
    let path_arg = take_value(&mut args, "--path")?
        .or_else(|| take_value(&mut args, "--rollout-path").ok().flatten())
        .or_else(|| pop_command(&mut args));
    ensure_no_args(&args)?;

    let provider = concrete_provider(ctx)?;
    let (rollout_path, summary) = resolve_session_with_summary(
        ctx,
        &provider,
        id_arg,
        path_arg,
        "export-markdown 需要会话路径或 --id",
    )?;

    let header = if let Some(session) = summary {
        MarkdownExportHeader {
            title: session.title,
            session_id: session.id,
            provider: session.provider,
            model: session.model,
            reasoning_effort: session.reasoning_effort,
            cwd: session.cwd,
            created_at: session.created_at,
            updated_at: session.updated_at,
            tokens_used: session.tokens_used,
            resume_command: session.resume_command,
        }
    } else {
        let meta = rollout::preview_session_meta(Some(provider.clone()), rollout_path.clone()).ok();
        let session_id = meta
            .as_ref()
            .and_then(|m| m.id.clone())
            .unwrap_or_else(|| rollout_path.clone());
        MarkdownExportHeader {
            title: session_id.clone(),
            session_id,
            provider: provider.clone(),
            model: meta.as_ref().and_then(|m| m.model_provider.clone()),
            reasoning_effort: None,
            cwd: meta.and_then(|m| m.cwd).unwrap_or_default(),
            created_at: 0,
            updated_at: 0,
            tokens_used: 0,
            resume_command: String::new(),
        }
    };
    let options = MarkdownExportOptions {
        include_front_matter,
        include_reasoning,
        include_tools,
        ai_handoff_preamble,
        selected_indices: None,
        time_from: None,
        time_to: None,
    };
    let report = markdown_export::export_session_markdown(
        Some(provider),
        rollout_path,
        out_path,
        header,
        options,
    )?;
    output(ctx, &report, |report| {
        if let Some(written) = &report.out_path {
            println!("out_path\t{written}");
            println!(
                "messages\t{}/{}",
                report.message_count, report.total_message_count
            );
            println!("bytes\t{}", report.bytes);
        } else {
            print!("{}", report.markdown);
        }
    })
}

fn cmd_webui(ctx: &CliContext, mut args: Vec<String>) -> CliResult<()> {
    let host = take_value(&mut args, "--host")?.unwrap_or_else(|| "127.0.0.1".to_string());
    let port = take_usize(&mut args, "--port")?.unwrap_or(17888);
    ensure_no_args(&args)?;
    if port > u16::MAX as usize {
        return Err(CliError::message("--port 超出有效端口范围"));
    }
    webui::validate_host(&host)?;
    let default_provider = match ctx.provider.as_deref() {
        None => None,
        Some("codex" | "claude" | "opencode" | "cursor" | "antigravity") => ctx.provider.clone(),
        Some("all") => {
            return Err(CliError::message(
                "webui 不支持 --provider all；请使用 codex、claude、opencode、cursor 或 antigravity",
            ))
        }
        Some(other) => {
            return Err(CliError::message(format!(
                "webui 不支持的 provider: {other}；请使用 codex、claude、opencode、cursor 或 antigravity"
            )))
        }
    };
    webui::run(webui::WebuiConfig {
        host,
        port: port as u16,
        default_provider,
        codex_dir: ctx.codex_dir.clone(),
        codex_dir_explicit: ctx.codex_dir_explicit,
        claude_dir: ctx.claude_dir.clone(),
        claude_dir_explicit: ctx.claude_dir_explicit,
        opencode_dir: ctx.opencode_dir.clone(),
        opencode_dir_explicit: ctx.opencode_dir_explicit,
        cursor_dir: ctx.cursor_dir.clone(),
        cursor_dir_explicit: ctx.cursor_dir_explicit,
        antigravity_dir: ctx.antigravity_dir.clone(),
        antigravity_dir_explicit: ctx.antigravity_dir_explicit,
        antigravity_app_dir: ctx.antigravity_app_dir.clone(),
        antigravity_app_dir_explicit: ctx.antigravity_app_dir_explicit,
        codex_sqlite_dir: ctx.codex_sqlite_dir.clone(),
        codex_sqlite_dir_explicit: ctx.codex_sqlite_dir_explicit,
    })?;
    Ok(())
}

fn collect_preview_events(
    provider: String,
    path: String,
    offset: usize,
    limit: Option<usize>,
    mode: PreviewMode,
) -> CliResult<Vec<cc_session_manager_lib::models::PreviewEvent>> {
    let mut raw_offset = offset;
    let mut selected = Vec::new();
    let mut conversation_reducer = rollout::ConversationDisplayReducer::default();
    let batch = 100usize;
    loop {
        let next_limit = match limit {
            Some(max) => {
                let remaining = max.saturating_sub(selected.len());
                if remaining == 0 {
                    break;
                }
                remaining.min(batch)
            }
            None => batch,
        };
        let events = rollout::preview_session_range(
            Some(provider.clone()),
            path.clone(),
            raw_offset,
            next_limit,
        )?;
        let fetched = events.len();
        if fetched == 0 {
            break;
        }
        for event in events {
            if mode == PreviewMode::All || preview_event_visible(&event, mode) {
                if mode == PreviewMode::All {
                    selected.push(event);
                } else {
                    conversation_reducer.push(event, &mut selected);
                }
                if limit.is_some_and(|max| selected.len() >= max) {
                    if let Some(max) = limit {
                        selected.truncate(max);
                    }
                    return Ok(selected);
                }
            }
        }
        raw_offset += fetched;
        if fetched < next_limit {
            break;
        }
    }
    if mode != PreviewMode::All {
        conversation_reducer.finish(&mut selected);
    }
    if let Some(max) = limit {
        selected.truncate(max);
    }
    Ok(selected)
}

fn parse_preview_format(args: &mut Vec<String>) -> CliResult<PreviewFormat> {
    let full = take_flag(args, "--full");
    let summary = take_flag(args, "--summary");
    let raw = take_flag(args, "--raw");
    let selected = [full, summary, raw].into_iter().filter(|v| *v).count();
    if selected > 1 {
        return Err(CliError::message(
            "--full、--summary、--raw 只能选择其中一种",
        ));
    }
    if summary {
        Ok(PreviewFormat::Summary)
    } else if raw {
        Ok(PreviewFormat::Raw)
    } else {
        Ok(PreviewFormat::Text)
    }
}

fn print_preview_events(
    events: &[cc_session_manager_lib::models::PreviewEvent],
    format: PreviewFormat,
) {
    match format {
        PreviewFormat::Summary => {
            for event in events {
                println!(
                    "{}\t{}\t{}\t{}",
                    event.index,
                    event.role,
                    event.kind,
                    event.text_summary.replace('\n', " ")
                );
            }
        }
        PreviewFormat::Raw => {
            for event in events {
                println!("{}", serde_json::to_string(&event.raw).unwrap_or_default());
            }
        }
        PreviewFormat::Text => {
            for (pos, event) in events.iter().enumerate() {
                if pos > 0 {
                    println!();
                }
                let timestamp = if event.timestamp.is_empty() {
                    "".to_string()
                } else {
                    format!(" {}", event.timestamp)
                };
                println!(
                    "----- event {} {} / {}{} -----",
                    event.index, event.role, event.kind, timestamp
                );
                let text = rollout::preview_event_text(event);
                if text.trim().is_empty() {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&event.raw).unwrap_or_default()
                    );
                } else {
                    println!("{text}");
                }
            }
        }
    }
}

fn preview_event_visible(
    event: &cc_session_manager_lib::models::PreviewEvent,
    mode: PreviewMode,
) -> bool {
    match mode {
        PreviewMode::Conversation => rollout::preview_event_is_conversation(event),
        PreviewMode::ConversationAndReasoning => {
            rollout::preview_event_is_conversation_or_reasoning(event)
        }
        PreviewMode::All => true,
    }
}

fn cmd_meta(ctx: &CliContext, mut args: Vec<String>) -> CliResult<()> {
    let id_arg = take_value(&mut args, "--id")?;
    let path_arg = take_value(&mut args, "--path")?.or_else(|| pop_command(&mut args));
    ensure_no_args(&args)?;
    let provider = concrete_provider(ctx)?;
    let path = resolve_session_rollout_arg(
        ctx,
        &provider,
        id_arg,
        path_arg,
        "meta 需要 rollout 路径或 --id",
    )?;
    let meta = rollout::preview_session_meta(Some(provider), path)?;
    output(ctx, &meta, |meta| {
        println!("id\t{}", meta.id.as_deref().unwrap_or(""));
        println!("cwd\t{}", meta.cwd.as_deref().unwrap_or(""));
        println!("timestamp\t{}", meta.timestamp.as_deref().unwrap_or(""));
        println!("source\t{}", meta.source.as_deref().unwrap_or(""));
        println!(
            "model_provider\t{}",
            meta.model_provider.as_deref().unwrap_or("")
        );
    })
}

fn cmd_resume_command(ctx: &CliContext, mut args: Vec<String>) -> CliResult<()> {
    let id = take_value(&mut args, "--id")?.or_else(|| pop_command(&mut args));
    ensure_no_args(&args)?;
    let id = required(id, "resume-command 需要 session id")?;
    let provider = concrete_provider(ctx)?;
    let found = load_sessions(ctx, provider.clone())?
        .into_iter()
        .find(|session| session.id == id);
    let command = match found {
        Some(session) => {
            if session.resume_command.trim().is_empty() && provider == "antigravity" {
                let reason = if sessions::session_is_subagent(&session) {
                    "Antigravity 子会话不支持独立命令行续聊"
                } else {
                    "Antigravity 桌面端会话不支持命令行续聊，请仅对 CLI 主会话使用 resume-command"
                };
                return Err(CliError::message(reason));
            }
            session.resume_command
        }
        None if provider == "antigravity" => {
            return Err(CliError::message(format!(
                "未找到 Antigravity 会话 {id}（或该会话无法命令行续聊）"
            )));
        }
        None => fs_ops::resume_command_text(Some(provider), id, None)?,
    };
    output(ctx, &command, |command| println!("{command}"))
}

fn cmd_convert(ctx: &CliContext, mut args: Vec<String>) -> CliResult<()> {
    let conversion_mode = parse_conversion_mode(take_value(&mut args, "--mode")?)?;
    let target_provider = take_value(&mut args, "--to")?;
    let id_arg = take_value(&mut args, "--id")?;
    let rollout_path = if id_arg.is_some() {
        let extra_path = take_value(&mut args, "--rollout-path")?
            .or_else(|| take_value(&mut args, "--path").ok().flatten());
        ensure_no_args(&args)?;
        let source_provider = concrete_provider(ctx)?;
        resolve_session_rollout_arg(
            ctx,
            &source_provider,
            id_arg,
            extra_path,
            "convert 需要会话路径或 --id",
        )?
    } else {
        let path = conversion_path_arg(&mut args)?;
        ensure_no_args(&args)?;
        path
    };
    let source_provider = concrete_provider(ctx)?;
    if source_provider == "opencode" {
        return Err(CliError::message(format!(
            "{} 会话暂不支持转换",
            source_provider
        )));
    }
    if let Some(target) = target_provider.as_deref() {
        if !matches!(target, "claude" | "codex") {
            return Err(CliError::message(format!(
                "--to 只支持 claude 或 codex，收到: {target}"
            )));
        }
    } else if matches!(source_provider.as_str(), "cursor" | "antigravity") {
        let label = if source_provider == "cursor" {
            "Cursor"
        } else {
            "Antigravity"
        };
        return Err(CliError::message(format!(
            "{label} 会话可以转到 Claude 或 Codex，请用 --to 指定目标"
        )));
    }
    let report = convert::convert_session_with_target(
        ctx.dirs(),
        source_provider,
        target_provider,
        rollout_path,
        conversion_mode,
        &ctx.family_lock,
    )?;
    output(ctx, &report, print_convert_report)
}

fn cmd_stats(ctx: &CliContext, mut args: Vec<String>) -> CliResult<()> {
    let Some(subcommand) = pop_command(&mut args) else {
        return Err(CliError::message("stats 需要子命令"));
    };
    let provider = ctx.provider.clone().unwrap_or_else(|| "all".to_string());
    let from_ts = take_i64(&mut args, "--from-ts")?;
    let to_ts = take_i64(&mut args, "--to-ts")?;
    let cwd_filter = take_values(&mut args, "--cwd")?;
    let include_archived = take_flag(&mut args, "--include-archived");

    match subcommand.as_str() {
        "kpi" => {
            ensure_no_args(&args)?;
            let data = stats::stats_kpi(
                Some(provider),
                ctx.dirs(),
                from_ts,
                to_ts,
                cwd_filter,
                include_archived,
            )?;
            output(ctx, &data, |data| {
                println!("sessions_total\t{}", data.sessions_total);
                println!("tokens_total\t{}", data.tokens_total);
                println!("active_projects\t{}", data.active_projects);
                println!("avg_tokens_per_session\t{:.2}", data.avg_tokens_per_session);
            })
        }
        "projects" => {
            let limit = take_usize(&mut args, "--limit")?.unwrap_or(20);
            ensure_no_args(&args)?;
            let data = stats::stats_by_project(
                Some(provider),
                ctx.dirs(),
                from_ts,
                to_ts,
                limit,
                cwd_filter,
                include_archived,
            )?;
            output(ctx, &data, |items| {
                println!("provider\tsessions\ttokens\tcwd");
                for item in items {
                    println!(
                        "{}\t{}\t{}\t{}",
                        item.provider.as_deref().unwrap_or(""),
                        item.sessions,
                        item.tokens,
                        item.cwd
                    );
                }
            })
        }
        "models" => {
            ensure_no_args(&args)?;
            let data = stats::stats_by_model(
                Some(provider),
                ctx.dirs(),
                from_ts,
                to_ts,
                cwd_filter,
                include_archived,
            )?;
            output(ctx, &data, |items| {
                println!("provider\tsessions\ttokens\tmodel\treasoning_effort");
                for item in items {
                    println!(
                        "{}\t{}\t{}\t{}\t{}",
                        item.provider.as_deref().unwrap_or(""),
                        item.sessions,
                        item.tokens,
                        item.model,
                        item.reasoning_effort.as_deref().unwrap_or("")
                    );
                }
            })
        }
        "timeseries" => {
            let bucket = take_value(&mut args, "--bucket")?.unwrap_or_else(|| "day".to_string());
            ensure_no_args(&args)?;
            let data = stats::stats_timeseries(
                Some(provider),
                ctx.dirs(),
                from_ts,
                to_ts,
                bucket,
                cwd_filter,
                include_archived,
            )?;
            output(ctx, &data, |items| {
                println!("bucket_start\tsessions\ttokens");
                for item in items {
                    println!("{}\t{}\t{}", item.bucket_start, item.sessions, item.tokens);
                }
            })
        }
        "heatmap" => {
            ensure_no_args(&args)?;
            let data = stats::stats_heatmap(
                Some(provider),
                ctx.dirs(),
                from_ts,
                to_ts,
                cwd_filter,
                include_archived,
            )?;
            output(ctx, &data, |grid| {
                for row in grid {
                    println!(
                        "{}",
                        row.iter()
                            .map(u32::to_string)
                            .collect::<Vec<_>>()
                            .join("\t")
                    );
                }
            })
        }
        other => Err(CliError::message(format!("未知 stats 子命令: {other}"))),
    }
}

fn reject_readonly_antigravity(ctx: &CliContext, action: &str) -> CliResult<()> {
    if matches!(ctx.provider.as_deref(), Some("antigravity")) {
        return Err(CliError::message(format!(
            "Antigravity 会话当前仅支持只读查看，暂不支持{action}"
        )));
    }
    Ok(())
}

fn cmd_backup(ctx: &CliContext, mut args: Vec<String>) -> CliResult<()> {
    reject_readonly_antigravity(ctx, "备份")?;
    let Some(subcommand) = pop_command(&mut args) else {
        return Err(CliError::message("backup 需要子命令"));
    };
    match subcommand.as_str() {
        "create" => {
            let backup_dir = backup_dir_or_default(&mut args)?;
            let ids = require_ids(&mut args)?;
            let name = take_value(&mut args, "--name")?;
            let note = take_value(&mut args, "--note")?;
            ensure_no_args(&args)?;
            let summary = backup::create_backup_with_dirs(
                Some(concrete_provider(ctx)?),
                ctx.dirs(),
                backup_dir,
                ids,
                None,
                name,
                note,
            )?;
            output(ctx, &summary, print_backup_summary)
        }
        "list" => {
            let backup_dir = backup_dir_or_default(&mut args)?;
            ensure_no_args(&args)?;
            let summaries = backup::list_backups(backup_dir, Some(concrete_provider(ctx)?))?;
            output(ctx, &summaries, print_backup_summaries)
        }
        "open" => {
            let backup_path = backup_path_arg(&mut args)?;
            ensure_no_args(&args)?;
            let backup_root = explicit_backup_root(&backup_path)?;
            let detail = backup::open_backup(backup_root, backup_path)?;
            output(ctx, &detail, |detail| {
                print_backup_summary(&detail.summary);
                println!("sessions");
                for session in &detail.manifest.sessions {
                    println!(
                        "{}\t{}\t{}\thistory={}\t{}",
                        session.provider.as_deref().unwrap_or(""),
                        session.id,
                        session.bytes_rollout,
                        session.history_rows,
                        session.title
                    );
                }
            })
        }
        "verify" => {
            let backup_path = backup_path_arg(&mut args)?;
            ensure_no_args(&args)?;
            let backup_root = explicit_backup_root(&backup_path)?;
            let report = backup::verify_backup(backup_root, backup_path)?;
            output(ctx, &report, |report| {
                println!("all_ok\t{}", report.all_ok);
                for item in &report.items {
                    println!(
                        "{}\t{}\tmissing={}",
                        item.id,
                        if item.ok { "ok" } else { "bad" },
                        item.missing
                    );
                }
            })
        }
        "delete" => {
            let backup_path = backup_path_arg(&mut args)?;
            ensure_no_args(&args)?;
            let backup_root = explicit_backup_root(&backup_path)?;
            backup::delete_backup(backup_root, backup_path.clone())?;
            output(ctx, &backup_path, |path| println!("deleted\t{path}"))
        }
        "restore" => {
            let backup_path = backup_path_arg(&mut args)?;
            let id = required(take_value(&mut args, "--id")?, "restore 需要 --id")?;
            let overwrite = take_flag(&mut args, "--overwrite");
            ensure_no_args(&args)?;
            let backup_root = explicit_backup_root(&backup_path)?;
            let result = backup::restore_session_with_lock(
                Some(concrete_provider(ctx)?),
                backup_root,
                backup_path,
                ctx.dirs(),
                id,
                None,
                overwrite,
                &ctx.family_lock,
            )?;
            output(ctx, &result, |result| {
                println!(
                    "{}\tok={}\thistory_appended={}",
                    result.id, result.ok, result.history_appended
                );
                if let Some(error) = &result.error {
                    println!("error\t{error}");
                }
            })
        }
        "restore-all" => {
            let backup_path = backup_path_arg(&mut args)?;
            let overwrite = take_flag(&mut args, "--overwrite");
            ensure_no_args(&args)?;
            let backup_root = explicit_backup_root(&backup_path)?;
            let results = backup::restore_all_with_lock(
                Some(concrete_provider(ctx)?),
                backup_root,
                backup_path,
                ctx.dirs(),
                overwrite,
                &ctx.family_lock,
            )?;
            output(ctx, &results, |items| {
                for item in items {
                    println!(
                        "{}\tok={}\thistory_appended={}",
                        item.id, item.ok, item.history_appended
                    );
                    if let Some(error) = &item.error {
                        println!("{}\terror={}", item.id, error);
                    }
                }
            })
        }
        other => Err(CliError::message(format!("未知 backup 子命令: {other}"))),
    }
}

fn cmd_bundle(ctx: &CliContext, mut args: Vec<String>) -> CliResult<()> {
    reject_readonly_antigravity(ctx, "导入导出")?;
    let Some(subcommand) = pop_command(&mut args) else {
        return Err(CliError::message("bundle 需要子命令"));
    };
    match subcommand.as_str() {
        "export" => {
            let out_dir = required(take_value(&mut args, "--out-dir")?, "export 需要 --out-dir")?;
            let rollout_paths = take_values(&mut args, "--rollout-path")?;
            let ids = require_ids(&mut args)?;
            let machine_label = take_value(&mut args, "--machine-label")?;
            let export_group = take_value(&mut args, "--export-group")?;
            ensure_no_args(&args)?;
            let targets = if rollout_paths.is_empty() {
                None
            } else {
                if rollout_paths.len() != ids.len() {
                    return Err(CliError::message(format!(
                        "--rollout-path 数量必须与 --id 一致: ids={} rollout_paths={}",
                        ids.len(),
                        rollout_paths.len()
                    )));
                }
                Some(
                    ids.iter()
                        .cloned()
                        .zip(rollout_paths)
                        .map(|(id, rollout_path)| BundleExportTarget {
                            id,
                            rollout_path: Some(rollout_path),
                        })
                        .collect(),
                )
            };
            let reports = bundle::export_session_bundles_with_dirs(
                Some(concrete_provider(ctx)?),
                ctx.dirs(),
                out_dir,
                ids,
                targets,
                machine_label,
                export_group,
            )?;
            output(ctx, &reports, print_export_reports)
        }
        "export-all" => {
            let out_dir = required(
                take_value(&mut args, "--out-dir")?,
                "export-all 需要 --out-dir",
            )?;
            let machine_label = take_value(&mut args, "--machine-label")?;
            let export_group = take_value(&mut args, "--export-group")?;
            let active_only = take_flag(&mut args, "--active-only");
            ensure_no_args(&args)?;
            let reports = bundle::export_all_bundles_with_dirs(
                Some(concrete_provider(ctx)?),
                ctx.dirs(),
                out_dir,
                machine_label,
                export_group,
                active_only,
            )?;
            output(ctx, &reports, print_export_reports)
        }
        "list" => {
            let src_dir = required(take_value(&mut args, "--src-dir")?, "list 需要 --src-dir")?;
            ensure_no_args(&args)?;
            let items = bundle::list_bundles(src_dir, Some(concrete_provider(ctx)?))?;
            output(ctx, &items, print_bundle_items)
        }
        "verify" => {
            let src_dir = required(take_value(&mut args, "--src-dir")?, "verify 需要 --src-dir")?;
            ensure_no_args(&args)?;
            let items = bundle::verify_bundles(src_dir, Some(concrete_provider(ctx)?))?;
            output(ctx, &items, print_bundle_items)
        }
        "import" => {
            let src_dir = required(take_value(&mut args, "--src-dir")?, "import 需要 --src-dir")?;
            let mode = parse_import_mode(take_value(&mut args, "--mode")?)?;
            let make_visible = take_flag(&mut args, "--make-visible");
            let strict = take_flag(&mut args, "--strict");
            ensure_no_args(&args)?;
            let reports = bundle::import_session_bundles_with_lock(
                Some(concrete_provider(ctx)?),
                src_dir,
                ctx.dirs(),
                mode,
                make_visible,
                strict,
                Vec::new(),
                None,
                &ctx.family_lock,
            )?;
            output(ctx, &reports, |reports| {
                for report in reports {
                    println!(
                        "{}\tok={}\tverified={}\t{}",
                        report.session_id,
                        report.ok,
                        report.verified,
                        report.skipped_reason.as_deref().unwrap_or("")
                    );
                    if let Some(error) = &report.error {
                        println!("{}\terror={}", report.session_id, error);
                    }
                }
            })
        }
        "pack" => {
            let src_dir = required(take_value(&mut args, "--src-dir")?, "pack 需要 --src-dir")?;
            let zip_path = required(take_value(&mut args, "--zip-path")?, "pack 需要 --zip-path")?;
            ensure_no_args(&args)?;
            let report = bundle::pack_bundles_zip(src_dir, zip_path)?;
            output(ctx, &report, |report| {
                println!(
                    "{}\tfiles={}\tbytes={}",
                    report.path, report.files, report.bytes
                );
            })
        }
        "unpack" => {
            let zip_path = required(
                take_value(&mut args, "--zip-path")?,
                "unpack 需要 --zip-path",
            )?;
            let dst_dir = required(take_value(&mut args, "--dst-dir")?, "unpack 需要 --dst-dir")?;
            ensure_no_args(&args)?;
            let report = bundle::unpack_zip(zip_path, dst_dir)?;
            output(ctx, &report, |report| {
                println!(
                    "{}\tfiles={}\tbytes={}",
                    report.path, report.files, report.bytes
                );
            })
        }
        other => Err(CliError::message(format!("未知 bundle 子命令: {other}"))),
    }
}

fn cmd_repair(ctx: &CliContext, mut args: Vec<String>) -> CliResult<()> {
    reject_readonly_antigravity(ctx, "修复")?;
    let Some(subcommand) = pop_command(&mut args) else {
        return Err(CliError::message("repair 需要子命令"));
    };
    match subcommand.as_str() {
        "provider-info" => {
            ensure_no_args(&args)?;
            let info = repair::get_provider_info(ctx.codex_dir.clone())?;
            output(ctx, &info, |info| {
                println!("current\t{}", info.current.as_deref().unwrap_or(""));
                println!("is_explicit\t{}", info.is_explicit);
                println!("config_path\t{}", info.config_path);
                println!("exists\t{}", info.exists);
            })
        }
        "project-configs" => {
            let fix = take_flag(&mut args, "--fix");
            let dry_run = take_flag(&mut args, "--dry-run");
            ensure_no_args(&args)?;
            if fix {
                let report = repair::repair_project_configs(ctx.codex_dir.clone(), dry_run)?;
                output(ctx, &report, |report| {
                    println!("scanned_projects\t{}", report.scanned_projects);
                    println!("config_files\t{}", report.config_files);
                    println!("issue_count\t{}", report.issue_count);
                    println!("repaired_count\t{}", report.repaired_count);
                    println!("dry_run\t{}", report.dry_run);
                    for item in &report.items {
                        println!(
                            "fixed\t{}\told={}\tnew={}\tchanged={}",
                            item.config_path,
                            item.old_default_wait_timeout_ms
                                .map(|v| v.to_string())
                                .unwrap_or_else(|| "(missing)".to_string()),
                            item.new_default_wait_timeout_ms,
                            item.changed
                        );
                    }
                    for error in &report.errors {
                        println!("error\t{error}");
                    }
                })
            } else {
                let report = repair::diagnose_project_configs(ctx.codex_dir.clone())?;
                output(ctx, &report, |report| {
                    println!("scanned_projects\t{}", report.scanned_projects);
                    println!("config_files\t{}", report.config_files);
                    println!("issue_count\t{}", report.issue_count);
                    println!("repairable_count\t{}", report.repairable_count);
                    for issue in &report.issues {
                        println!(
                            "issue\t{}\tsessions={}\trepairable={}\t{}",
                            issue.config_path, issue.session_count, issue.repairable, issue.message
                        );
                    }
                })
            }
        }
        "diagnose" => {
            ensure_no_args(&args)?;
            let report = repair::diagnose_codex_state(ctx.codex_dir.clone())?;
            output(ctx, &report, |report| {
                println!("rollout_count\t{}", report.rollout_count);
                println!("archived_rollout_count\t{}", report.archived_rollout_count);
                println!("index_count\t{}", report.index_count);
                println!("threads_count\t{}", report.threads_count);
                println!("threads_active_count\t{}", report.threads_active_count);
                println!("threads_archived_count\t{}", report.threads_archived_count);
                println!("missing_in_index\t{}", report.missing_in_index.len());
                println!("missing_in_threads\t{}", report.missing_in_threads.len());
                println!("orphan_in_index\t{}", report.orphan_in_index.len());
                println!("orphan_in_threads\t{}", report.orphan_in_threads.len());
                println!("orphan_subagent_count\t{}", report.orphan_subagent_count);
                println!(
                    "provider_mismatched_families\t{}",
                    report.provider_mismatched_families
                );
            })
        }
        "index" => {
            let dry_run = take_flag(&mut args, "--dry-run");
            ensure_no_args(&args)?;
            let report = repair::repair_session_index(ctx.codex_dir.clone(), dry_run)?;
            output(ctx, &report, |report| {
                println!(
                    "scanned={}\twritten={}\tsalvaged={}\tdry_run={}",
                    report.scanned, report.written, report.salvaged, report.dry_run
                );
                for error in &report.errors {
                    println!("error\t{error}");
                }
            })
        }
        "threads" => {
            let dry_run = take_flag(&mut args, "--dry-run");
            ensure_no_args(&args)?;
            let report = repair::rebuild_threads_table(ctx.codex_dir.clone(), dry_run)?;
            output(ctx, &report, |report| {
                println!(
                    "scanned={}\tupserted={}\tskipped={}\tdry_run={}",
                    report.scanned, report.upserted, report.skipped, report.dry_run
                );
                for error in &report.errors {
                    println!("error\t{error}");
                }
            })
        }
        "prune" => {
            let prune_index = take_flag(&mut args, "--index");
            let prune_threads = take_flag(&mut args, "--threads");
            let prune_family = take_flag(&mut args, "--family");
            let prune_subagents = take_flag(&mut args, "--subagents");
            let dry_run = take_flag(&mut args, "--dry-run");
            ensure_no_args(&args)?;
            if !prune_index && !prune_threads && !prune_family && !prune_subagents {
                return Err(CliError::message(
                    "prune 需要显式指定 --index、--threads、--family 或 --subagents",
                ));
            }
            let report = repair::prune_orphan_entries_with_lock(
                ctx.codex_dir.clone(),
                prune_index,
                prune_threads,
                prune_family,
                prune_subagents,
                dry_run,
                &ctx.family_lock,
            )?;
            output(ctx, &report, |report| {
                println!(
                    "index_removed={}\tthreads_removed={}\tsubagents_removed={}\tfamily_branches_removed={}\tfamilies_removed={}\tfamilies_recovered={}\tfamilies_normalized={}\tfamilies_skipped={}\tdesktop_restart_required={}\tdry_run={}",
                    report.index_removed,
                    report.threads_removed,
                    report.subagents_removed,
                    report.family_branches_removed,
                    report.families_removed,
                    report.families_recovered,
                    report.families_normalized,
                    report.families_skipped.len(),
                    report.desktop_restart_required,
                    report.dry_run
                );
                for family_id in &report.families_skipped {
                    println!("family_skipped\t{family_id}");
                }
            })
        }
        "cursor-residue" => {
            let prune = take_flag(&mut args, "--prune");
            let kinds = take_value(&mut args, "--kinds")?;
            let dry_run = take_flag(&mut args, "--dry-run");
            ensure_no_args(&args)?;
            if !prune {
                let report = cc_session_manager_lib::cursor_mutate::diagnose_residue(&ctx.dirs())?;
                return output(ctx, &report, |report| {
                    println!("database\t{}", report.database_path);
                    println!(
                        "headers\t{}\tvisible\t{}",
                        report.header_rows, report.visible_sessions
                    );
                    for group in &report.groups {
                        println!(
                            "{}\t会话 {}\t行 {}\t字节 {}\t破坏性 {}\t{}",
                            group.kind,
                            group.sessions,
                            group.rows,
                            group.bytes,
                            group.destructive,
                            group.label
                        );
                    }
                });
            }
            let kinds = kinds
                .map(|value| {
                    value
                        .split(',')
                        .map(str::trim)
                        .filter(|kind| !kind.is_empty())
                        .map(str::to_string)
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            let report =
                cc_session_manager_lib::cursor_mutate::prune_residue(&ctx.dirs(), &kinds, dry_run)?;
            output(ctx, &report, |report| {
                println!("dry_run\t{}", report.dry_run);
                println!("removed_headers\t{}", report.removed_header_rows);
                println!("removed_rows\t{}", report.removed_kv_rows);
                println!("freed_bytes\t{}", report.freed_bytes);
                if report.blob_scan_errors > 0 {
                    println!("blob_scan_errors\t{}", report.blob_scan_errors);
                }
            })
        }
        "claude-history" => {
            let prune = take_flag(&mut args, "--prune");
            let dry_run = take_flag(&mut args, "--dry-run");
            ensure_no_args(&args)?;
            if prune {
                let report = repair::prune_claude_history_orphans(ctx.claude_dir.clone(), dry_run)?;
                output(ctx, &report, |report| {
                    println!(
                        "removed_rows={}\tdry_run={}\thistory_path={}",
                        report.removed_rows, report.dry_run, report.history_path
                    );
                    for id in &report.orphan_session_ids {
                        println!("orphan_session_id\t{id}");
                    }
                })
            } else {
                let report = repair::diagnose_claude_history_orphans(ctx.claude_dir.clone())?;
                output(ctx, &report, |report| {
                    println!("history_path\t{}", report.history_path);
                    println!("session_count\t{}", report.session_count);
                    println!("history_rows\t{}", report.history_rows);
                    println!("linked_rows\t{}", report.linked_rows);
                    println!("orphan_rows\t{}", report.orphan_rows);
                    println!("untracked_rows\t{}", report.untracked_rows);
                    for id in &report.orphan_session_ids {
                        println!("orphan_session_id\t{id}");
                    }
                })
            }
        }
        "claude-gui" => {
            let fix = take_flag(&mut args, "--fix");
            let dry_run = take_flag(&mut args, "--dry-run");
            ensure_no_args(&args)?;
            if fix {
                let report =
                    repair::repair_claude_gui_visibility(ctx.claude_dir.clone(), dry_run, None)?;
                output(ctx, &report, |report| {
                    println!(
                        "fixed={}\tskipped={}\tdry_run={}",
                        report.fixed, report.skipped, report.dry_run
                    );
                    for id in &report.fixed_session_ids {
                        println!("fixed_session_id\t{id}");
                    }
                    for error in &report.errors {
                        println!("error\t{error}");
                    }
                })
            } else {
                let report = repair::diagnose_claude_gui_visibility(ctx.claude_dir.clone())?;
                output(ctx, &report, |report| {
                    println!("projects_root\t{}", report.projects_root);
                    println!("scanned_sessions\t{}", report.scanned_sessions);
                    println!("visible_sessions\t{}", report.visible_sessions);
                    println!("sidechain_sessions\t{}", report.sidechain_sessions);
                    println!("empty_sessions\t{}", report.empty_sessions);
                    println!("unfixable_sessions\t{}", report.unfixable_sessions);
                    println!("invisible_fixable\t{}", report.issues.len());
                    for issue in &report.issues {
                        println!(
                            "issue\t{}\t{}\t{}",
                            issue.session_id, issue.project_dir, issue.proposed_title
                        );
                    }
                })
            }
        }
        "clone" => {
            let id = required(take_value(&mut args, "--id")?, "clone 需要 --id")?;
            let target_provider = take_value(&mut args, "--target-provider")?;
            let strategy = parse_switch_strategy(take_value(&mut args, "--strategy")?)?;
            let dry_run = take_flag(&mut args, "--dry-run");
            ensure_no_args(&args)?;
            let report = repair::clone_session_for_provider_with_lock(
                ctx.codex_dir.clone(),
                id,
                target_provider,
                strategy,
                dry_run,
                &ctx.family_lock,
            )?;
            output(ctx, &report, |report| {
                println!(
                    "{}\tok={}\tnew_id={}\t{}",
                    report.source_id,
                    report.ok,
                    report.new_id.as_deref().unwrap_or(""),
                    report.skipped_reason.as_deref().unwrap_or("")
                );
                if let Some(error) = &report.error {
                    println!("error\t{error}");
                }
            })
        }
        "batch-clone" => {
            let strategy = parse_switch_strategy(take_value(&mut args, "--strategy")?)?;
            let dry_run = take_flag(&mut args, "--dry-run");
            ensure_no_args(&args)?;
            let reports = repair::batch_clone_for_current_provider_with_lock(
                ctx.codex_dir.clone(),
                strategy,
                dry_run,
                &ctx.family_lock,
            )?;
            output(ctx, &reports, |reports| {
                for report in reports {
                    println!(
                        "{}\tok={}\tnew_id={}\t{}",
                        report.source_id,
                        report.ok,
                        report.new_id.as_deref().unwrap_or(""),
                        report.skipped_reason.as_deref().unwrap_or("")
                    );
                    if let Some(error) = &report.error {
                        println!("{}\terror={}", report.source_id, error);
                    }
                }
            })
        }
        "fork" => {
            let id = required(take_value(&mut args, "--id")?, "fork 需要 --id")?;
            let rollout_path = required(
                take_value(&mut args, "--rollout-path")?,
                "fork 需要 --rollout-path",
            )?;
            let event_index = required(
                take_usize(&mut args, "--event-index")?,
                "fork 需要 --event-index",
            )?;
            ensure_no_args(&args)?;
            let report = repair::fork_session_at_event_with_lock(
                ctx.codex_dir.clone(),
                id,
                rollout_path,
                event_index,
                &ctx.family_lock,
            )?;
            output(ctx, &report, |report| {
                println!(
                    "{}\tnew_id={}\tline={}\t{}",
                    report.source_id, report.new_id, report.event_index, report.cut_summary
                );
            })
        }
        other => Err(CliError::message(format!("未知 repair 子命令: {other}"))),
    }
}

fn cmd_family(ctx: &CliContext, mut args: Vec<String>) -> CliResult<()> {
    reject_readonly_antigravity(ctx, "分支管理")?;
    let Some(subcommand) = pop_command(&mut args) else {
        return Err(CliError::message("family 需要子命令"));
    };
    match subcommand.as_str() {
        "store" => {
            ensure_no_args(&args)?;
            let store =
                family::get_family_store_with_lock(ctx.codex_dir.clone(), &ctx.family_lock)?;
            output(ctx, &store, |store| {
                println!("families\t{}", store.families.len());
                println!("branches\t{}", store.index.len());
            })
        }
        "verify" => {
            ensure_no_args(&args)?;
            let report =
                family::verify_family_integrity_with_lock(ctx.codex_dir.clone(), &ctx.family_lock)?;
            output(ctx, &report, |report| {
                println!("all_ok\t{}", report.all_ok);
                for item in &report.items {
                    println!(
                        "{}\t{}\t{}",
                        item.family_id,
                        item.branch_id,
                        if item.ok { "ok" } else { "bad" }
                    );
                }
            })
        }
        "overlay" => {
            ensure_no_args(&args)?;
            let overlay = family::get_session_family_overlay_with_lock(
                ctx.codex_dir.clone(),
                &ctx.family_lock,
            )?;
            output(ctx, &overlay, |items| {
                println!("session_id\tprovider\tfamily_id\tbranches\tactive\tclone_state");
                for item in items {
                    println!(
                        "{}\t{}\t{}\t{}\t{}\t{}",
                        item.session_id,
                        item.provider.as_deref().unwrap_or(""),
                        item.family_id.as_deref().unwrap_or(""),
                        item.branch_count,
                        item.is_active_branch,
                        item.clone_state
                    );
                }
            })
        }
        "rollback" => {
            let family_id = required(
                take_value(&mut args, "--family-id")?,
                "rollback 需要 --family-id",
            )?;
            let branch_id = required(
                take_value(&mut args, "--branch-id")?,
                "rollback 需要 --branch-id",
            )?;
            ensure_no_args(&args)?;
            repair::rollback_family_active_with_lock(
                ctx.codex_dir.clone(),
                family_id.clone(),
                branch_id.clone(),
                &ctx.family_lock,
            )?;
            output(ctx, &(family_id, branch_id), |(family_id, branch_id)| {
                println!("active\t{}\t{}", family_id, branch_id);
            })
        }
        "delete-branch" => {
            let family_id = required(
                take_value(&mut args, "--family-id")?,
                "delete-branch 需要 --family-id",
            )?;
            let branch_id = required(
                take_value(&mut args, "--branch-id")?,
                "delete-branch 需要 --branch-id",
            )?;
            ensure_no_args(&args)?;
            let result = repair::delete_family_branch_with_lock(
                ctx.codex_dir.clone(),
                family_id,
                branch_id,
                &ctx.family_lock,
            )?;
            output(ctx, &result, |result| {
                println!("{}\tok={}", result.id, result.ok);
                if result.ok && result.desktop_restart_required {
                    println!("desktop_restart_required\ttrue");
                }
                if let Some(error) = &result.error {
                    println!("error\t{error}");
                }
            })
        }
        "sync-states" => {
            let family_id = required(
                take_value(&mut args, "--family-id")?,
                "sync-states 需要 --family-id",
            )?;
            ensure_no_args(&args)?;
            let states = repair::get_family_branch_sync_states_with_lock(
                ctx.codex_dir.clone(),
                family_id,
                &ctx.family_lock,
            )?;
            output(ctx, &states, |states| {
                println!("branch_id\trelation\tto_active\tto_branch\terror");
                for state in states {
                    println!(
                        "{}\t{}\t{}\t{}\t{}",
                        state.branch_id,
                        state.relation,
                        state.appendable_lines_to_active,
                        state.appendable_lines_to_branch,
                        state.error.as_deref().unwrap_or("")
                    );
                }
            })
        }
        "sync-into-active" => {
            let family_id = required(
                take_value(&mut args, "--family-id")?,
                "sync-into-active 需要 --family-id",
            )?;
            let source_branch_id = required(
                take_value(&mut args, "--source-branch-id")?,
                "sync-into-active 需要 --source-branch-id",
            )?;
            ensure_no_args(&args)?;
            let report = repair::sync_branch_into_active_with_lock(
                ctx.codex_dir.clone(),
                family_id,
                source_branch_id,
                &ctx.family_lock,
            )?;
            output(ctx, &report, |report| {
                println!(
                    "active={}\tsource={}\tappended={}\ttotal={}",
                    report.active_id, report.source_id, report.appended_lines, report.total_lines
                );
            })
        }
        "sync-active-into" => {
            let family_id = required(
                take_value(&mut args, "--family-id")?,
                "sync-active-into 需要 --family-id",
            )?;
            let target_branch_id = required(
                take_value(&mut args, "--target-branch-id")?,
                "sync-active-into 需要 --target-branch-id",
            )?;
            ensure_no_args(&args)?;
            let report = repair::sync_active_into_branch_with_lock(
                ctx.codex_dir.clone(),
                family_id,
                target_branch_id,
                &ctx.family_lock,
            )?;
            output(ctx, &report, |report| {
                println!(
                    "source={}\ttarget={}\tappended={}\ttotal={}",
                    report.source_id, report.target_id, report.appended_lines, report.total_lines
                );
            })
        }
        other => Err(CliError::message(format!("未知 family 子命令: {other}"))),
    }
}

fn cmd_settings(ctx: &CliContext, mut args: Vec<String>) -> CliResult<()> {
    let Some(subcommand) = pop_command(&mut args) else {
        return Err(CliError::message("settings 需要子命令"));
    };
    match subcommand.as_str() {
        "defaults" => {
            ensure_no_args(&args)?;
            let defaults = Settings::default();
            output(ctx, &defaults, |settings| {
                println!("codex_dir\t{}", settings.codex_dir);
                println!("codex_sqlite_dir\t{}", settings.codex_sqlite_dir);
                println!("claude_dir\t{}", settings.claude_dir);
                println!("opencode_dir\t{}", settings.opencode_dir);
                println!("cursor_dir\t{}", settings.cursor_dir);
                println!("antigravity_dir\t{}", settings.antigravity_dir);
                println!("antigravity_app_dir\t{}", settings.antigravity_app_dir);
                println!("backup_dir\t{}", settings.backup_dir);
                println!("refresh_interval_ms\t{}", settings.refresh_interval_ms);
            })
        }
        "read" => {
            let file = required(take_value(&mut args, "--file")?, "read 需要 --file")?;
            ensure_no_args(&args)?;
            let settings = settings::read_settings_file(Path::new(&file))?;
            output(ctx, &settings, |settings| {
                println!("codex_dir\t{}", settings.codex_dir);
                println!("codex_sqlite_dir\t{}", settings.codex_sqlite_dir);
                println!("claude_dir\t{}", settings.claude_dir);
                println!("opencode_dir\t{}", settings.opencode_dir);
                println!("cursor_dir\t{}", settings.cursor_dir);
                println!("antigravity_dir\t{}", settings.antigravity_dir);
                println!("antigravity_app_dir\t{}", settings.antigravity_app_dir);
                println!("backup_dir\t{}", settings.backup_dir);
                println!("refresh_interval_ms\t{}", settings.refresh_interval_ms);
            })
        }
        "validate" => {
            ensure_no_args(&args)?;
            let codex_sqlite =
                (!ctx.codex_sqlite_dir.trim().is_empty()).then(|| ctx.codex_sqlite_dir.clone());
            let codex = settings::validate_codex_dir(ctx.codex_dir.clone(), codex_sqlite)?;
            let claude = settings::validate_claude_dir(ctx.claude_dir.clone())?;
            let opencode = settings::validate_opencode_dir(ctx.opencode_dir.clone())?;
            let cursor = settings::validate_cursor_dir(ctx.cursor_dir.clone())?;
            let antigravity = settings::validate_antigravity_dir(ctx.antigravity_dir.clone())?;
            let antigravity_app_path =
                antigravity_sessions::resolve_app_dir(&ctx.antigravity_app_dir);
            let antigravity_app = settings::validate_antigravity_dir(
                antigravity_app_path.to_string_lossy().into_owned(),
            )?;
            let report = HashMap::from([
                ("codex", serde_json::to_value(codex)?),
                ("claude", serde_json::to_value(claude)?),
                ("opencode", serde_json::to_value(opencode)?),
                ("cursor", serde_json::to_value(cursor)?),
                ("antigravity", serde_json::to_value(antigravity)?),
                ("antigravity_app", serde_json::to_value(antigravity_app)?),
            ]);
            output(ctx, &report, |report| {
                for (name, value) in report {
                    println!("{name}\t{value}");
                }
            })
        }
        other => Err(CliError::message(format!("未知 settings 子命令: {other}"))),
    }
}

/// `all` 只聚合本机确实装了的 Agent，缺一个不该让整条命令失败。
fn installed_providers(ctx: &CliContext) -> Vec<&'static str> {
    let mut providers = vec!["codex", "claude"];
    if Path::new(&ctx.opencode_dir).join("opencode.db").is_file() {
        providers.push("opencode");
    }
    let cursor_dir = PathBuf::from(&ctx.cursor_dir);
    if cc_session_manager_lib::cursor_sessions::state_db_path(&cursor_dir).is_file()
        || paths::cursor_agent_chats_dir(&paths::default_cursor_agent_dir()).is_dir()
    {
        providers.push("cursor");
    }
    let antigravity_dir = PathBuf::from(&ctx.antigravity_dir);
    let antigravity_app_dir = antigravity_sessions::resolve_app_dir(&ctx.antigravity_app_dir);
    if antigravity_sessions::has_store_data(&antigravity_dir)
        || antigravity_sessions::has_store_data(&antigravity_app_dir)
    {
        providers.push("antigravity");
    }
    providers
}

fn load_sessions(ctx: &CliContext, provider: String) -> CliResult<Vec<SessionSummary>> {
    match provider.as_str() {
        "codex" | "claude" | "opencode" | "cursor" | "antigravity" => Ok(
            sessions::list_sessions_with_dirs(Some(provider), ctx.dirs())?,
        ),
        "all" => {
            let mut list = Vec::new();
            for current in installed_providers(ctx) {
                list.extend(sessions::list_sessions_with_dirs(
                    Some(current.to_string()),
                    ctx.dirs(),
                )?);
            }
            list.sort_by(SessionSummary::compare_activity_desc);
            Ok(list)
        }
        other => Err(CliError::message(format!("不支持的 provider: {other}"))),
    }
}

fn load_sessions_with_full_tokens(
    ctx: &CliContext,
    provider: String,
) -> CliResult<Vec<SessionSummary>> {
    let dirs = ctx.dirs();
    match provider.as_str() {
        "antigravity" => Ok(antigravity_sessions::list_sessions_for_stats(
            &dirs.antigravity_path(),
            &dirs.antigravity_app_path(),
        )?),
        "all" => {
            let mut list = Vec::new();
            for current in installed_providers(ctx) {
                if current == "antigravity" {
                    list.extend(antigravity_sessions::list_sessions_for_stats(
                        &dirs.antigravity_path(),
                        &dirs.antigravity_app_path(),
                    )?);
                } else {
                    list.extend(sessions::list_sessions_with_dirs(
                        Some(current.to_string()),
                        dirs.clone(),
                    )?);
                }
            }
            list.sort_by(SessionSummary::compare_activity_desc);
            Ok(list)
        }
        _ => load_sessions(ctx, provider),
    }
}

fn resolve_session_rollout_arg(
    ctx: &CliContext,
    provider: &str,
    id_arg: Option<String>,
    path_arg: Option<String>,
    missing_message: &str,
) -> CliResult<String> {
    let (path, _) = resolve_session_with_summary(ctx, provider, id_arg, path_arg, missing_message)?;
    Ok(path)
}

fn resolve_session_with_summary(
    ctx: &CliContext,
    provider: &str,
    id_arg: Option<String>,
    path_arg: Option<String>,
    missing_message: &str,
) -> CliResult<(String, Option<SessionSummary>)> {
    if id_arg.is_some() && path_arg.is_some() {
        return Err(CliError::message("--id 与路径参数只能使用其中一个"));
    }
    if let Some(id) = id_arg {
        let sessions = load_sessions(ctx, provider.to_string())?;
        if let Some(exact) = sessions.iter().find(|s| s.id == id) {
            return Ok((exact.rollout_path.clone(), Some(exact.clone())));
        }
        let prefix_matches: Vec<&SessionSummary> =
            sessions.iter().filter(|s| s.id.starts_with(&id)).collect();
        return match prefix_matches.as_slice() {
            [only] => Ok((only.rollout_path.clone(), Some((*only).clone()))),
            [] => Err(CliError::message(format!("未找到会话 ID: {id}"))),
            _ => Err(CliError::message(format!(
                "会话 ID 前缀 {id} 匹配到 {} 条记录，请提供更长前缀",
                prefix_matches.len()
            ))),
        };
    }
    let path = required(path_arg, missing_message)?;
    let summary = load_sessions(ctx, provider.to_string())
        .ok()
        .and_then(|list| list.into_iter().find(|s| s.rollout_path == path));
    Ok((path, summary))
}

fn retain_session_scope(list: &mut Vec<SessionSummary>, scope: SessionScope) {
    list.retain(|session| match scope {
        SessionScope::Main => !sessions::session_is_subagent(session),
        SessionScope::Subagent => sessions::session_is_subagent(session),
    });
}

fn sort_sessions(list: &mut [SessionSummary], sort: SessionSort) {
    match sort {
        SessionSort::Time => {
            list.sort_by(SessionSummary::compare_activity_desc);
        }
        SessionSort::Size => {
            list.sort_by(|a, b| {
                a.tokens_used
                    .cmp(&b.tokens_used)
                    .then_with(|| a.rollout_bytes.cmp(&b.rollout_bytes))
                    .then_with(|| a.compare_activity_desc(b))
                    .then_with(|| a.id.cmp(&b.id))
            });
        }
    }
}

fn group_projects(list: Vec<SessionSummary>, include_archived: bool) -> Vec<ProjectGroup> {
    let mut groups: HashMap<String, ProjectGroup> = HashMap::new();
    for session in list {
        if !include_archived && session.archived {
            continue;
        }
        let entry = groups.entry(session.cwd.clone()).or_insert(ProjectGroup {
            cwd: session.cwd.clone(),
            cwd_display: session.cwd_display.clone(),
            sessions: Vec::new(),
            latest_updated_at: 0,
            latest_activity_at_ms: 0,
            total_tokens: 0,
        });
        entry.latest_updated_at = entry.latest_updated_at.max(session.updated_at);
        entry.latest_activity_at_ms = entry
            .latest_activity_at_ms
            .max(session.last_activity_at_ms());
        entry.total_tokens += session.tokens_used;
        entry.sessions.push(session);
    }
    let mut out: Vec<ProjectGroup> = groups.into_values().collect();
    out.sort_by_key(|group| std::cmp::Reverse(group.latest_activity_at_ms));
    out
}

fn session_provider(ctx: &CliContext) -> CliResult<String> {
    let provider = ctx.provider.clone().unwrap_or_else(|| "codex".to_string());
    match provider.as_str() {
        "codex" | "claude" | "opencode" | "cursor" | "antigravity" | "all" => Ok(provider),
        other => Err(CliError::message(format!("不支持的 provider: {other}"))),
    }
}

fn concrete_provider(ctx: &CliContext) -> CliResult<String> {
    let provider = session_provider(ctx)?;
    if provider == "all" {
        Err(CliError::message(
            "此命令只支持 --provider codex、claude、opencode、cursor 或 antigravity",
        ))
    } else {
        Ok(provider)
    }
}

fn backup_dir_or_default(args: &mut Vec<String>) -> CliResult<String> {
    Ok(take_value(args, "--backup-dir")?
        .unwrap_or_else(|| paths::default_backup_dir().to_string_lossy().into_owned()))
}

fn backup_path_arg(args: &mut Vec<String>) -> CliResult<String> {
    let path = take_value(args, "--backup-path")?.or_else(|| pop_command(args));
    required(path, "需要 --backup-path 或位置参数")
}

fn explicit_backup_root(path: &str) -> CliResult<String> {
    std::path::Path::new(path)
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .map(|parent| parent.to_string_lossy().into_owned())
        .ok_or_else(|| CliError::message(format!("备份路径缺少父目录: {path}")))
}

fn parse_switch_strategy(value: Option<String>) -> CliResult<SwitchStrategy> {
    match value.as_deref().unwrap_or("follow") {
        "continuous" => Ok(SwitchStrategy::Continuous),
        "scatter" => Ok(SwitchStrategy::Scatter),
        "follow" => Ok(SwitchStrategy::Follow),
        other => Err(CliError::message(format!(
            "不支持的 strategy: {other}，可用值: continuous, scatter, follow"
        ))),
    }
}

fn parse_session_sort(value: Option<String>) -> CliResult<SessionSort> {
    match value.as_deref().unwrap_or("time") {
        "time" => Ok(SessionSort::Time),
        "size" => Ok(SessionSort::Size),
        other => Err(CliError::message(format!(
            "不支持的 sort: {other}，可用值: time, size"
        ))),
    }
}

fn take_session_scope(args: &mut Vec<String>) -> SessionScope {
    if take_flag(args, "--subagent") || take_flag(args, "--subagents") {
        SessionScope::Subagent
    } else {
        SessionScope::Main
    }
}

fn parse_preview_mode(value: Option<String>) -> CliResult<PreviewMode> {
    match value.as_deref().unwrap_or("conversation") {
        "conversation" => Ok(PreviewMode::Conversation),
        "reasoning" | "conversation-and-reasoning" | "conversation_and_reasoning" => {
            Ok(PreviewMode::ConversationAndReasoning)
        }
        "all" => Ok(PreviewMode::All),
        other => Err(CliError::message(format!(
            "不支持的 preview mode: {other}，可用值: conversation, reasoning, all"
        ))),
    }
}

fn parse_import_mode(value: Option<String>) -> CliResult<ImportMode> {
    match value.as_deref().unwrap_or("skip") {
        "skip" => Ok(ImportMode::Skip),
        "overwrite" => Ok(ImportMode::Overwrite),
        "keep-local" | "keep_local" => Ok(ImportMode::KeepLocal),
        other => Err(CliError::message(format!(
            "不支持的 import mode: {other}，可用值: skip, overwrite, keep-local"
        ))),
    }
}

fn parse_conversion_mode(value: Option<String>) -> CliResult<Option<String>> {
    match value.as_deref() {
        None => Ok(None),
        Some("simple" | "native") => Ok(value),
        Some(other) => Err(CliError::message(format!(
            "不支持的 convert mode: {other}，可用值: simple, native"
        ))),
    }
}

fn conversion_path_arg(args: &mut Vec<String>) -> CliResult<String> {
    let rollout_path = take_value(args, "--rollout-path")?;
    let path_alias = take_value(args, "--path")?;
    if rollout_path.is_some() && path_alias.is_some() {
        return Err(CliError::message(
            "--rollout-path 与 --path 只能使用其中一个",
        ));
    }
    required(
        rollout_path.or(path_alias).or_else(|| pop_command(args)),
        "convert 需要会话 JSONL 路径",
    )
}

fn format_session_source_tag(session: &SessionSummary) -> String {
    if session.provider == "antigravity" {
        match session.source.as_deref() {
            Some("cli") => "[CLI]".to_string(),
            Some("app") => "[App]".to_string(),
            Some(src) if src.starts_with("parent:") => match session.agent_nickname.as_deref() {
                Some(name) if !name.trim().is_empty() => format!("[Sub:{name}]"),
                _ => "[Sub]".to_string(),
            },
            _ => "[App]".to_string(),
        }
    } else {
        session.source.as_deref().unwrap_or("-").to_string()
    }
}

fn print_sessions(sessions: &Vec<SessionSummary>) {
    println!(
        "activity_at\tprovider\tsource\tarchived\ttokens\tbytes\tsteps\tmodel\tid\tcwd\ttitle"
    );
    for session in sessions {
        println!(
            "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
            session.last_activity_at_ms() / 1000,
            session.provider,
            format_session_source_tag(session),
            session.archived,
            session.tokens_used,
            session.rollout_bytes,
            session.logs_count,
            session.model.as_deref().unwrap_or("-"),
            session.id,
            session.cwd,
            compact(&session.title, 80)
        );
    }
}

fn print_project_groups(groups: &Vec<ProjectGroup>) {
    println!("sessions\ttokens\tactivity_at\tcwd");
    for group in groups {
        println!(
            "{}\t{}\t{}\t{}",
            group.sessions.len(),
            group.total_tokens,
            group.latest_activity_at_ms / 1000,
            group.cwd
        );
    }
}

fn print_backup_summaries(items: &Vec<BackupSummary>) {
    println!("created_at\tprovider\tsessions\tbytes\tname\tpath");
    for item in items {
        println!(
            "{}\t{}\t{}\t{}\t{}\t{}",
            item.created_at,
            item.provider.as_deref().unwrap_or(""),
            item.sessions_count,
            item.total_bytes,
            item.name,
            item.path
        );
    }
}

fn print_backup_summary(summary: &BackupSummary) {
    println!("name\t{}", summary.name);
    println!("path\t{}", summary.path);
    println!("provider\t{}", summary.provider.as_deref().unwrap_or(""));
    println!("created_at\t{}", summary.created_at);
    println!("sessions_count\t{}", summary.sessions_count);
    println!("total_bytes\t{}", summary.total_bytes);
}

fn print_export_reports(reports: &Vec<cc_session_manager_lib::models::ExportReport>) {
    for report in reports {
        println!(
            "{}\tok={}\t{}",
            report.session_id,
            report.ok,
            report.bundle_path.as_deref().unwrap_or("")
        );
        if let Some(reason) = &report.skipped_reason {
            println!("{}\tskipped={}", report.session_id, reason);
        }
        if let Some(error) = &report.error {
            println!("{}\terror={}", report.session_id, error);
        }
    }
}

fn print_convert_report(report: &ConvertReport) {
    println!(
        "{} -> {}\tmode={}",
        report.source_provider,
        report.target_provider,
        report.conversion_mode.as_deref().unwrap_or("simple")
    );
    println!("new_id\t{}", report.new_id);
    println!("path\t{}", report.new_path);
    println!("messages\t{}", report.imported_messages);
    println!("resume\t{}", report.resume_command);
    if report.dropped_reasoning > 0 {
        println!("dropped_reasoning\t{}", report.dropped_reasoning);
    }
    if report.tool_notes > 0 {
        println!("tool_events\t{}", report.tool_notes);
    }
    for warning in &report.warnings {
        println!("warning\t{warning}");
    }
}

fn print_bundle_items(items: &Vec<BundleListItem>) {
    println!("verified\tprovider\tsession_id\tupdated_at\tbundle_dir");
    for item in items {
        println!(
            "{}\t{}\t{}\t{}\t{}",
            item.verified
                .map(|value| value.to_string())
                .unwrap_or_else(|| "".to_string()),
            item.manifest.provider.as_deref().unwrap_or(""),
            item.manifest.session_id,
            item.manifest.updated_at,
            item.bundle_dir
        );
    }
}

fn output<T: Serialize>(ctx: &CliContext, value: &T, text: impl FnOnce(&T)) -> CliResult<()> {
    if ctx.json {
        println!("{}", serde_json::to_string_pretty(value)?);
    } else {
        text(value);
    }
    Ok(())
}

fn compact(value: &str, max_chars: usize) -> String {
    let flat = value.replace(['\r', '\n'], " ");
    if flat.chars().count() <= max_chars {
        return flat;
    }
    let mut out = flat.chars().take(max_chars).collect::<String>();
    out.push_str("...");
    out
}

fn pop_command(args: &mut Vec<String>) -> Option<String> {
    if args.is_empty() {
        None
    } else {
        Some(args.remove(0))
    }
}

fn take_flag(args: &mut Vec<String>, flag: &str) -> bool {
    let mut found = false;
    while let Some(index) = args.iter().position(|arg| arg == flag) {
        args.remove(index);
        found = true;
    }
    found
}

fn take_value(args: &mut Vec<String>, name: &str) -> CliResult<Option<String>> {
    let Some(index) = args.iter().position(|arg| arg == name) else {
        return Ok(None);
    };
    if index + 1 >= args.len() {
        return Err(CliError::message(format!("{name} 需要一个值")));
    }
    let value = args.remove(index + 1);
    args.remove(index);
    Ok(Some(value))
}

fn take_values(args: &mut Vec<String>, name: &str) -> CliResult<Vec<String>> {
    let mut out = Vec::new();
    while let Some(value) = take_value(args, name)? {
        out.push(value);
    }
    Ok(out)
}

fn take_usize(args: &mut Vec<String>, name: &str) -> CliResult<Option<usize>> {
    take_value(args, name)?
        .map(|value| {
            value
                .parse::<usize>()
                .map_err(|_| CliError::message(format!("{name} 需要非负整数")))
        })
        .transpose()
}

fn take_i64(args: &mut Vec<String>, name: &str) -> CliResult<Option<i64>> {
    take_value(args, name)?
        .map(|value| {
            value
                .parse::<i64>()
                .map_err(|_| CliError::message(format!("{name} 需要整数时间戳")))
        })
        .transpose()
}

fn require_ids(args: &mut Vec<String>) -> CliResult<Vec<String>> {
    let mut ids = take_values(args, "--id")?;
    if ids.is_empty() {
        ids.extend(args.drain(..));
    }
    if ids.is_empty() {
        return Err(CliError::message("需要至少一个 --id 或位置参数 id"));
    }
    Ok(ids)
}

fn required<T>(value: Option<T>, message: &str) -> CliResult<T> {
    value.ok_or_else(|| CliError::message(message))
}

fn ensure_no_args(args: &[String]) -> CliResult<()> {
    if args.is_empty() {
        Ok(())
    } else {
        Err(CliError::message(format!(
            "无法识别的参数: {}",
            args.join(" ")
        )))
    }
}

#[allow(dead_code)]
fn normalize_path(value: String) -> String {
    PathBuf::from(value).to_string_lossy().into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_context(provider: &str) -> CliContext {
        CliContext {
            json: false,
            provider: Some(provider.into()),
            codex_dir: "codex".into(),
            codex_dir_explicit: false,
            claude_dir: "claude".into(),
            claude_dir_explicit: false,
            opencode_dir: "opencode".into(),
            opencode_dir_explicit: false,
            cursor_dir: "cursor".into(),
            cursor_dir_explicit: false,
            antigravity_dir: "antigravity".into(),
            antigravity_dir_explicit: false,
            antigravity_app_dir: String::new(),
            antigravity_app_dir_explicit: false,
            codex_sqlite_dir: String::new(),
            codex_sqlite_dir_explicit: false,
            family_lock: family::FamilyLock::default(),
        }
    }

    #[test]
    fn provider_sync_defaults_to_follow_and_preserves_explicit_strategies() {
        assert!(matches!(
            parse_switch_strategy(None).unwrap(),
            SwitchStrategy::Follow
        ));
        assert!(matches!(
            parse_switch_strategy(Some("continuous".into())).unwrap(),
            SwitchStrategy::Continuous
        ));
        assert!(matches!(
            parse_switch_strategy(Some("follow".into())).unwrap(),
            SwitchStrategy::Follow
        ));
    }

    #[test]
    fn session_commands_accept_opencode_provider() {
        let ctx = test_context("opencode");
        assert_eq!(session_provider(&ctx).unwrap(), "opencode");
        assert_eq!(concrete_provider(&ctx).unwrap(), "opencode");
    }

    #[test]
    fn antigravity_provider_is_accepted_for_viewing_and_rejected_for_write_subcommands() {
        let ctx = test_context("antigravity");
        assert_eq!(session_provider(&ctx).unwrap(), "antigravity");
        assert_eq!(concrete_provider(&ctx).unwrap(), "antigravity");
        assert!(reject_readonly_antigravity(&ctx, "备份").is_err());
        assert!(reject_readonly_antigravity(&ctx, "导入导出").is_err());
        assert!(reject_readonly_antigravity(&ctx, "修复").is_err());
        assert!(reject_readonly_antigravity(&ctx, "分支管理").is_err());
        assert!(reject_readonly_antigravity(&test_context("codex"), "备份").is_ok());
    }

    #[test]
    fn conversion_mode_defaults_to_simple_and_accepts_native() {
        assert_eq!(parse_conversion_mode(None).unwrap(), None);
        assert_eq!(
            parse_conversion_mode(Some("simple".into())).unwrap(),
            Some("simple".into())
        );
        assert_eq!(
            parse_conversion_mode(Some("native".into())).unwrap(),
            Some("native".into())
        );
        assert!(parse_conversion_mode(Some("lossless".into())).is_err());
    }

    #[test]
    fn conversion_path_accepts_position_and_named_aliases() {
        let mut positional = vec!["session.jsonl".into()];
        assert_eq!(
            conversion_path_arg(&mut positional).unwrap(),
            "session.jsonl"
        );
        assert!(positional.is_empty());

        let mut named = vec!["--rollout-path".into(), "rollout.jsonl".into()];
        assert_eq!(conversion_path_arg(&mut named).unwrap(), "rollout.jsonl");

        let mut alias = vec!["--path".into(), "claude.jsonl".into()];
        assert_eq!(conversion_path_arg(&mut alias).unwrap(), "claude.jsonl");
    }

    #[test]
    fn conversion_path_rejects_conflicting_named_arguments() {
        let mut args = vec![
            "--rollout-path".into(),
            "rollout.jsonl".into(),
            "--path".into(),
            "session.jsonl".into(),
        ];
        assert!(conversion_path_arg(&mut args).is_err());
    }

    #[test]
    fn antigravity_cli_source_tags_and_resume_guard_work() {
        let suffix = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "cc-sessions-cli-ag-test-{}-{suffix}",
            std::process::id(),
        ));
        let cli_dir = root.join("ag-cli");
        let app_dir = root.join("ag-app");
        let id = "10101010-1010-1010-1010-101010101010";
        let logs = app_dir
            .join("brain")
            .join(id)
            .join(".system_generated")
            .join("logs");
        std::fs::create_dir_all(&logs).unwrap();
        let transcript = logs.join("transcript_full.jsonl");
        std::fs::write(
            &transcript,
            "{\"step_index\":0,\"type\":\"USER_INPUT\",\"created_at\":\"2026-12-01T00:00:00Z\",\"content\":\"hi\"}\n{\"step_index\":1,\"type\":\"PLANNER_RESPONSE\",\"created_at\":\"2026-12-01T00:00:01Z\",\"content\":\"hello\"}\n",
        )
        .unwrap();

        let mut ctx = test_context("antigravity");
        ctx.antigravity_dir = cli_dir.to_string_lossy().into_owned();
        ctx.antigravity_app_dir = app_dir.to_string_lossy().into_owned();

        // App session must NOT produce a CLI resume command
        let err = cmd_resume_command(&ctx, vec![id.into()]).unwrap_err();
        assert!(err.to_string().contains("桌面端"));

        // Non-existent Antigravity ID must NOT silently fall back to `agy --resume`
        let missing_err = cmd_resume_command(&ctx, vec!["missing-id".into()]).unwrap_err();
        assert!(missing_err.to_string().contains("未找到"));

        // Export markdown directly from plain transcript_full.jsonl path
        let out_md = root.join("exported.md");
        cmd_export_markdown(
            &ctx,
            vec![
                transcript.to_string_lossy().into_owned(),
                "--out".into(),
                out_md.to_string_lossy().into_owned(),
            ],
        )
        .unwrap();
        let exported = std::fs::read_to_string(&out_md).unwrap();
        assert!(exported.contains("hi"));
        assert!(exported.contains("hello"));

        std::fs::remove_dir_all(root).ok();
    }
}
