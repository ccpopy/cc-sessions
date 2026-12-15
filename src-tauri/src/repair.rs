//! 修复 / 诊断：
//!
//! - `diagnose_codex_state`：扫描 rollout、session_index、threads 三边差集
//! - `repair_session_index`：从 rollout 批量重建 session_index.jsonl
//! - `rebuild_threads_table`：从 rollout 批量 upsert state_5.sqlite 的 threads 表
//! - `clone_session_for_provider`：把会话"克隆到当前 provider"（三种策略）
//! - `batch_clone_for_current_provider`：对所有 provider 不匹配的家族做批量克隆

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fs;
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use serde_json::Value;

use crate::atomic_file;
use crate::error::{ensure_not_cancelled, AppError, AppResult};
use crate::family;
use crate::models::{
    ArchiveLedgerEntry, ArchiveOrigin, ArchiveOriginBackfillReport, BranchStatus, BranchSyncReport,
    BranchSyncState, CloneReport, DiagnosticReport, DuplicateSessionReport, Family, FamilyBranch,
    FamilyStore, ForkSessionReport, GuiVisibilityFixReport, GuiVisibilityIssue,
    GuiVisibilityReport, HistoryOrphanReport, HistoryPruneReport, IndexRepairReport,
    OrphanPruneReport, ProjectConfigIssue, ProjectConfigRepairItem, ProjectConfigRepairReport,
    ProjectConfigReport, ProviderInfo, SwitchStrategy, SyncBranchReport, ThreadsRebuildReport,
};
use crate::mutation_journal::{
    commit_transaction_with_compensation, rollback_transaction_with_compensation, MutationJournal,
};

/// Codex CLI 的内建默认 provider（与官方文档一致）。
/// 未在 config.toml 里显式写 model_provider 时，Codex 自己就按 "openai" 处理；
/// ChatGPT OAuth 登录与 OpenAI API key 场景都是这个值。
pub(crate) const DEFAULT_PROVIDER: &str = "openai";
const DEFAULT_THREAD_SOURCE: &str = "cli";
const DEFAULT_SANDBOX_POLICY: &str = "read-only";
const DEFAULT_APPROVAL_MODE: &str = "on-request";
const DEFAULT_MEMORY_MODE: &str = "enabled";
use crate::paths;
use crate::state_db;

fn rewrite_lines_atomically(path: &Path, lines: &[String]) -> AppResult<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let expected = match fs::symlink_metadata(path) {
        Ok(metadata)
            if metadata.is_file()
                && !crate::path_safety::metadata_is_link_or_reparse(&metadata) =>
        {
            Some(atomic_file::fingerprint(path)?)
        }
        Ok(_) => {
            return Err(AppError::Path(format!(
                "待重写路径不是普通文件或属于链接/junction: {}",
                path.to_string_lossy()
            )))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    let writer = |file: &mut crate::atomic_file::AtomicWriter| -> AppResult<()> {
        let mut file = BufWriter::with_capacity(64 * 1024, file);
        for line in lines {
            writeln!(file, "{line}")?;
        }
        file.flush()?;
        Ok(())
    };
    if let Some(expected) = expected.as_ref() {
        atomic_file::replace_with_writer_if_unchanged(path, expected, writer)
    } else {
        atomic_file::create_with_writer_if_absent(path, writer)
    }
}

// ========================= 读当前 provider =========================

/// 给其他模块使用的导出版本（只返回 provider，不返回 exists）。
/// 仅在配置缺失或有效配置省略字段时落到 Codex 默认值 `openai`；配置损坏必须上抛。
pub(crate) fn read_current_provider_export(codex_dir: &Path) -> AppResult<String> {
    effective_current_provider(codex_dir)
}

/// 显式读取 config.toml 顶层的 `model_provider`，仅当字段存在时才返回 Some。
fn read_explicit_provider(codex_dir: &Path) -> AppResult<(Option<String>, bool)> {
    let p = paths::config_toml_path(codex_dir);
    let metadata = match fs::metadata(&p) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok((None, false)),
        Err(err) => {
            return Err(AppError::Other(format!(
                "读取 Codex provider 配置元数据失败: {} ({err})",
                p.to_string_lossy()
            )))
        }
    };
    if !metadata.is_file() {
        return Err(AppError::Other(format!(
            "Codex provider 配置路径不是文件: {}",
            p.to_string_lossy()
        )));
    }
    let raw = fs::read_to_string(&p).map_err(|err| {
        AppError::Other(format!(
            "读取 Codex provider 配置失败: {} ({err})",
            p.to_string_lossy()
        ))
    })?;
    // 严格 TOML：只取顶层 `model_provider`，避免 `[model_providers.xxx]` 子表误匹配。
    let table = raw.parse::<toml::Table>().map_err(|err| {
        AppError::Other(format!(
            "Codex config.toml 不是有效 TOML: {} ({err})",
            p.to_string_lossy()
        ))
    })?;
    let Some(value) = table.get("model_provider") else {
        return Ok((None, true));
    };
    let provider = value.as_str().ok_or_else(|| {
        AppError::Other(format!(
            "Codex config.toml 的 model_provider 必须是非空字符串: {}",
            p.to_string_lossy()
        ))
    })?;
    let provider = provider.trim();
    if provider.is_empty() {
        return Err(AppError::Other(format!(
            "Codex config.toml 的 model_provider 不能为空: {}",
            p.to_string_lossy()
        )));
    }
    Ok((Some(provider.to_string()), true))
}

/// 返回 Codex 实际生效的 provider：显式值优先，否则默认 `openai`。
pub(crate) fn effective_current_provider(codex_dir: &Path) -> AppResult<String> {
    Ok(read_explicit_provider(codex_dir)?
        .0
        .unwrap_or_else(|| DEFAULT_PROVIDER.to_string()))
}

pub fn get_provider_info(codex_dir: String) -> AppResult<ProviderInfo> {
    let p = PathBuf::from(&codex_dir);
    let cfg = paths::config_toml_path(&p);
    let (explicit, exists) = read_explicit_provider(&p)?;
    let is_explicit = explicit.is_some();
    let current = explicit.or_else(|| Some(DEFAULT_PROVIDER.to_string()));
    Ok(ProviderInfo {
        current,
        is_explicit,
        config_path: cfg.to_string_lossy().into_owned(),
        exists,
    })
}

// ========================= 项目级 Codex 配置诊断 =========================

const PROJECT_CODEX_CONFIG_RELPATH: [&str; 2] = [".codex", "config.toml"];
const MULTI_AGENT_V2_SECTION: &str = "features.multi_agent_v2";
const DEFAULT_WAIT_TIMEOUT_KEY: &str = "default_wait_timeout_ms";
const MIN_WAIT_TIMEOUT_KEY: &str = "min_wait_timeout_ms";
const MAX_WAIT_TIMEOUT_KEY: &str = "max_wait_timeout_ms";

#[derive(Debug, Clone)]
struct ProjectConfigCandidate {
    project_cwd: PathBuf,
    config_path: PathBuf,
    session_ids: BTreeSet<String>,
}

pub fn diagnose_project_configs(codex_dir: String) -> AppResult<ProjectConfigReport> {
    let codex = PathBuf::from(&codex_dir);
    let (scanned_projects, candidates) = collect_project_config_candidates(&codex)?;
    let mut issues = Vec::new();

    for candidate in candidates.values() {
        match diagnose_project_config_candidate(candidate) {
            Ok(Some(issue)) => issues.push(issue),
            Ok(None) => {}
            Err(err) => issues.push(project_config_issue(
                candidate,
                None,
                None,
                None,
                None,
                false,
                format!("读取或解析项目 config.toml 失败：{err}"),
            )),
        }
    }

    let repairable_count = issues.iter().filter(|issue| issue.repairable).count() as u32;
    Ok(ProjectConfigReport {
        scanned_projects,
        config_files: candidates.len() as u32,
        issue_count: issues.len() as u32,
        repairable_count,
        issues,
    })
}

pub fn repair_project_configs(
    codex_dir: String,
    dry_run: bool,
) -> AppResult<ProjectConfigRepairReport> {
    let report = diagnose_project_configs(codex_dir)?;
    let mut items = Vec::new();
    let mut errors = Vec::new();

    for issue in report.issues.iter().filter(|issue| issue.repairable) {
        let Some(next_default) = issue.suggested_default_wait_timeout_ms else {
            errors.push(format!(
                "{}: repairable=true 但缺少建议 default_wait_timeout_ms",
                issue.config_path
            ));
            continue;
        };
        let changed = if dry_run {
            issue.current_default_wait_timeout_ms != Some(next_default)
        } else {
            match upsert_project_default_wait_timeout(Path::new(&issue.config_path), next_default) {
                Ok(changed) => changed,
                Err(err) => {
                    errors.push(format!("{}: {err}", issue.config_path));
                    continue;
                }
            }
        };
        items.push(ProjectConfigRepairItem {
            project_cwd: issue.project_cwd.clone(),
            config_path: issue.config_path.clone(),
            changed,
            dry_run,
            old_default_wait_timeout_ms: issue.current_default_wait_timeout_ms,
            new_default_wait_timeout_ms: next_default,
        });
    }

    let repaired_count = items.iter().filter(|item| item.changed).count() as u32;
    Ok(ProjectConfigRepairReport {
        scanned_projects: report.scanned_projects,
        config_files: report.config_files,
        issue_count: report.issue_count,
        repaired_count,
        dry_run,
        items,
        errors,
    })
}

/// 配置诊断只需会话 ID 和最新 cwd，不展开消息正文；读取范围固定在打开时的文件长度。
fn read_rollout_project(path: &Path) -> AppResult<Option<(String, Option<String>)>> {
    #[derive(serde::Deserialize)]
    struct RecordType {
        #[serde(rename = "type")]
        kind: String,
    }

    let physical = crate::rollout_io::resolve(path)?;
    let length = fs::metadata(&physical)?.len();
    let input: Box<dyn Read> = if crate::rollout_io::is_compressed(&physical) {
        crate::rollout_io::reader_exact(&physical)?
    } else {
        Box::new(fs::File::open(&physical)?.take(length))
    };
    let mut reader = BufReader::new(input);
    let mut line = Vec::new();
    let mut id = None;
    let mut cwd_tracker = crate::codex_rollout_cwd::EffectiveCwdTracker::default();
    loop {
        line.clear();
        if reader.read_until(b'\n', &mut line)? == 0 {
            break;
        }
        let Ok(record) = serde_json::from_slice::<RecordType>(&line) else {
            continue;
        };
        if record.kind != "session_meta" && record.kind != "turn_context" {
            continue;
        }
        let Ok(value) = serde_json::from_slice::<Value>(&line) else {
            continue;
        };
        cwd_tracker.observe(&value);
        if record.kind == "session_meta" && id.is_none() {
            id = value
                .get("payload")
                .and_then(|payload| payload.get("id"))
                .and_then(Value::as_str)
                .map(String::from);
        }
    }
    Ok(id.map(|id| {
        let cwd = cwd_tracker.effective_for(&id);
        (id, cwd)
    }))
}

fn collect_project_config_candidates(
    codex: &Path,
) -> AppResult<(u32, BTreeMap<PathBuf, ProjectConfigCandidate>)> {
    let mut projects: BTreeMap<PathBuf, BTreeSet<String>> = BTreeMap::new();
    let mut candidates: BTreeMap<PathBuf, ProjectConfigCandidate> = BTreeMap::new();

    for rollout_path in family::scan_rollouts(codex)? {
        let Some((id, cwd)) = read_rollout_project(&rollout_path)? else {
            continue;
        };
        let Some(cwd) = cwd.as_deref().map(normalize_project_cwd) else {
            continue;
        };
        if cwd.as_os_str().is_empty() {
            continue;
        }

        projects.entry(cwd).or_default().insert(id);
    }

    let scanned_projects = projects.len() as u32;
    for (cwd, session_ids) in projects {
        let config_path = cwd
            .join(PROJECT_CODEX_CONFIG_RELPATH[0])
            .join(PROJECT_CODEX_CONFIG_RELPATH[1]);
        if !config_path.is_file() {
            continue;
        }

        candidates.insert(
            config_path.clone(),
            ProjectConfigCandidate {
                project_cwd: cwd,
                config_path,
                session_ids,
            },
        );
    }

    Ok((scanned_projects, candidates))
}

fn normalize_project_cwd(raw: &str) -> PathBuf {
    PathBuf::from(paths::strip_verbatim(raw.trim()))
}

fn diagnose_project_config_candidate(
    candidate: &ProjectConfigCandidate,
) -> AppResult<Option<ProjectConfigIssue>> {
    let raw = fs::read_to_string(&candidate.config_path)?;
    let parsed = raw.parse::<toml::Value>().map_err(|err| {
        AppError::Other(format!(
            "config.toml 不是有效 TOML，Codex 恢复会话会直接失败：{err}"
        ))
    })?;

    let Some(table) = parsed.as_table() else {
        return Ok(Some(project_config_issue(
            candidate,
            None,
            None,
            None,
            None,
            false,
            "config.toml 顶层不是 TOML 表，Codex 无法按配置文件读取".to_string(),
        )));
    };
    let Some(features) = table.get("features").and_then(|v| v.as_table()) else {
        return Ok(None);
    };
    let Some(multi_agent) = features.get("multi_agent_v2").and_then(|v| v.as_table()) else {
        return Ok(None);
    };

    let min_wait = read_timeout_value(multi_agent, MIN_WAIT_TIMEOUT_KEY).map_err(|msg| {
        AppError::Other(format!(
            "features.multi_agent_v2.{MIN_WAIT_TIMEOUT_KEY}: {msg}"
        ))
    })?;
    let default_wait =
        read_timeout_value(multi_agent, DEFAULT_WAIT_TIMEOUT_KEY).map_err(|msg| {
            AppError::Other(format!(
                "features.multi_agent_v2.{DEFAULT_WAIT_TIMEOUT_KEY}: {msg}"
            ))
        })?;
    let max_wait = read_timeout_value(multi_agent, MAX_WAIT_TIMEOUT_KEY).map_err(|msg| {
        AppError::Other(format!(
            "features.multi_agent_v2.{MAX_WAIT_TIMEOUT_KEY}: {msg}"
        ))
    })?;

    if let (Some(min), Some(max)) = (min_wait, max_wait) {
        if min > max {
            return Ok(Some(project_config_issue(
                candidate,
                min_wait,
                default_wait,
                max_wait,
                None,
                false,
                format!(
                    "{MIN_WAIT_TIMEOUT_KEY}={min} 大于 {MAX_WAIT_TIMEOUT_KEY}={max}，需要人工决定修改哪个边界值"
                ),
            )));
        }
    }

    let suggestion = suggested_default_wait_timeout(min_wait, default_wait, max_wait);
    let Some(next_default) = suggestion else {
        return Ok(None);
    };

    if let Some(max) = max_wait {
        if next_default > max {
            return Ok(Some(project_config_issue(
                candidate,
                min_wait,
                default_wait,
                max_wait,
                None,
                false,
                format!(
                    "建议 default_wait_timeout_ms={next_default} 会超过 {MAX_WAIT_TIMEOUT_KEY}={max}，需要人工调整边界值"
                ),
            )));
        }
    }

    let message = project_config_issue_message(min_wait, default_wait, max_wait, next_default);
    Ok(Some(project_config_issue(
        candidate,
        min_wait,
        default_wait,
        max_wait,
        Some(next_default),
        true,
        message,
    )))
}

fn read_timeout_value(
    table: &toml::map::Map<String, toml::Value>,
    key: &str,
) -> Result<Option<u64>, String> {
    let Some(value) = table.get(key) else {
        return Ok(None);
    };
    let Some(n) = value.as_integer() else {
        return Err("必须是非负整数毫秒值".to_string());
    };
    if n < 0 {
        return Err("不能是负数".to_string());
    }
    Ok(Some(n as u64))
}

fn suggested_default_wait_timeout(
    min_wait: Option<u64>,
    default_wait: Option<u64>,
    max_wait: Option<u64>,
) -> Option<u64> {
    match default_wait {
        Some(default) => {
            if let Some(min) = min_wait {
                if default < min {
                    return Some(min);
                }
            }
            if let Some(max) = max_wait {
                if default > max {
                    return Some(max);
                }
            }
            None
        }
        None => min_wait.or(max_wait),
    }
}

fn project_config_issue_message(
    min_wait: Option<u64>,
    default_wait: Option<u64>,
    max_wait: Option<u64>,
    next_default: u64,
) -> String {
    match default_wait {
        None => {
            if min_wait.is_some() && max_wait.is_some() {
                format!(
                    "{MIN_WAIT_TIMEOUT_KEY} 或 {MAX_WAIT_TIMEOUT_KEY} 已显式设置，但缺少 {DEFAULT_WAIT_TIMEOUT_KEY}；将补为 {next_default}"
                )
            } else if min_wait.is_some() {
                format!(
                    "{MIN_WAIT_TIMEOUT_KEY} 已显式设置，但缺少 {DEFAULT_WAIT_TIMEOUT_KEY}；新版 Codex 会用内置默认值参与校验，可能小于最小值。将补为 {next_default}"
                )
            } else {
                format!(
                    "{MAX_WAIT_TIMEOUT_KEY} 已显式设置，但缺少 {DEFAULT_WAIT_TIMEOUT_KEY}；新版 Codex 会用内置默认值参与校验，可能大于最大值。将补为 {next_default}"
                )
            }
        }
        Some(default) if min_wait.is_some_and(|min| default < min) => format!(
            "{DEFAULT_WAIT_TIMEOUT_KEY}={default} 小于 {MIN_WAIT_TIMEOUT_KEY}={}；将改为 {next_default}",
            min_wait.unwrap()
        ),
        Some(default) if max_wait.is_some_and(|max| default > max) => format!(
            "{DEFAULT_WAIT_TIMEOUT_KEY}={default} 大于 {MAX_WAIT_TIMEOUT_KEY}={}；将改为 {next_default}",
            max_wait.unwrap()
        ),
        _ => format!("{DEFAULT_WAIT_TIMEOUT_KEY} 将改为 {next_default}"),
    }
}

fn project_config_issue(
    candidate: &ProjectConfigCandidate,
    min_wait: Option<u64>,
    default_wait: Option<u64>,
    max_wait: Option<u64>,
    suggested_default: Option<u64>,
    repairable: bool,
    message: String,
) -> ProjectConfigIssue {
    let session_ids: Vec<String> = candidate.session_ids.iter().cloned().collect();
    ProjectConfigIssue {
        project_cwd: candidate.project_cwd.to_string_lossy().into_owned(),
        config_path: candidate.config_path.to_string_lossy().into_owned(),
        session_count: session_ids.len() as u32,
        session_ids,
        current_min_wait_timeout_ms: min_wait,
        current_default_wait_timeout_ms: default_wait,
        current_max_wait_timeout_ms: max_wait,
        suggested_default_wait_timeout_ms: suggested_default,
        repairable,
        message,
    }
}

fn upsert_project_default_wait_timeout(config_path: &Path, value: u64) -> AppResult<bool> {
    let raw = fs::read_to_string(config_path)?;
    raw.parse::<toml::Value>()
        .map_err(|err| AppError::Other(format!("config.toml 不是有效 TOML：{err}")))?;

    let newline = if raw.contains("\r\n") { "\r\n" } else { "\n" };
    let had_final_newline = raw.ends_with('\n');
    let mut lines: Vec<String> = raw.lines().map(str::to_string).collect();
    let Some((section_start, section_end)) =
        find_toml_section_range(&lines, MULTI_AGENT_V2_SECTION)
    else {
        return Err(AppError::Other(format!(
            "未找到 [{MULTI_AGENT_V2_SECTION}] 配置段"
        )));
    };

    for line in lines.iter_mut().take(section_end).skip(section_start + 1) {
        if is_toml_key_assignment(line, DEFAULT_WAIT_TIMEOUT_KEY) {
            let indent: String = line.chars().take_while(|c| c.is_whitespace()).collect();
            let next_line = format!("{indent}{DEFAULT_WAIT_TIMEOUT_KEY} = {value}");
            if *line == next_line {
                return Ok(false);
            }
            *line = next_line;
            return write_valid_project_config(config_path, raw, lines, newline, had_final_newline);
        }
    }

    let insert_after =
        find_key_line_in_range(&lines, section_start + 1, section_end, MIN_WAIT_TIMEOUT_KEY)
            .or_else(|| {
                find_key_line_in_range(&lines, section_start + 1, section_end, MAX_WAIT_TIMEOUT_KEY)
            })
            .unwrap_or(section_start);
    lines.insert(
        insert_after + 1,
        format!("{DEFAULT_WAIT_TIMEOUT_KEY} = {value}"),
    );
    write_valid_project_config(config_path, raw, lines, newline, had_final_newline)
}

fn write_valid_project_config(
    config_path: &Path,
    old_raw: String,
    lines: Vec<String>,
    newline: &str,
    final_newline: bool,
) -> AppResult<bool> {
    let mut next_raw = lines.join(newline);
    if final_newline {
        next_raw.push_str(newline);
    }
    next_raw
        .parse::<toml::Value>()
        .map_err(|err| AppError::Other(format!("修改后的 config.toml 不是有效 TOML：{err}")))?;
    if next_raw == old_raw {
        return Ok(false);
    }
    fs::write(config_path, next_raw)?;
    Ok(true)
}

fn find_toml_section_range(lines: &[String], section: &str) -> Option<(usize, usize)> {
    let header = format!("[{section}]");
    let start = lines
        .iter()
        .position(|line| line.trim() == header.as_str())?;
    let end = lines
        .iter()
        .enumerate()
        .skip(start + 1)
        .find_map(|(idx, line)| {
            let trimmed = line.trim_start();
            (trimmed.starts_with('[') && !trimmed.starts_with("[[")).then_some(idx)
        })
        .unwrap_or(lines.len());
    Some((start, end))
}

fn find_key_line_in_range(lines: &[String], start: usize, end: usize, key: &str) -> Option<usize> {
    lines
        .iter()
        .enumerate()
        .take(end)
        .skip(start)
        .find_map(|(idx, line)| is_toml_key_assignment(line, key).then_some(idx))
}

fn is_toml_key_assignment(line: &str, key: &str) -> bool {
    let trimmed = line.trim_start();
    if trimmed.starts_with('#') || !trimmed.starts_with(key) {
        return false;
    }
    let rest = &trimmed[key.len()..];
    rest.trim_start().starts_with('=')
}

// ========================= 诊断 =========================

pub(crate) struct RolloutBrief {
    pub(crate) path: PathBuf,
    pub(crate) relpath: PathBuf,
    pub(crate) id: String,
    pub(crate) model_provider: Option<String>,
    pub(crate) history_mode: String,
    pub(crate) source: Option<String>,
    pub(crate) cwd: Option<String>,
    pub(crate) sandbox_policy: Option<String>,
    pub(crate) approval_mode: Option<String>,
    pub(crate) memory_mode: Option<String>,
    pub(crate) model: Option<String>,
    pub(crate) reasoning_effort: Option<String>,
    pub(crate) first_user_message: String,
    pub(crate) tokens_used: i64,
    pub(crate) updated_at_ms: i64,
    pub(crate) created_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RolloutIdentity {
    id: String,
    model_provider: String,
    source: Option<String>,
    forked_from_id: Option<String>,
    is_paginated: bool,
}

/// 读取 provider / 本地索引诊断所需的最小 rollout 身份信息。
///
/// Codex 的 `session_meta` 位于会话头部；找到首个带有效 id 的记录后立即返回，
/// 避免只为核对 id/provider/source 而解析可能达到数百 MB 的后续对话内容。
fn read_rollout_identity(path: &Path) -> AppResult<Option<RolloutIdentity>> {
    let reader = crate::rollout_io::reader(path)?;
    for line in reader.lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let value: Value = match serde_json::from_str(&line) {
            Ok(value) => value,
            Err(_) => continue,
        };
        if value.get("type").and_then(Value::as_str) != Some("session_meta") {
            continue;
        }
        let Some(payload) = value.get("payload") else {
            continue;
        };
        let Some(id) = payload
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
        else {
            continue;
        };
        let model_provider = payload
            .get("model_provider")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| DEFAULT_PROVIDER.to_string());
        return Ok(Some(RolloutIdentity {
            id: id.to_string(),
            model_provider,
            source: metadata_string_field(payload, "source"),
            forked_from_id: payload
                .get("forked_from_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|parent| !parent.is_empty() && *parent != id)
                .map(String::from),
            is_paginated: payload.get("history_mode").and_then(Value::as_str) == Some("paginated"),
        }));
    }
    Ok(None)
}

/// Only the explicit native Fork marker establishes this relationship; a shared
/// history_base or subagent parent alone does not make a session a user Fork.
pub(crate) fn read_rollout_fork_source(path: &Path, session_id: &str) -> AppResult<Option<String>> {
    Ok(read_rollout_identity(path)?
        .filter(|identity| identity.id == session_id)
        .and_then(|identity| identity.forked_from_id))
}

fn scan_active_rollout_identities(codex: &Path) -> AppResult<Vec<(PathBuf, RolloutIdentity)>> {
    let mut rollouts = Vec::new();
    for path in family::scan_rollouts(codex)? {
        let Some(identity) = read_rollout_identity(&path)? else {
            continue;
        };
        rollouts.push((path, identity));
    }
    Ok(rollouts)
}

/// Codex 的替换/续写 rollout 在稳定的 thread UUID 后附加独立的 rollout UUID。
/// 只识别官方文件名格式，避免把手动备份的 `_backup` 等后缀当成当前历史。
fn rollout_filename_is_paginated_continuation(path: &Path) -> bool {
    let Some(name) = crate::rollout_io::plain_file_name(path) else {
        return false;
    };
    let Some(stem) = name.strip_suffix(".jsonl") else {
        return false;
    };
    let Some(rest) = stem.strip_prefix("rollout-") else {
        return false;
    };
    let Some(timestamp) = rest.get(..19) else {
        return false;
    };
    if rest.get(19..20) != Some("-")
        || chrono::NaiveDateTime::parse_from_str(timestamp, "%Y-%m-%dT%H-%M-%S").is_err()
    {
        return false;
    }
    let Some((thread_id, rollout_id)) = rest.get(20..).and_then(|ids| ids.split_once('_')) else {
        return false;
    };
    let is_uuid = |id: &str| {
        id.len() == 36
            && id.bytes().enumerate().all(|(index, byte)| {
                if matches!(index, 8 | 13 | 18 | 23) {
                    byte == b'-'
                } else {
                    byte.is_ascii_hexdigit()
                }
            })
    };
    is_uuid(thread_id) && is_uuid(rollout_id) && thread_id != rollout_id
}

/// 同 id 优先保留续写文件，其次比较更新时间，再按文件名中的时间/UUID 稳定排序。
fn prefer_continuation_entry<K, V>(
    chosen: &mut BTreeMap<K, (V, i64, PathBuf)>,
    id: K,
    payload: V,
    updated_at_ms: i64,
    path: &Path,
) where
    K: Ord,
{
    let replace = match chosen.get(&id) {
        Some((_, existing_updated, existing_path)) => {
            (
                rollout_filename_is_paginated_continuation(path),
                updated_at_ms,
                path.file_name(),
                path,
            ) > (
                rollout_filename_is_paginated_continuation(existing_path),
                *existing_updated,
                existing_path.file_name(),
                existing_path.as_path(),
            )
        }
        None => true,
    };
    if replace {
        chosen.insert(id, (payload, updated_at_ms, path.to_path_buf()));
    }
}

pub(crate) fn read_rollout_brief(codex_dir: &Path, path: &Path) -> AppResult<Option<RolloutBrief>> {
    read_rollout_brief_impl(codex_dir, path, None)
}

pub(crate) fn read_rollout_brief_cancellable(
    codex_dir: &Path,
    path: &Path,
    cancel: &AtomicBool,
) -> AppResult<Option<RolloutBrief>> {
    read_rollout_brief_impl(codex_dir, path, Some(cancel))
}

/// Build one Desktop project-assignment record from rollout metadata.
///
/// Rollouts created under WSL persist Core paths, while the Desktop global state expects the
/// corresponding host path. Empty/missing cwd is deliberately skipped so one incomplete rollout
/// cannot block batch repair of all other threads.
fn project_assignment_record(codex: &Path, brief: &RolloutBrief) -> Option<(String, String)> {
    let cwd = brief.cwd.as_deref()?.trim();
    if cwd.is_empty() {
        return None;
    }
    Some((
        brief.id.clone(),
        paths::host_path_string_from_codex_record(codex, cwd),
    ))
}

fn read_rollout_brief_impl(
    codex_dir: &Path,
    path: &Path,
    cancel: Option<&AtomicBool>,
) -> AppResult<Option<RolloutBrief>> {
    ensure_not_cancelled(cancel)?;
    let reader = crate::rollout_io::reader(path)?;
    let mut id: Option<String> = None;
    let mut provider_tracker = crate::codex_rollout_provider::EffectiveProviderTracker::default();
    let mut history_mode: Option<String> = None;
    let mut source: Option<String> = None;
    let mut cwd_tracker = crate::codex_rollout_cwd::EffectiveCwdTracker::default();
    let mut sandbox_policy: Option<String> = None;
    let mut approval_mode: Option<String> = None;
    let mut memory_mode: Option<String> = None;
    let mut model: Option<String> = None;
    let mut reasoning_effort: Option<String> = None;
    let mut first_user: Option<String> = None;
    let mut tokens_used: i64 = 0;
    let mut created_ms: i64 = 0;
    let mut last_ms: i64 = 0;
    for (i, line) in reader.lines().enumerate() {
        ensure_not_cancelled(cancel)?;
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let v: Value = match serde_json::from_str(&line) {
            Ok(x) => x,
            Err(_) => continue,
        };
        cwd_tracker.observe(&v);
        provider_tracker.observe(&v);
        // 时间戳（顶层可能是 ISO8601 字符串）
        if let Some(ts) = v.get("timestamp").and_then(|x| x.as_str()) {
            if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(ts) {
                let ms = dt.timestamp_millis();
                if created_ms == 0 {
                    created_ms = ms;
                }
                last_ms = last_ms.max(ms);
            }
        }
        let outer_type = v.get("type").and_then(|x| x.as_str()).unwrap_or("");
        if let Some(total) = crate::rollout::token_total_from_value(&v) {
            tokens_used = total;
        }
        match outer_type {
            "session_meta" => {
                let payload = v.get("payload");
                id = id.or_else(|| {
                    payload
                        .and_then(|p| p.get("id"))
                        .and_then(|x| x.as_str())
                        .map(String::from)
                });
                history_mode = history_mode.or_else(|| {
                    payload
                        .and_then(|p| p.get("history_mode"))
                        .and_then(|x| x.as_str())
                        .map(String::from)
                });
                source =
                    source.or_else(|| payload.and_then(|p| metadata_string_field(p, "source")));
                memory_mode = memory_mode
                    .or_else(|| payload.and_then(|p| metadata_string_field(p, "memory_mode")));
            }
            "turn_context" => {
                let payload = v.get("payload").unwrap_or(&v);
                sandbox_policy =
                    sandbox_policy.or_else(|| metadata_string_field(payload, "sandbox_policy"));
                approval_mode = approval_mode
                    .or_else(|| metadata_string_field(payload, "approval_policy"))
                    .or_else(|| metadata_string_field(payload, "approval_mode"));
                model = model.or_else(|| {
                    payload
                        .get("model")
                        .and_then(|x| x.as_str())
                        .map(String::from)
                });
                reasoning_effort = reasoning_effort
                    .or_else(|| metadata_string_field(payload, "effort"))
                    .or_else(|| metadata_string_field(payload, "reasoning_effort"));
            }
            "event_msg" if first_user.is_none() => {
                first_user = v
                    .get("payload")
                    .and_then(event_user_message_preview)
                    .map(|text| text.chars().take(200).collect());
            }
            _ => {}
        }
        let _ = i;
    }
    let id = match id {
        Some(x) => x,
        None => return Ok(None), // 没有有效 session_meta.id 直接跳过
    };
    let cwd = cwd_tracker.effective_for(&id);
    let model_provider = provider_tracker.effective_for(&id);
    let relpath = path
        .strip_prefix(codex_dir)
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|_| path.file_name().map(PathBuf::from).unwrap_or_default());
    Ok(Some(RolloutBrief {
        path: path.to_path_buf(),
        relpath,
        id,
        model_provider: Some(model_provider.unwrap_or_else(|| DEFAULT_PROVIDER.to_string())),
        history_mode: history_mode.unwrap_or_else(|| "legacy".to_string()),
        source,
        cwd,
        sandbox_policy,
        approval_mode,
        memory_mode,
        model,
        reasoning_effort,
        first_user_message: first_user.unwrap_or_default(),
        tokens_used,
        updated_at_ms: last_ms,
        created_at_ms: created_ms,
    }))
}

const USER_MESSAGE_BEGIN: &str = "## My request for Codex:";
const IMAGE_ONLY_USER_MESSAGE_PLACEHOLDER: &str = "[Image]";

fn event_user_message_preview(payload: &Value) -> Option<String> {
    match payload.get("type").and_then(Value::as_str) {
        Some("user_message") => user_message_preview(payload),
        Some("item_completed") => payload
            .get("item")
            .filter(|item| item.get("type").and_then(Value::as_str) == Some("UserMessage"))
            .and_then(paginated_user_message_preview),
        _ => None,
    }
}

fn paginated_user_message_preview(item: &Value) -> Option<String> {
    let content = item.get("content").and_then(Value::as_array)?;
    let message = content
        .iter()
        .filter(|part| part.get("type").and_then(Value::as_str) == Some("text"))
        .filter_map(|part| part.get("text").and_then(Value::as_str))
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    let message = strip_user_message_prefix(&message).trim();
    if !message.is_empty() {
        return Some(message.to_string());
    }

    content
        .iter()
        .any(|part| part.get("type").and_then(Value::as_str) == Some("local_image"))
        .then(|| IMAGE_ONLY_USER_MESSAGE_PLACEHOLDER.to_string())
}

fn user_message_preview(payload: &Value) -> Option<String> {
    let message = payload
        .get("message")
        .and_then(|x| x.as_str())
        .map(strip_user_message_prefix)
        .unwrap_or("")
        .trim();
    if !message.is_empty() {
        return Some(message.to_string());
    }

    let has_remote_image = payload
        .get("images")
        .and_then(|x| x.as_array())
        .is_some_and(|items| !items.is_empty());
    let has_local_image = payload
        .get("local_images")
        .and_then(|x| x.as_array())
        .is_some_and(|items| !items.is_empty());
    if has_remote_image || has_local_image {
        return Some(IMAGE_ONLY_USER_MESSAGE_PLACEHOLDER.to_string());
    }

    None
}

fn strip_user_message_prefix(text: &str) -> &str {
    match text.find(USER_MESSAGE_BEGIN) {
        Some(idx) => text[idx + USER_MESSAGE_BEGIN.len()..].trim(),
        None => text.trim(),
    }
}

fn metadata_string_field(payload: &Value, field: &str) -> Option<String> {
    payload.get(field).and_then(metadata_string_value)
}

fn metadata_git_field(payload: &Value, legacy_field: &str, git_field: &str) -> Option<String> {
    payload
        .get("git")
        .and_then(|git| git.get(git_field))
        .and_then(metadata_string_value)
        .or_else(|| metadata_string_field(payload, legacy_field))
}

fn metadata_string_value(value: &Value) -> Option<String> {
    match value {
        Value::Null => None,
        Value::String(s) if s.trim().is_empty() => None,
        Value::String(s) => Some(s.clone()),
        other => Some(other.to_string()),
    }
}

pub(crate) fn is_desktop_visible_source(source: Option<&str>) -> bool {
    matches!(source, Some("cli" | "vscode"))
}

pub(crate) fn is_subagent_source(source: Option<&str>) -> bool {
    let Some(source) = source.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    if source.eq_ignore_ascii_case("subagent") {
        return true;
    }
    if source.split_once(':').is_some_and(|(kind, parent_id)| {
        kind.eq_ignore_ascii_case("parent") && !parent_id.trim().is_empty()
    }) {
        return true;
    }
    serde_json::from_str::<Value>(source)
        .ok()
        .is_some_and(|v| v.get("subagent").is_some())
}

fn desktop_visible_source(payload: &Value) -> String {
    let source = metadata_string_field(payload, "source").or_else(|| {
        metadata_string_field(payload, "originator").and_then(|originator| {
            let normalized = originator.to_ascii_lowercase();
            if normalized.contains("vscode") {
                Some("vscode".to_string())
            } else if normalized.contains("cli") || normalized.contains("codex") {
                Some(DEFAULT_THREAD_SOURCE.to_string())
            } else {
                None
            }
        })
    });

    if let Some(source) = source {
        if is_subagent_source(Some(source.as_str())) {
            return source;
        }
        if is_desktop_visible_source(Some(source.as_str())) {
            return source;
        }
    }
    DEFAULT_THREAD_SOURCE.to_string()
}

fn find_orphan_subagent_ids(
    state: &rusqlite::Connection,
    rollout_ids: &BTreeSet<String>,
) -> AppResult<Vec<String>> {
    find_orphan_subagent_ids_from_threads(state, rollout_ids, || {
        let mut stmt = state.prepare("SELECT id FROM threads")?;
        let ids = stmt
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(ids)
    })
}

fn find_orphan_subagent_ids_from_threads(
    state: &rusqlite::Connection,
    rollout_ids: &BTreeSet<String>,
    thread_ids: impl FnOnce() -> AppResult<Vec<String>>,
) -> AppResult<Vec<String>> {
    let has_edges: bool = state.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='thread_spawn_edges')",
        [],
        |row| row.get(0),
    )?;
    if !has_edges {
        return Ok(Vec::new());
    }

    // rollout 与 threads 都能证明父会话仍存在。threads 可由 rollout 重建，不能把
    // 暂缺 threads 行的真实父会话整棵子代理树误判为孤儿。
    let mut existing_parent_ids = rollout_ids.clone();
    existing_parent_ids.extend(thread_ids()?);

    let mut edge_stmt =
        state.prepare("SELECT parent_thread_id, child_thread_id FROM thread_spawn_edges")?;
    let edge_rows = edge_stmt.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    let edges = edge_rows.collect::<Result<Vec<_>, _>>()?;
    let mut children_by_parent: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut orphan_ids = BTreeSet::new();
    let mut pending = VecDeque::new();
    for (parent_id, child_id) in edges {
        children_by_parent
            .entry(parent_id.clone())
            .or_default()
            .push(child_id.clone());
        if !existing_parent_ids.contains(&parent_id) && orphan_ids.insert(child_id.clone()) {
            pending.push_back(child_id);
        }
    }
    while let Some(parent_id) = pending.pop_front() {
        if let Some(children) = children_by_parent.get(&parent_id) {
            for child_id in children {
                if orphan_ids.insert(child_id.clone()) {
                    pending.push_back(child_id.clone());
                }
            }
        }
    }
    Ok(orphan_ids.into_iter().collect())
}

pub fn diagnose_codex_state(codex_dir: String) -> AppResult<DiagnosticReport> {
    let _measurement = crate::operation_metrics::Measurement::start("repair_overview");
    let codex = PathBuf::from(&codex_dir);

    // 1) 扫 sessions/。这里的 rollout_count 只统计 active 会话，和官方 thread/list
    // archived=false 的默认语义保持一致。
    // 总览只核对身份信息，复用同一批头部记录进行 provider 检查。
    let active_rollouts = scan_active_rollout_identities(&codex)?;
    let mut rollout_ids: Vec<String> = active_rollouts
        .iter()
        .map(|(_, identity)| identity.id.clone())
        .collect();
    rollout_ids.sort();
    rollout_ids.dedup();
    let rollout_count = rollout_ids.len() as u32;

    // 2) archived_sessions/
    let archived_rollouts = family::scan_archived_rollouts(&codex)?;
    let mut archived_ids: Vec<String> = Vec::new();
    let archived_count = archived_rollouts.len() as u32;
    for p in &archived_rollouts {
        if let Ok(Some(identity)) = read_rollout_identity(p) {
            archived_ids.push(identity.id);
        }
    }
    archived_ids.sort();
    archived_ids.dedup();
    let all_rollout_ids = rollout_ids
        .iter()
        .chain(archived_ids.iter())
        .cloned()
        .collect::<BTreeSet<_>>();

    // One request-local snapshot feeds both set differences and provider planning. Never reuse
    // this snapshot to authorize writes; mutation entry points reread the affected records.
    let scan = RepairScanContext::read(&codex)?;
    let index_ids: Vec<_> = scan.index_ids.iter().cloned().collect();
    let mut threads_ids: Vec<_> = scan.thread_states.keys().cloned().collect();
    let mut threads_active_ids = Vec::new();
    let mut threads_archived_ids = Vec::new();
    for (id, state) in &scan.thread_states {
        if state.archived {
            threads_archived_ids.push(id.clone());
        } else {
            threads_active_ids.push(id.clone());
        }
    }
    let mut orphan_subagent_ids = if paths::state_db_path(&codex)?.is_file() {
        let conn = state_db::open_ro(&codex)?;
        find_orphan_subagent_ids_from_threads(&conn, &all_rollout_ids, || {
            Ok(scan.thread_states.keys().cloned().collect())
        })?
    } else {
        Vec::new()
    };
    threads_ids.sort();
    threads_ids.dedup();
    threads_active_ids.sort();
    threads_active_ids.dedup();
    threads_archived_ids.sort();
    threads_archived_ids.dedup();
    orphan_subagent_ids.sort();
    orphan_subagent_ids.dedup();

    // 5) 差集
    let rs: BTreeSet<&String> = rollout_ids.iter().collect();
    let ars: BTreeSet<&String> = archived_ids.iter().collect();
    let all_rs: BTreeSet<&String> = rs.union(&ars).copied().collect();
    let is_: BTreeSet<&String> = index_ids.iter().collect();
    let ts: BTreeSet<&String> = threads_ids.iter().collect();

    let missing_in_index: Vec<String> = rs.difference(&is_).map(|s| (*s).clone()).collect();
    let missing_in_threads: Vec<String> = rs.difference(&ts).map(|s| (*s).clone()).collect();
    let orphan_in_index: Vec<String> = is_.difference(&rs).map(|s| (*s).clone()).collect();
    let orphan_in_threads: Vec<String> = ts.difference(&all_rs).map(|s| (*s).clone()).collect();

    // 6) provider mismatch —— 与 batch_clone 共用实现。
    // config.toml 没显式写 model_provider 时 Codex 默认 "openai"，这里也按默认值比较。
    let cur_provider = effective_current_provider(&codex)?;
    let mismatch =
        list_mismatched_sessions_from_scan(&codex, &cur_provider, active_rollouts, &scan)?.len()
            as u32;

    Ok(DiagnosticReport {
        rollout_count,
        archived_rollout_count: archived_count,
        index_count: index_ids.len() as u32,
        threads_count: threads_ids.len() as u32,
        threads_active_count: threads_active_ids.len() as u32,
        threads_archived_count: threads_archived_ids.len() as u32,
        rollout_ids,
        index_ids,
        threads_ids,
        missing_in_index,
        missing_in_threads,
        orphan_in_index,
        orphan_in_threads,
        orphan_subagent_count: orphan_subagent_ids.len() as u32,
        orphan_subagent_ids,
        current_provider: Some(cur_provider),
        provider_mismatched_families: mismatch,
    })
}

// ========================= 重建 session_index.jsonl =========================

pub fn repair_session_index(codex_dir: String, dry_run: bool) -> AppResult<IndexRepairReport> {
    family::with_lock(
        &family::FamilyLock::default(),
        &PathBuf::from(&codex_dir),
        |_| repair_session_index_locked(codex_dir, dry_run),
    )
}

fn existing_index_thread_names(codex: &Path) -> HashMap<String, String> {
    let mut names = HashMap::new();
    let index_path = paths::session_index_path(codex);
    if let Ok(file) = fs::File::open(&index_path) {
        for line in BufReader::new(file).lines().map_while(Result::ok) {
            let Ok(value) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            let Some(id) = value
                .get("id")
                .or_else(|| value.get("session_id"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|id| !id.is_empty())
            else {
                continue;
            };
            if let Some(name) = value
                .get("thread_name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty())
            {
                names.insert(id.to_string(), name.to_string());
            }
        }
    }
    if let Ok(state) = state_db::open_ro(codex) {
        if let Ok(cols) = threads_table_columns(&state) {
            let has_name = cols.iter().any(|c| c == "name");
            let has_title = cols.iter().any(|c| c == "title");
            let sql = match (has_name, has_title) {
                (true, true) => Some(
                    "SELECT id, COALESCE(NULLIF(TRIM(name),''), NULLIF(TRIM(title),'')) FROM threads",
                ),
                (true, false) => Some("SELECT id, NULLIF(TRIM(name),'') FROM threads"),
                (false, true) => Some("SELECT id, NULLIF(TRIM(title),'') FROM threads"),
                (false, false) => None,
            };
            if let Some(sql) = sql {
                if let Ok(mut stmt) = state.prepare(sql) {
                    if let Ok(rows) = stmt.query_map([], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
                    }) {
                        for (id, custom) in rows.flatten() {
                            if let Some(custom) = custom.filter(|s| !s.is_empty()) {
                                names.insert(id, custom);
                            }
                        }
                    }
                }
            }
        }
    }
    names
}

fn format_index_updated_at(updated_at_ms: i64) -> String {
    if updated_at_ms > 0 {
        if let Some(dt) = chrono::DateTime::from_timestamp_millis(updated_at_ms) {
            return dt.to_rfc3339();
        }
    }
    chrono::Utc::now().to_rfc3339()
}

fn repair_session_index_locked(codex_dir: String, dry_run: bool) -> AppResult<IndexRepairReport> {
    let codex = PathBuf::from(&codex_dir);
    let rollouts = family::scan_rollouts(&codex)?;
    let preserved_names = existing_index_thread_names(&codex);
    // 分页会话的存根与延续文件共用同一 id；索引必须指向延续文件且不得重复。
    let mut chosen = BTreeMap::new();
    let mut written = 0u32;
    let mut salvaged = 0u32;
    let mut errors: Vec<String> = Vec::new();

    for p in &rollouts {
        match read_rollout_brief(&codex, p) {
            Ok(Some(b)) => {
                let updated_ms = if b.updated_at_ms > 0 {
                    b.updated_at_ms
                } else if b.created_at_ms > 0 {
                    b.created_at_ms
                } else {
                    0
                };
                let thread_name = preserved_names
                    .get(&b.id)
                    .cloned()
                    .unwrap_or_else(|| b.first_user_message.clone());
                let abs = b.path.to_string_lossy().into_owned();
                let entry = serde_json::json!({
                    "id": b.id,
                    "thread_name": thread_name,
                    "rollout_path": abs,
                    "updated_at": format_index_updated_at(updated_ms),
                });
                prefer_continuation_entry(
                    &mut chosen,
                    b.id.clone(),
                    (entry, true),
                    updated_ms,
                    &b.path,
                );
            }
            Ok(None) => {
                // 没有 session_meta → 尝试从文件名救援
                if let Some(id) = salvage_id_from_filename(p) {
                    let md = fs::metadata(p).ok();
                    let mtime_ms = md
                        .and_then(|m| m.modified().ok())
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                        .map(|d| d.as_millis() as i64)
                        .unwrap_or(0);
                    let thread_name = preserved_names.get(&id).cloned().unwrap_or_default();
                    let entry = serde_json::json!({
                        "id": id,
                        "thread_name": thread_name,
                        "rollout_path": p.to_string_lossy(),
                        "updated_at": format_index_updated_at(mtime_ms),
                    });
                    prefer_continuation_entry(&mut chosen, id, (entry, false), mtime_ms, p);
                }
            }
            Err(e) => {
                errors.push(format!("{}: {}", p.to_string_lossy(), e));
            }
        }
    }
    let mut entries: Vec<Value> = Vec::with_capacity(chosen.len());
    for (_, ((entry, has_meta), _, _)) in chosen {
        if has_meta {
            written += 1;
        } else {
            salvaged += 1;
        }
        entries.push(entry);
    }

    if !dry_run {
        let out_path = paths::session_index_path(&codex);
        let lines = entries
            .iter()
            .map(serde_json::to_string)
            .collect::<Result<Vec<_>, _>>()?;
        rewrite_lines_atomically(&out_path, &lines)?;
    }

    Ok(IndexRepairReport {
        scanned: rollouts.len() as u32,
        written,
        salvaged,
        dry_run,
        errors,
    })
}

// ========================= 清理残留（orphan） =========================
//
// 与 `repair_session_index`/`rebuild_threads_table` 不同：此命令**只删除**
// 指向已消失 rollout 的孤儿行（session_index.jsonl 里多出来的 id、threads
// 表里多出来的 id，以及 session_family.json 中可安全确认的孤儿 family/分支），
// 不会从 rollout 重建。适合只想"把残留清干净"的场景。
pub fn prune_orphan_entries(
    codex_dir: String,
    prune_index: bool,
    prune_threads: bool,
    prune_family: bool,
    prune_subagents: bool,
    dry_run: bool,
) -> AppResult<OrphanPruneReport> {
    let lock = family::FamilyLock::default();
    prune_orphan_entries_with_lock(
        codex_dir,
        prune_index,
        prune_threads,
        prune_family,
        prune_subagents,
        dry_run,
        &lock,
    )
}

pub fn prune_orphan_entries_with_lock(
    codex_dir: String,
    prune_index: bool,
    prune_threads: bool,
    prune_family: bool,
    prune_subagents: bool,
    dry_run: bool,
    lock: &family::FamilyLock,
) -> AppResult<OrphanPruneReport> {
    family::with_lock(lock, &PathBuf::from(&codex_dir), |_g| {
        prune_orphan_entries_locked(
            codex_dir,
            prune_index,
            prune_threads,
            prune_family,
            prune_subagents,
            dry_run,
        )
    })
}

#[derive(Default)]
struct FamilyOrphanPrunePlan {
    family_ids: Vec<String>,
    branches: Vec<(String, String)>,
    recoveries: Vec<FamilyActiveRecovery>,
    normalizations: Vec<FamilyActiveNormalization>,
    skipped_family_ids: Vec<String>,
}

struct FamilyActiveRecovery {
    family_id: String,
    active_id: String,
    missing_branch_ids: Vec<String>,
}

struct FamilyActiveNormalization {
    family_id: String,
    active_id: String,
}

fn family_branch_rollout_exists(
    codex: &Path,
    branch: &FamilyBranch,
    rollout_ids: &BTreeSet<String>,
) -> Option<bool> {
    if rollout_ids.contains(&branch.id) {
        return Some(true);
    }
    let relative = paths::checked_relative_path(&branch.rollout_relpath).ok()?;
    Some(crate::rollout_io::resolve(&codex.join(relative)).is_ok())
}

fn family_metadata_is_consistent(
    store: &crate::models::FamilyStore,
    family_id: &str,
    family_record: &Family,
) -> bool {
    if family_record.family_id != family_id {
        return false;
    }
    let chain_ids = family_record
        .chain
        .iter()
        .map(|branch| branch.id.as_str())
        .collect::<BTreeSet<_>>();
    if store.index.iter().any(|(branch_id, mapped_family_id)| {
        mapped_family_id == family_id && !chain_ids.contains(branch_id.as_str())
    }) {
        return false;
    }
    let Some(branch) = family_record.chain.first() else {
        return true;
    };
    matches!(
        family::resolve_family_id_strict(store, &branch.id),
        Ok(Some(resolved_family_id)) if resolved_family_id == family_id
    )
}

fn family_structure_is_safe_to_repair(
    store: &crate::models::FamilyStore,
    family_id: &str,
    family_record: &Family,
) -> bool {
    if family_record.family_id != family_id || family_record.chain.is_empty() {
        return false;
    }
    let mut chain_ids = BTreeSet::new();
    for branch in &family_record.chain {
        if !chain_ids.insert(branch.id.as_str())
            || store.index.get(&branch.id).map(String::as_str) != Some(family_id)
        {
            return false;
        }
    }
    if store.index.iter().any(|(branch_id, mapped_family_id)| {
        mapped_family_id == family_id && !chain_ids.contains(branch_id.as_str())
    }) {
        return false;
    }
    !store
        .families
        .iter()
        .any(|(other_family_id, other_family)| {
            other_family_id != family_id
                && other_family
                    .chain
                    .iter()
                    .any(|branch| chain_ids.contains(branch.id.as_str()))
        })
}

fn existing_family_branch_ids(
    codex: &Path,
    family_record: &Family,
    rollout_ids: &BTreeSet<String>,
) -> Option<BTreeSet<String>> {
    let mut existing_branch_ids = BTreeSet::new();
    for branch in &family_record.chain {
        if family_branch_rollout_exists(codex, branch, rollout_ids)? {
            existing_branch_ids.insert(branch.id.clone());
        }
    }
    Some(existing_branch_ids)
}

fn plan_family_orphan_prune(
    codex: &Path,
    store: &crate::models::FamilyStore,
    rollout_ids: &BTreeSet<String>,
) -> FamilyOrphanPrunePlan {
    let mut plan = FamilyOrphanPrunePlan::default();

    for (family_id, family_record) in &store.families {
        let metadata_consistent = family_metadata_is_consistent(store, family_id, family_record);
        let Some(existing_branch_ids) =
            existing_family_branch_ids(codex, family_record, rollout_ids)
        else {
            plan.skipped_family_ids.push(family_id.clone());
            continue;
        };

        if existing_branch_ids.is_empty() {
            if metadata_consistent {
                plan.family_ids.push(family_id.clone());
            } else {
                plan.skipped_family_ids.push(family_id.clone());
            }
            continue;
        }

        let active_exists = family_record
            .chain
            .iter()
            .find(|branch| branch.id == family_record.active_id)
            .is_some_and(|branch| existing_branch_ids.contains(&branch.id));
        if !active_exists {
            let existing_active_ids = family_record
                .chain
                .iter()
                .filter(|branch| {
                    existing_branch_ids.contains(&branch.id)
                        && matches!(branch.status, crate::models::BranchStatus::Active)
                })
                .map(|branch| branch.id.clone())
                .collect::<Vec<_>>();
            if existing_active_ids.len() == 1
                && family_structure_is_safe_to_repair(store, family_id, family_record)
            {
                plan.recoveries.push(FamilyActiveRecovery {
                    family_id: family_id.clone(),
                    active_id: existing_active_ids[0].clone(),
                    missing_branch_ids: family_record
                        .chain
                        .iter()
                        .filter(|branch| !existing_branch_ids.contains(&branch.id))
                        .map(|branch| branch.id.clone())
                        .collect(),
                });
                continue;
            }
            plan.skipped_family_ids.push(family_id.clone());
            continue;
        }

        if !metadata_consistent {
            if family_structure_is_safe_to_repair(store, family_id, family_record) {
                plan.normalizations.push(FamilyActiveNormalization {
                    family_id: family_id.clone(),
                    active_id: family_record.active_id.clone(),
                });
            } else {
                plan.skipped_family_ids.push(family_id.clone());
                continue;
            }
        }

        let missing_branch_ids = family_record
            .chain
            .iter()
            .filter(|branch| !existing_branch_ids.contains(&branch.id))
            .map(|branch| branch.id.clone())
            .collect::<Vec<_>>();
        if missing_branch_ids.is_empty() {
            continue;
        }

        plan.branches.extend(
            missing_branch_ids
                .into_iter()
                .map(|branch_id| (family_id.clone(), branch_id)),
        );
    }

    plan
}

fn prune_orphan_entries_locked(
    codex_dir: String,
    prune_index: bool,
    prune_threads: bool,
    prune_family: bool,
    prune_subagents: bool,
    dry_run: bool,
) -> AppResult<OrphanPruneReport> {
    let codex = PathBuf::from(&codex_dir);

    // active rollout 用于 session_index；active + archived rollout 用于 threads。
    let rollouts = family::scan_rollouts(&codex)?;
    let mut rollout_ids: BTreeSet<String> = BTreeSet::new();
    for p in &rollouts {
        if let Ok(Some(identity)) = read_rollout_identity(p) {
            rollout_ids.insert(identity.id);
        }
    }
    let mut all_rollout_ids = rollout_ids.clone();
    for p in family::scan_archived_rollouts(&codex)? {
        if let Ok(Some(identity)) = read_rollout_identity(&p) {
            all_rollout_ids.insert(identity.id);
        }
    }

    let state_db_exists = paths::state_db_path(&codex)?.is_file();
    let orphan_ids = if prune_threads && state_db_exists {
        let state = state_db::open_ro(&codex)?;
        let mut stmt = state.prepare("SELECT id FROM threads")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        rows.collect::<Result<Vec<_>, _>>()?
            .into_iter()
            .filter(|id| !all_rollout_ids.contains(id))
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    // 孤儿子代理：父会话既不在 threads，也没有 active/archived rollout 的 child；
    // 一旦命中根孤儿，沿 thread_spawn_edges 收拢全部后代（含纯边残留）。
    let orphan_subagent_ids = if prune_subagents && state_db_exists {
        let state = state_db::open_ro(&codex)?;
        find_orphan_subagent_ids(&state, &all_rollout_ids)?
    } else {
        Vec::new()
    };
    let thread_project_cleanup_needed = !dry_run && prune_threads && !orphan_ids.is_empty();
    let defer_thread_project_cleanup = thread_project_cleanup_needed
        && crate::codex_projects::should_defer_desktop_state_cleanup();
    if thread_project_cleanup_needed && !defer_thread_project_cleanup {
        crate::codex_projects::preflight_thread_project_state_cleanup(&codex, &orphan_ids)?;
    }
    let mut desktop_restart_required = defer_thread_project_cleanup;
    // 孤儿子代理清理复用会话删除的完整补偿路径（threads 行 + rollout 文件 +
    // session_index + 归档账本 + project state + logs + 子代理关系边）。
    if !dry_run && prune_subagents && !orphan_subagent_ids.is_empty() {
        let outcomes =
            crate::sessions::codex_delete::delete_codex_artifacts_batch_with_family_store(
                &codex,
                &orphan_subagent_ids,
                None,
            )?;
        desktop_restart_required |= outcomes
            .iter()
            .any(|outcome| outcome.result.desktop_restart_required);
    }

    let mut index_removed = 0u32;
    let mut threads_removed = 0u32;
    let mut family_branches_removed = 0u32;
    let mut families_removed = 0u32;
    let mut families_recovered = 0u32;
    let mut families_normalized = 0u32;
    let mut families_skipped = Vec::new();
    let mut changed_family_store = None;
    let mut changed_index = None;

    if prune_family {
        let mut store = family::load(&codex)?;
        let plan = plan_family_orphan_prune(&codex, &store, &all_rollout_ids);
        family_branches_removed = plan.branches.len() as u32;
        families_removed = plan.family_ids.len() as u32;
        families_recovered = plan.recoveries.len() as u32;
        families_normalized = plan.normalizations.len() as u32;
        family_branches_removed += plan
            .recoveries
            .iter()
            .map(|recovery| recovery.missing_branch_ids.len() as u32)
            .sum::<u32>();
        families_skipped = plan.skipped_family_ids;

        if !dry_run
            && (family_branches_removed > 0
                || families_removed > 0
                || families_recovered > 0
                || families_normalized > 0)
        {
            for family_id in &plan.family_ids {
                family::remove_family(&mut store, family_id)?;
            }
            for normalization in &plan.normalizations {
                let family_record = store
                    .families
                    .get_mut(&normalization.family_id)
                    .ok_or_else(|| {
                        AppError::NotFound(format!(
                            "family not found during normalization: {}",
                            normalization.family_id
                        ))
                    })?;
                for branch in &mut family_record.chain {
                    if branch.id == normalization.active_id {
                        branch.status = BranchStatus::Active;
                    } else if matches!(branch.status, BranchStatus::Active) {
                        branch.status = BranchStatus::Archived;
                    }
                }
                family_record.updated_at = chrono::Utc::now().to_rfc3339();
            }
            for (family_id, branch_id) in &plan.branches {
                family::remove_non_active_branch(&mut store, family_id, branch_id)?;
            }
            for recovery in &plan.recoveries {
                {
                    let family_record =
                        store.families.get_mut(&recovery.family_id).ok_or_else(|| {
                            AppError::NotFound(format!(
                                "family not found during recovery: {}",
                                recovery.family_id
                            ))
                        })?;
                    family_record
                        .chain
                        .retain(|branch| !recovery.missing_branch_ids.contains(&branch.id));
                    for branch in &mut family_record.chain {
                        branch.status = if branch.id == recovery.active_id {
                            crate::models::BranchStatus::Active
                        } else {
                            crate::models::BranchStatus::Archived
                        };
                    }
                    family_record.active_id = recovery.active_id.clone();
                    if !family_record
                        .chain
                        .iter()
                        .any(|branch| branch.id == family_record.root_id)
                    {
                        family_record.root_id = recovery.active_id.clone();
                    }
                    family_record.updated_at = chrono::Utc::now().to_rfc3339();
                }
                for branch_id in &recovery.missing_branch_ids {
                    store.index.remove(branch_id);
                }
            }
            changed_family_store = Some(store);
        }
    }

    if prune_index {
        let index_path = paths::session_index_path(&codex);
        if index_path.is_file() {
            let mut kept_lines: Vec<String> = Vec::new();
            let f = fs::File::open(&index_path)?;
            for line in BufReader::new(f).lines() {
                let line = line?;
                if line.trim().is_empty() {
                    continue;
                }
                let keep = match serde_json::from_str::<Value>(&line) {
                    Ok(v) => v
                        .get("id")
                        .and_then(|x| x.as_str())
                        .map(|id| rollout_ids.contains(id))
                        .unwrap_or(true),
                    Err(_) => true,
                };
                if keep {
                    kept_lines.push(line);
                } else {
                    index_removed += 1;
                }
            }
            if !dry_run && index_removed > 0 {
                // The actual rewrite is part of the joint transaction below.
                changed_index = Some((index_path, kept_lines));
            }
        }
    }

    if prune_threads && state_db_exists {
        threads_removed = orphan_ids.len() as u32;
    }

    if !dry_run {
        let activity = crate::codex_activity::SessionActivityGuard::observe(
            &codex,
            orphan_ids
                .iter()
                .map(|id| (id.clone(), Vec::new()))
                .collect(),
        )?;
        let mut journal = MutationJournal::default();
        let family_path = paths::family_store_path(&codex);
        let state = if prune_threads && state_db_exists {
            Some(state_db::open(&codex)?)
        } else {
            None
        };
        let transaction = match state.as_ref() {
            Some(connection) => Some(rusqlite::Transaction::new_unchecked(
                connection,
                rusqlite::TransactionBehavior::Immediate,
            )?),
            None => None,
        };
        let operation = (|| -> AppResult<()> {
            activity.ensure_unchanged()?;
            if let Some(store) = changed_family_store.as_ref() {
                journal.mutate_file(&family_path, || family::save(&codex, store))?;
            }
            if let Some((index_path, kept_lines)) = changed_index.as_ref() {
                journal.mutate_file(index_path, || {
                    rewrite_lines_atomically(index_path, kept_lines)
                })?;
            }
            if prune_threads {
                if let Some(transaction) = transaction.as_ref() {
                    for id in &orphan_ids {
                        transaction.execute("DELETE FROM threads WHERE id = ?", [id])?;
                    }
                }
                if thread_project_cleanup_needed && !defer_thread_project_cleanup {
                    if let Some(receipt) =
                        crate::codex_projects::clear_thread_project_states_with_receipt(
                            &codex,
                            &orphan_ids,
                        )?
                    {
                        journal.register_project_state_receipt(receipt);
                    }
                }
            }
            inject_repair_fault("prune_after_project_state")?;
            Ok(())
        })();
        if let Err(error) = operation {
            return Err(match transaction {
                Some(transaction) => {
                    rollback_transaction_with_compensation(transaction, journal, error)
                }
                None => journal.compensate_without_transaction(error),
            });
        }
        if let Some(transaction) = transaction {
            commit_transaction_with_compensation(transaction, journal)?;
        } else {
            journal.finalize()?;
        }
    }

    Ok(OrphanPruneReport {
        index_removed,
        threads_removed,
        subagents_removed: orphan_subagent_ids.len() as u32,
        family_branches_removed,
        families_removed,
        families_recovered,
        families_normalized,
        families_skipped,
        desktop_restart_required: desktop_restart_required
            || (!dry_run && crate::codex_projects::should_defer_desktop_state_cleanup()),
        dry_run,
    })
}

// ========================= 归档来源 backfill =========================

/// D8 存量 backfill：为 ledger 中缺失的归档会话补写来源标记。
/// 扫描 `archived_sessions/` 下所有 rollout，对每个 id 推断来源（见
/// `infer_backfill_origin`），ledger 已有记录一律跳过（不覆盖既有标记）。
/// dry_run=true 只统计不写盘（与 `prune_orphan_entries` 同模式）。
pub fn backfill_archive_origins(
    codex_dir: String,
    dry_run: bool,
) -> AppResult<ArchiveOriginBackfillReport> {
    let lock = family::FamilyLock::default();
    backfill_archive_origins_with_lock(codex_dir, dry_run, &lock)
}

pub fn backfill_archive_origins_with_lock(
    codex_dir: String,
    dry_run: bool,
    lock: &family::FamilyLock,
) -> AppResult<ArchiveOriginBackfillReport> {
    family::with_lock(lock, &PathBuf::from(&codex_dir), |_g| {
        backfill_archive_origins_locked(codex_dir, dry_run)
    })
}

fn backfill_archive_origins_locked(
    codex_dir: String,
    dry_run: bool,
) -> AppResult<ArchiveOriginBackfillReport> {
    let codex = PathBuf::from(&codex_dir);
    let (mut ledger, replace_corrupt_ledger) = crate::archive_ledger::load_for_rebuild(&codex)?;
    let store = family::load(&codex)?;
    let mut report = ArchiveOriginBackfillReport::default();
    report.dry_run = dry_run;

    let rollouts = family::scan_archived_rollouts(&codex)?;
    report.scanned = rollouts.len() as u32;
    for path in &rollouts {
        let Some(identity) = read_rollout_identity(path)? else {
            continue; // 无法读出 id 的 rollout 跳过（与 prune 扫描同一容错策略）
        };
        if ledger.entries.contains_key(&identity.id) {
            report.skipped_existing += 1;
            continue;
        }
        // 子代理会话不参与归档来源登记（归档视图按设计不展示子代理，前端
        // selectSessionsForView 强制过滤）。静默跳过：不写 ledger，也不计入
        // 报告任何类别——子代理来源无法也无须推断。
        if is_subagent_source(identity.source.as_deref()) {
            continue;
        }
        let origin = infer_backfill_origin(&store, &identity.id);
        match origin {
            ArchiveOrigin::Fork => report.fork_marked += 1,
            ArchiveOrigin::ProviderSync => report.provider_sync_marked += 1,
            _ => report.unknown_marked += 1,
        }
        if !dry_run {
            // D15：孤儿会话 archived_at 从文件 mtime 派生，无法确定时留 None。
            let archived_at = path
                .metadata()
                .ok()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs() as i64);
            let source_path = path
                .strip_prefix(&codex)
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|_| path.to_string_lossy().into_owned());
            ledger.entries.insert(
                identity.id.clone(),
                ArchiveLedgerEntry {
                    session_id: identity.id.clone(),
                    origin: origin.clone(),
                    archived_at,
                    source_path: Some(source_path),
                    // backfill 不固化 sha256：存量文件未固化，保持 None（与
                    // verify_integrity 对未固化分支只查存在性的语义一致）。
                    sha256: None,
                },
            );
            // 同步 family 分支字段（与 set_archive_origin 命令语义一致）：
            // 徽标显示读分支字段、来源筛选读 ledger，两处必须一致，否则会出现
            // 徽标显示"来源未知"却按 ledger 归入其他组的矛盾（fork/manual 会话
            // 的 backfill 典型场景）。会话不属于任何 family 时 no-op。
            family::set_archive_origin_for_session(&codex, &identity.id, origin)?;
        }
    }
    if !dry_run && (!ledger.entries.is_empty() || replace_corrupt_ledger) {
        crate::archive_ledger::save_rebuilt(&codex, &ledger, replace_corrupt_ledger)?;
    }
    Ok(report)
}

/// 推断单个归档会话的来源（D8 规则，纯函数便于测试）：
/// - family 分支存在且 archive_origin 有值 → 保留原值（ProviderSync 等）
/// - family 分支存在且 note 含 `forked_from:` 前缀 → `Fork`
///   （仅用于没有显式 archive_origin 的旧数据）
/// - family 分支存在且 note 含 `cloned_from:` 前缀 → `ProviderSync`
///   （provider_sync 克隆写入 note 且不清空；旧版分支没有 archive_origin 字段，
///    clone 的 note 是唯一可区分信号——与 forked_from 同属存量近似）
/// - 其余 → `Unknown`（保守不臆测，无法区分 Manual/Official）
fn infer_backfill_origin(store: &FamilyStore, session_id: &str) -> ArchiveOrigin {
    for family in store.families.values() {
        if let Some(branch) = family.chain.iter().find(|b| b.id == session_id) {
            if let Some(origin) = &branch.archive_origin {
                return origin.clone();
            }
            if branch
                .note
                .as_deref()
                .is_some_and(|note| note.starts_with("forked_from:"))
            {
                return ArchiveOrigin::Fork;
            }
            if branch
                .note
                .as_deref()
                .is_some_and(|note| note.starts_with("cloned_from:"))
            {
                return ArchiveOrigin::ProviderSync;
            }
        }
    }
    ArchiveOrigin::Unknown
}

pub fn diagnose_claude_history_orphans(claude_dir: String) -> AppResult<HistoryOrphanReport> {
    let (history_path, session_ids) = claude_history_context(claude_dir)?;

    let mut history_rows = 0u32;
    let mut linked_rows = 0u32;
    let mut orphan_rows = 0u32;
    let mut untracked_rows = 0u32;
    let mut orphan_ids = BTreeSet::new();

    if history_path.is_file() {
        let file = fs::File::open(&history_path)?;
        for line in BufReader::new(file).lines() {
            let line = line?;
            if line.trim().is_empty() {
                continue;
            }
            history_rows += 1;
            match crate::history::line_session_id(&line) {
                Some(id) if session_ids.contains(&id) => linked_rows += 1,
                Some(id) => {
                    orphan_rows += 1;
                    orphan_ids.insert(id);
                }
                None => untracked_rows += 1,
            }
        }
    }

    Ok(HistoryOrphanReport {
        provider: "claude".to_string(),
        history_path: history_path.to_string_lossy().into_owned(),
        session_count: session_ids.len() as u32,
        history_rows,
        linked_rows,
        orphan_rows,
        untracked_rows,
        orphan_session_ids: orphan_ids.into_iter().collect(),
    })
}

pub fn prune_claude_history_orphans(
    claude_dir: String,
    dry_run: bool,
) -> AppResult<HistoryPruneReport> {
    family::with_lock(
        &family::FamilyLock::default(),
        &PathBuf::from(&claude_dir),
        |_| prune_claude_history_orphans_locked(claude_dir, dry_run),
    )
}

fn prune_claude_history_orphans_locked(
    claude_dir: String,
    dry_run: bool,
) -> AppResult<HistoryPruneReport> {
    let (history_path, session_ids) = claude_history_context(claude_dir)?;

    let mut removed_rows = 0u32;
    let mut orphan_ids = BTreeSet::new();
    let mut kept_lines = Vec::new();

    if history_path.is_file() {
        let file = fs::File::open(&history_path)?;
        for line in BufReader::new(file).lines() {
            let line = line?;
            if let Some(id) = crate::history::line_session_id(&line) {
                if !session_ids.contains(&id) {
                    removed_rows += 1;
                    orphan_ids.insert(id);
                    continue;
                }
            }
            kept_lines.push(line);
        }

        if !dry_run && removed_rows > 0 {
            rewrite_lines_atomically(&history_path, &kept_lines)?;
        }
    }

    Ok(HistoryPruneReport {
        provider: "claude".to_string(),
        history_path: history_path.to_string_lossy().into_owned(),
        removed_rows,
        dry_run,
        orphan_session_ids: orphan_ids.into_iter().collect(),
    })
}

fn claude_history_context(claude_dir: String) -> AppResult<(PathBuf, BTreeSet<String>)> {
    let claude = PathBuf::from(claude_dir);
    let session_ids = crate::claude_sessions::scan_sessions(&claude)?
        .into_iter()
        .map(|session| session.id)
        .collect::<BTreeSet<_>>();
    Ok((paths::history_path(&claude), session_ids))
}

// ========================= Claude GUI 会话列表可见性 =========================
//
// Claude Code 的 VS Code 插件（GUI）构建"历史会话"列表时，只读取每个
// projects/<项目>/<uuid>.jsonl 的头部与尾部各 64KB 窗口，并按
// customTitle → aiTitle → lastPrompt → summary → 头部窗口内首条用户消息
// 的顺序推导标题；推导不出标题的会话会被直接从列表里丢弃（CLI 的
// `claude --resume <id>` 不受影响，因为它按 id 读取完整文件）。
//
// 走中转 provider 时 AI 标题/summary 生成经常失败，而长会话 compact 后
// resume 的文件头部往往被 compact summary（isCompactSummary，被跳过）和
// 工具输出占满，导致标题链全部落空 →"CLI 里有完整对话，GUI 不显示"。
//
// 修复方式与插件自身的"重命名"完全一致：在 jsonl 末尾追加一条
// `{"type":"custom-title","sessionId":...,"customTitle":...}` 记录。

const GUI_WINDOW_BYTES: u64 = 65536;

/// 读取文件头部/尾部各 64KB 窗口（与 VS Code 插件的读取方式一致）。
fn gui_read_windows(path: &Path) -> AppResult<Option<(String, String, u64)>> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = fs::File::open(path)?;
    let size = file.metadata()?.len();
    if size == 0 {
        return Ok(None);
    }
    let head_len = size.min(GUI_WINDOW_BYTES) as usize;
    let mut head_buf = vec![0u8; head_len];
    file.read_exact(&mut head_buf)?;
    let head = String::from_utf8_lossy(&head_buf).into_owned();
    let tail = if size > GUI_WINDOW_BYTES {
        let mut tail_buf = vec![0u8; GUI_WINDOW_BYTES as usize];
        file.seek(SeekFrom::Start(size - GUI_WINDOW_BYTES))?;
        file.read_exact(&mut tail_buf)?;
        String::from_utf8_lossy(&tail_buf).into_owned()
    } else {
        head.clone()
    };
    Ok(Some((head, tail, size)))
}

/// 插件的字符串字段提取：取文本中最后一次出现的 `"key":"value"`（含转义处理）。
fn gui_last_string_field(text: &str, key: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut best: Option<String> = None;
    let mut best_idx: isize = -1;
    for pat in [format!("\"{key}\":\""), format!("\"{key}\": \"")] {
        let pat_bytes = pat.as_bytes();
        let mut from = 0usize;
        while let Some(rel) = find_subslice(&bytes[from..], pat_bytes) {
            let at = from + rel;
            let start = at + pat_bytes.len();
            let mut i = start;
            while i < bytes.len() {
                if bytes[i] == b'\\' {
                    i += 2;
                    continue;
                }
                if bytes[i] == b'"' {
                    if at as isize > best_idx {
                        let raw = String::from_utf8_lossy(&bytes[start..i]).into_owned();
                        best = Some(gui_unescape(&raw));
                        best_idx = at as isize;
                    }
                    break;
                }
                i += 1;
            }
            from = i + 1;
            if from >= bytes.len() {
                break;
            }
        }
    }
    best
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn gui_unescape(raw: &str) -> String {
    if !raw.contains('\\') {
        return raw.to_string();
    }
    serde_json::from_str::<String>(&format!("\"{raw}\"")).unwrap_or_else(|_| raw.to_string())
}

/// 插件 `a6e`：以类 XML 标签或 "[Request interrupted by user...]" 开头的文本不作为标题。
fn gui_title_skipped(text: &str) -> bool {
    let trimmed = text.trim_start();
    if let Some(rest) = trimmed.strip_prefix('<') {
        let mut chars = rest.chars();
        if let Some(first) = chars.next() {
            if first.is_ascii_lowercase() {
                let after = &rest[1..];
                let name_len = after
                    .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
                    .unwrap_or(after.len());
                if let Some(next) = after[name_len..].chars().next() {
                    if next.is_whitespace() || next == '>' {
                        return true;
                    }
                }
            }
        }
    }
    if let Some(rest) = text.strip_prefix("[Request interrupted by user") {
        if rest.contains(']') {
            return true;
        }
    }
    false
}

fn gui_tag_capture<'a>(text: &'a str, open: &str, close: &str) -> Option<&'a str> {
    let start = text.find(open)? + open.len();
    let end = text[start..].find(close)? + start;
    Some(&text[start..end])
}

/// 插件 `Aie`：从一条 user 记录提取标题候选。
fn gui_user_record_title(value: &Value, command_fallback: &mut String) -> Option<String> {
    if value.get("type").and_then(Value::as_str) != Some("user") {
        return None;
    }
    if value.get("isMeta").and_then(Value::as_bool) == Some(true)
        || value.get("isCompactSummary").and_then(Value::as_bool) == Some(true)
    {
        return None;
    }
    let message = value.get("message")?;
    if message.is_null() {
        return None;
    }
    let mut texts: Vec<String> = Vec::new();
    match message.get("content") {
        Some(Value::String(s)) => texts.push(s.clone()),
        Some(Value::Array(items)) => {
            for item in items {
                let Some(obj) = item.as_object() else {
                    continue;
                };
                match obj.get("type").and_then(Value::as_str) {
                    Some("tool_result") => return None,
                    Some("text") => {
                        if let Some(text) = obj.get("text").and_then(Value::as_str) {
                            texts.push(text.to_string());
                        }
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }
    for text in texts {
        let line = text.replace('\n', " ").trim().to_string();
        if line.is_empty() {
            continue;
        }
        if let Some(cmd) = gui_tag_capture(&line, "<command-name>", "</command-name>") {
            if command_fallback.is_empty() {
                *command_fallback = cmd.to_string();
            }
            continue;
        }
        if let Some(bash) = gui_tag_capture(&line, "<bash-input>", "</bash-input>") {
            return Some(format!("! {}", bash.trim()));
        }
        if gui_title_skipped(&line) {
            continue;
        }
        let truncated: String = if line.chars().count() > 200 {
            format!("{}…", line.chars().take(200).collect::<String>().trim_end())
        } else {
            line
        };
        return Some(truncated);
    }
    None
}

/// 插件 `jie`：在头部窗口内逐行寻找首条可作标题的用户消息。
fn gui_head_title(head: &str) -> Option<String> {
    let mut command_fallback = String::new();
    for line in head.split('\n') {
        if !line.contains("\"type\":\"user\"") && !line.contains("\"type\": \"user\"") {
            continue;
        }
        if line.contains("\"tool_result\"") {
            continue;
        }
        if line.contains("\"isMeta\":true") || line.contains("\"isMeta\": true") {
            continue;
        }
        if line.contains("\"isCompactSummary\":true") || line.contains("\"isCompactSummary\": true")
        {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if let Some(title) = gui_user_record_title(&value, &mut command_fallback) {
            return Some(title);
        }
    }
    if command_fallback.is_empty() {
        None
    } else {
        Some(command_fallback)
    }
}

/// 复刻插件 fetchSessions 的标题推导链；返回 None 即该会话在 GUI 列表中不可见。
fn gui_visible_title(head: &str, tail: &str) -> Option<String> {
    let named = gui_last_string_field(tail, "customTitle")
        .or_else(|| gui_last_string_field(head, "customTitle"))
        .or_else(|| gui_last_string_field(tail, "aiTitle"))
        .or_else(|| gui_last_string_field(head, "aiTitle"));
    if let Some(title) = named.filter(|t| !t.is_empty()) {
        return Some(title);
    }
    if let Some(title) = gui_last_string_field(tail, "lastPrompt").filter(|t| !t.is_empty()) {
        return Some(title);
    }
    if let Some(title) = gui_last_string_field(tail, "summary").filter(|t| !t.is_empty()) {
        return Some(title);
    }
    gui_head_title(head).filter(|t| !t.is_empty())
}

fn is_session_uuid(name: &str) -> bool {
    let bytes = name.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    for (i, b) in bytes.iter().enumerate() {
        match i {
            8 | 13 | 18 | 23 => {
                if *b != b'-' {
                    return false;
                }
            }
            _ => {
                if !b.is_ascii_hexdigit() {
                    return false;
                }
            }
        }
    }
    true
}

fn first_line_is_sidechain(head: &str) -> bool {
    let first = head.split('\n').next().unwrap_or(head);
    first.contains("\"isSidechain\":true") || first.contains("\"isSidechain\": true")
}

pub fn diagnose_claude_gui_visibility(claude_dir: String) -> AppResult<GuiVisibilityReport> {
    let claude = PathBuf::from(&claude_dir);
    let projects_root = paths::claude_projects_dir(&claude);

    let mut scanned = 0u32;
    let mut visible = 0u32;
    let mut sidechain = 0u32;
    let mut empty = 0u32;
    let mut unfixable = 0u32;
    let mut invisible_paths: Vec<(PathBuf, String, String)> = Vec::new();

    if projects_root.is_dir() {
        for project in fs::read_dir(&projects_root)? {
            let project = project?;
            let project_path = project.path();
            if !project_path.is_dir() {
                continue;
            }
            let project_dir = project.file_name().to_string_lossy().into_owned();
            for entry in fs::read_dir(&project_path)? {
                let entry = entry?;
                let path = entry.path();
                if !path.is_file() {
                    continue;
                }
                let name = entry.file_name().to_string_lossy().into_owned();
                let Some(stem) = name.strip_suffix(".jsonl") else {
                    continue;
                };
                if !is_session_uuid(stem) {
                    continue;
                }
                scanned += 1;
                let Some((head, tail, _size)) = gui_read_windows(&path)? else {
                    empty += 1;
                    continue;
                };
                if first_line_is_sidechain(&head) {
                    sidechain += 1;
                    continue;
                }
                if gui_visible_title(&head, &tail).is_some() {
                    visible += 1;
                    continue;
                }
                invisible_paths.push((path, project_dir.clone(), stem.to_string()));
            }
        }
    }

    let mut issues = Vec::new();
    if !invisible_paths.is_empty() {
        let summaries: HashMap<String, crate::models::SessionSummary> =
            crate::claude_sessions::scan_sessions(&claude)?
                .into_iter()
                .map(|s| (s.rollout_path.clone(), s))
                .collect();
        for (path, project_dir, stem) in invisible_paths {
            let key = path.to_string_lossy().into_owned();
            let Some(summary) = summaries.get(&key) else {
                unfixable += 1;
                continue;
            };
            // 标题必须来自会话内容（用户消息 / 标题记录），而不是 id 或目录名兜底，
            // 否则补写出来的是没有意义的占位标题。
            let content_derived = !summary.first_user_message.is_empty()
                || (summary.title != summary.id && summary.title != summary.cwd_display);
            if !content_derived || summary.title.is_empty() {
                unfixable += 1;
                continue;
            }
            issues.push(GuiVisibilityIssue {
                session_id: if summary.id.is_empty() {
                    stem
                } else {
                    summary.id.clone()
                },
                path: key,
                project_dir,
                cwd: summary.cwd.clone(),
                proposed_title: summary.title.clone(),
                updated_at: summary.updated_at,
                file_size: summary.rollout_bytes,
            });
        }
    }
    issues.sort_by_key(|issue| std::cmp::Reverse(issue.updated_at));

    Ok(GuiVisibilityReport {
        provider: "claude".to_string(),
        projects_root: projects_root.to_string_lossy().into_owned(),
        scanned_sessions: scanned,
        visible_sessions: visible,
        sidechain_sessions: sidechain,
        empty_sessions: empty,
        unfixable_sessions: unfixable,
        issues,
    })
}

pub fn repair_claude_gui_visibility(
    claude_dir: String,
    dry_run: bool,
    session_ids: Option<Vec<String>>,
) -> AppResult<GuiVisibilityFixReport> {
    family::with_lock(
        &family::FamilyLock::default(),
        &PathBuf::from(&claude_dir),
        |_| repair_claude_gui_visibility_locked(claude_dir, dry_run, session_ids),
    )
}

fn repair_claude_gui_visibility_locked(
    claude_dir: String,
    dry_run: bool,
    session_ids: Option<Vec<String>>,
) -> AppResult<GuiVisibilityFixReport> {
    let report = diagnose_claude_gui_visibility(claude_dir)?;
    let filter: Option<BTreeSet<String>> = session_ids.map(|ids| ids.into_iter().collect());

    let mut fixed = 0u32;
    let mut skipped = 0u32;
    let mut fixed_ids = Vec::new();
    let mut errors = Vec::new();

    for issue in &report.issues {
        if let Some(filter) = &filter {
            if !filter.contains(&issue.session_id) {
                skipped += 1;
                continue;
            }
        }
        if !dry_run {
            if let Err(err) = append_custom_title(
                Path::new(&issue.path),
                &issue.session_id,
                &issue.proposed_title,
            ) {
                errors.push(format!("{}: {}", issue.session_id, err));
                continue;
            }
        }
        fixed += 1;
        fixed_ids.push(issue.session_id.clone());
    }

    Ok(GuiVisibilityFixReport {
        provider: "claude".to_string(),
        fixed,
        skipped,
        dry_run,
        fixed_session_ids: fixed_ids,
        errors,
    })
}

/// 与 VS Code 插件"重命名会话"的写入格式一致：
/// 在 jsonl 末尾追加一行 `{"type":"custom-title","sessionId":...,"customTitle":...}`。
pub(crate) fn append_custom_title(path: &Path, session_id: &str, title: &str) -> AppResult<()> {
    use std::io::{Read, Seek, SeekFrom};
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_file() || crate::path_safety::metadata_is_link_or_reparse(&metadata) {
        return Err(AppError::Path(format!(
            "Claude 会话路径不是普通文件或属于链接/junction: {}",
            path.to_string_lossy()
        )));
    }
    let expected = atomic_file::fingerprint(path)?;
    let needs_newline = {
        let mut file = fs::File::open(path)?;
        let size = file.metadata()?.len();
        if size == 0 {
            false
        } else {
            file.seek(SeekFrom::Start(size - 1))?;
            let mut last = [0u8; 1];
            file.read_exact(&mut last)?;
            last[0] != b'\n'
        }
    };
    let record = serde_json::json!({
        "type": "custom-title",
        "sessionId": session_id,
        "customTitle": title,
    });
    atomic_file::replace_with_writer_if_unchanged(path, &expected, |target| {
        let mut source = fs::File::open(path)?;
        std::io::copy(&mut source, target)?;
        if needs_newline {
            target.write_all(b"\n")?;
        }
        target.write_all(record.to_string().as_bytes())?;
        target.write_all(b"\n")?;
        Ok(())
    })
}

fn salvage_id_from_filename(p: &Path) -> Option<String> {
    // 形如 rollout-2024-10-01T12-34-56-<uuid>.jsonl
    let stem = p.file_stem()?.to_string_lossy().into_owned();
    let parts: Vec<&str> = stem.rsplitn(2, '-').collect();
    if parts.len() != 2 {
        return None;
    }
    let candidate = parts[0];
    // 简单校验：非空且包含连字符/字母数字
    if candidate.len() >= 8 && candidate.chars().any(|c| c.is_ascii_alphabetic()) {
        Some(candidate.to_string())
    } else {
        None
    }
}

// ========================= 重建 threads 表 =========================

/// threads 表的基础列（旧版 Codex App 的 schema；新版新增列见 THREADS_OPTIONAL_COLS）
const THREADS_COLS: &[&str] = &[
    "id",
    "rollout_path",
    "created_at",
    "updated_at",
    "source",
    "model_provider",
    "cwd",
    "title",
    "sandbox_policy",
    "approval_mode",
    "tokens_used",
    "has_user_event",
    "archived",
    "archived_at",
    "git_sha",
    "git_branch",
    "git_origin_url",
    "cli_version",
    "first_user_message",
    "agent_nickname",
    "agent_role",
    "memory_mode",
    "model",
    "reasoning_effort",
    "agent_path",
    "created_at_ms",
    "updated_at_ms",
];

/// 新版 Codex App（内置 codex-rs 0.144.x 起）通过迁移新增的 threads 列。
/// 官方 App 的会话列表查询带 `preview <> ''` 谓词（对应库内 idx_threads_visible_*
/// 部分索引），preview 为空的行在 App 中不可见，因此目标库存在这些列时必须写入；
/// 旧版库没有这些列，写入前需按实际表结构过滤，避免 INSERT 报未知列错误。
const THREADS_OPTIONAL_COLS: &[&str] = &[
    "preview",
    "thread_source",
    "recency_at",
    "recency_at_ms",
    "history_mode",
    "name",
    "originator",
    "creator_user_id",
    "creator_account_id",
];

/// threads 表当前实际存在的列名（按建表顺序）。
pub(crate) fn threads_table_columns(state: &rusqlite::Connection) -> AppResult<Vec<String>> {
    let mut stmt = state.prepare("PRAGMA table_info(threads)")?;
    let mut rows = stmt.query([])?;
    let mut cols = Vec::new();
    while let Some(row) = rows.next()? {
        cols.push(row.get::<_, String>(1)?);
    }
    Ok(cols)
}

/// upsert 实际写入的列：已知列（固定 + 可选）与目标表结构的交集。
fn effective_threads_cols(state: &rusqlite::Connection) -> AppResult<Vec<&'static str>> {
    let existing: std::collections::HashSet<String> =
        threads_table_columns(state)?.into_iter().collect();
    let cols: Vec<&'static str> = THREADS_COLS
        .iter()
        .chain(THREADS_OPTIONAL_COLS.iter())
        .copied()
        .filter(|name| existing.contains(*name))
        .collect();
    if !cols.contains(&"id") || !cols.contains(&"rollout_path") {
        return Err(AppError::InvalidCodexDir(
            "threads 表缺少 id/rollout_path 列，无法同步会话".into(),
        ));
    }
    Ok(cols)
}

pub fn rebuild_threads_table(codex_dir: String, dry_run: bool) -> AppResult<ThreadsRebuildReport> {
    family::with_lock(
        &family::FamilyLock::default(),
        &PathBuf::from(&codex_dir),
        |_| rebuild_threads_table_locked(codex_dir, dry_run),
    )
}

fn rebuild_threads_table_locked(
    codex_dir: String,
    dry_run: bool,
) -> AppResult<ThreadsRebuildReport> {
    let codex = PathBuf::from(&codex_dir);
    let active_rollouts = family::scan_rollouts(&codex)?;
    let archived_rollouts = family::scan_archived_rollouts(&codex)?;
    let mut scanned = 0u32;
    let mut skipped = 0u32;
    let mut errors: Vec<String> = Vec::new();

    if !paths::state_db_path(&codex)?.is_file() {
        return Err(AppError::InvalidCodexDir(format!(
            "state_5.sqlite 不存在: {}",
            paths::state_db_path(&codex)?.to_string_lossy()
        )));
    }

    let state = state_db::open(&codex)?;
    let effective_cols = effective_threads_cols(&state)?;
    // 分页会话的存根与延续文件共用同一 id；threads 行必须指向延续文件。
    let mut planned_by_id = BTreeMap::new();

    for (p, archived) in active_rollouts
        .iter()
        .map(|p| (p, false))
        .chain(archived_rollouts.iter().map(|p| (p, true)))
    {
        scanned += 1;
        match thread_values_from_rollout(&codex, p, archived, &effective_cols) {
            Ok(Some(row)) => {
                prefer_continuation_entry(
                    &mut planned_by_id,
                    row.id,
                    row.values,
                    row.updated_at_ms,
                    p,
                );
            }
            Ok(None) => skipped += 1,
            Err(e) => {
                errors.push(format!("{}: {}", p.to_string_lossy(), e));
                skipped += 1;
            }
        }
    }

    let upserted = planned_by_id.len() as u32;
    if !dry_run {
        let transaction =
            rusqlite::Transaction::new_unchecked(&state, rusqlite::TransactionBehavior::Immediate)?;
        for (values, _, _) in planned_by_id.values() {
            upsert_thread_values(&transaction, &effective_cols, values)?;
        }
        transaction.commit()?;
    }

    Ok(ThreadsRebuildReport {
        scanned,
        upserted,
        skipped,
        dry_run,
        errors,
    })
}

fn ensure_state_db_exists(codex: &Path) -> AppResult<()> {
    let path = paths::state_db_path(codex)?;
    if path.is_file() {
        return Ok(());
    }
    Err(AppError::InvalidCodexDir(format!(
        "state_5.sqlite 不存在，无法同步会话可见性: {}",
        path.to_string_lossy()
    )))
}

fn threads_upsert_sql(cols: &[&str]) -> String {
    let placeholders = (0..cols.len()).map(|_| "?").collect::<Vec<_>>().join(",");
    let cols_sql = cols.join(",");
    let update_sql = cols
        .iter()
        .filter(|c| **c != "id")
        .map(|c| match *c {
            // title/name 都不是 rollout 的可靠来源；行已存在时不得用派生值覆盖
            // 非空标题或显式名称，否则官方 App 生成标题/用户重命名会丢失。
            "title" | "name" => format!(
                "{c}=CASE WHEN TRIM(COALESCE(threads.{c},''))='' \
                 THEN excluded.{c} ELSE threads.{c} END"
            ),
            // recency 是 SQLite 独立维护的列表排序水位；重扫旧 rollout 不能倒退它。
            "recency_at" | "recency_at_ms" => format!("{c}=threads.{c}"),
            // 空 preview 不能把原本可见的会话从新版官方列表中隐藏。
            "preview" => {
                "preview=COALESCE(NULLIF(excluded.preview,''), threads.preview)".to_string()
            }
            // 显式 Git/身份元数据更新只存在数据库中，陈旧 rollout 不得覆盖非空值。
            "git_sha" | "git_branch" | "git_origin_url" | "originator" | "creator_user_id"
            | "creator_account_id" => {
                format!("{c}=COALESCE(threads.{c}, excluded.{c})")
            }
            _ => format!("{c}=excluded.{c}"),
        })
        .collect::<Vec<_>>()
        .join(",");
    format!("INSERT INTO threads ({cols_sql}) VALUES ({placeholders}) ON CONFLICT(id) DO UPDATE SET {update_sql}")
}

struct ThreadRolloutValues {
    id: String,
    updated_at_ms: i64,
    values: Vec<Value>,
}

fn thread_values_from_rollout(
    codex: &Path,
    rollout: &Path,
    archived: bool,
    cols: &[&str],
) -> AppResult<Option<ThreadRolloutValues>> {
    let brief = match read_rollout_brief(codex, rollout)? {
        Some(b) => b,
        None => return Ok(None),
    };
    let meta = family::read_session_meta(rollout)?;
    let payload = meta.get("payload").cloned().unwrap_or(Value::Null);
    let title = brief
        .first_user_message
        .chars()
        .take(80)
        .collect::<String>();
    let updated = if brief.updated_at_ms > 0 {
        brief.updated_at_ms
    } else {
        chrono::Utc::now().timestamp_millis()
    };
    let created = if brief.created_at_ms > 0 {
        brief.created_at_ms
    } else {
        updated
    };
    let archived_at = if archived {
        fs::metadata(rollout)
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64)
            .unwrap_or_else(|| chrono::Utc::now().timestamp())
    } else {
        0
    };

    Ok(Some(ThreadRolloutValues {
        id: brief.id.clone(),
        updated_at_ms: brief.updated_at_ms.max(brief.created_at_ms),
        values: cols
            .iter()
            .map(|name| match *name {
                "id" => Value::String(brief.id.clone()),
                "rollout_path" => Value::String(brief.path.to_string_lossy().into_owned()),
                "created_at" => Value::from(created / 1000),
                "updated_at" => Value::from(updated / 1000),
                "created_at_ms" => Value::from(created),
                "updated_at_ms" => Value::from(updated),
                "recency_at" => Value::from(updated / 1000),
                "recency_at_ms" => Value::from(updated),
                "cwd" => Value::String(
                    brief
                        .cwd
                        .clone()
                        .or_else(|| metadata_string_field(&payload, "cwd"))
                        .unwrap_or_default(),
                ),
                "source" => Value::String(desktop_visible_source(&payload)),
                "model_provider" => Value::String(
                    brief
                        .model_provider
                        .clone()
                        .or_else(|| metadata_string_field(&payload, "model_provider"))
                        .unwrap_or_else(|| DEFAULT_PROVIDER.to_string()),
                ),
                "sandbox_policy" => Value::String(
                    brief
                        .sandbox_policy
                        .clone()
                        .unwrap_or_else(|| DEFAULT_SANDBOX_POLICY.to_string()),
                ),
                "approval_mode" => Value::String(
                    brief
                        .approval_mode
                        .clone()
                        .unwrap_or_else(|| DEFAULT_APPROVAL_MODE.to_string()),
                ),
                "memory_mode" => Value::String(
                    brief
                        .memory_mode
                        .clone()
                        .unwrap_or_else(|| DEFAULT_MEMORY_MODE.to_string()),
                ),
                "title" => Value::String(title.clone()),
                "first_user_message" => Value::String(brief.first_user_message.clone()),
                "has_user_event" => Value::from(1i64),
                "archived" => Value::from(if archived { 1i64 } else { 0i64 }),
                "archived_at" if archived => Value::from(archived_at),
                "archived_at" => Value::Null,
                "tokens_used" => Value::from(brief.tokens_used),
                "cli_version" => Value::String(
                    metadata_string_field(&payload, "cli_version").unwrap_or_default(),
                ),
                "model" => brief
                    .model
                    .clone()
                    .map(Value::String)
                    .unwrap_or(Value::Null),
                "reasoning_effort" => brief
                    .reasoning_effort
                    .clone()
                    .map(Value::String)
                    .unwrap_or(Value::Null),
                "git_sha" => metadata_git_field(&payload, "git_sha", "commit_hash")
                    .map(Value::String)
                    .unwrap_or(Value::Null),
                "git_branch" => metadata_git_field(&payload, "git_branch", "branch")
                    .map(Value::String)
                    .unwrap_or(Value::Null),
                "git_origin_url" => {
                    metadata_git_field(&payload, "git_origin_url", "repository_url")
                        .map(Value::String)
                        .unwrap_or(Value::Null)
                }
                "history_mode" => Value::String(
                    metadata_string_field(&payload, "history_mode")
                        .unwrap_or_else(|| "legacy".to_string()),
                ),
                // 官方 name 是可选的用户命名；rollout 本身不保存该值，后续从源 threads 行继承。
                "name" => Value::Null,
                // 官方 App 列表要求 preview 非空才可见；与 App 约定一致取首条用户消息。
                "preview" => Value::String(brief.first_user_message.clone()),
                "thread_source" => {
                    let source = desktop_visible_source(&payload);
                    Value::String(
                        if is_subagent_source(Some(source.as_str())) {
                            "subagent"
                        } else {
                            "user"
                        }
                        .to_string(),
                    )
                }
                _ => payload.get(*name).cloned().unwrap_or(Value::Null),
            })
            .collect(),
    }))
}

fn bind_thread_values(values: &[Value]) -> Vec<Box<dyn rusqlite::ToSql>> {
    values
        .iter()
        .map(|v| match v {
            Value::Null => Box::new(Option::<String>::None) as Box<dyn rusqlite::ToSql>,
            Value::Bool(b) => Box::new(if *b { 1i64 } else { 0i64 }),
            Value::Number(n) => {
                if let Some(i) = n.as_i64() {
                    Box::new(i) as Box<dyn rusqlite::ToSql>
                } else if let Some(f) = n.as_f64() {
                    Box::new(f) as Box<dyn rusqlite::ToSql>
                } else {
                    Box::new(n.to_string()) as Box<dyn rusqlite::ToSql>
                }
            }
            Value::String(s) => Box::new(s.clone()) as Box<dyn rusqlite::ToSql>,
            other => Box::new(other.to_string()) as Box<dyn rusqlite::ToSql>,
        })
        .collect()
}

fn upsert_thread_values(
    state: &rusqlite::Connection,
    cols: &[&str],
    values: &[Value],
) -> AppResult<()> {
    let sql = threads_upsert_sql(cols);
    let mut stmt = state.prepare(&sql)?;
    let boxed = bind_thread_values(values);
    let refs: Vec<&dyn rusqlite::ToSql> = boxed.iter().map(|value| value.as_ref()).collect();
    stmt.execute(refs.as_slice())?;
    Ok(())
}

pub(crate) fn upsert_thread_from_rollout(
    codex: &Path,
    state: &rusqlite::Connection,
    rollout: &Path,
    archived: bool,
) -> AppResult<bool> {
    let cols = effective_threads_cols(state)?;
    let values = match thread_values_from_rollout(codex, rollout, archived, &cols)? {
        Some(values) => values,
        None => return Ok(false),
    };
    upsert_thread_values(state, &cols, &values.values)?;
    Ok(true)
}

fn sync_thread_from_rollout(
    codex: &Path,
    state: &rusqlite::Connection,
    rollout: &Path,
) -> AppResult<()> {
    if upsert_thread_from_rollout(codex, state, rollout, false)? {
        return Ok(());
    }
    Err(AppError::InvalidCodexDir(format!(
        "rollout 缺少有效 session_meta.id，无法同步 threads: {}",
        rollout.to_string_lossy()
    )))
}

/// 把源会话的 threads.title/name 带到克隆/fork 出的新分支。
///
/// 新 id 的行由 rollout 派生，不带过来的话切换 provider 后侧栏名称会退回
/// “首条消息”。源行对应字段为空时不覆盖新行的派生值。
fn carry_thread_title(
    state: &rusqlite::Connection,
    source_id: &str,
    new_id: &str,
) -> AppResult<()> {
    let has_name = threads_table_columns(state)?
        .iter()
        .any(|column| column == "name");
    let sql = if has_name {
        "UPDATE threads
         SET title = CASE
                 WHEN EXISTS (SELECT 1 FROM threads WHERE id = ?1 AND TRIM(COALESCE(title,'')) <> '')
                 THEN (SELECT title FROM threads WHERE id = ?1)
                 ELSE title
             END,
             name = CASE
                 WHEN EXISTS (SELECT 1 FROM threads WHERE id = ?1 AND TRIM(COALESCE(name,'')) <> '')
                 THEN (SELECT name FROM threads WHERE id = ?1)
                 ELSE name
             END
         WHERE id = ?2"
    } else {
        "UPDATE threads SET title = (SELECT title FROM threads WHERE id = ?1)
         WHERE id = ?2
           AND EXISTS (SELECT 1 FROM threads WHERE id = ?1 AND TRIM(COALESCE(title,'')) <> '')"
    };
    state.execute(sql, rusqlite::params![source_id, new_id])?;
    Ok(())
}

fn thread_display_name(state: &rusqlite::Connection, id: &str) -> AppResult<Option<String>> {
    let has_name = threads_table_columns(state)?
        .iter()
        .any(|column| column == "name");
    let sql = if has_name {
        "SELECT COALESCE(NULLIF(TRIM(name), ''), NULLIF(TRIM(title), ''), '')
         FROM threads WHERE id = ?"
    } else {
        "SELECT COALESCE(NULLIF(TRIM(title), ''), '') FROM threads WHERE id = ?"
    };
    match state.query_row(sql, [id], |row| row.get::<_, String>(0)) {
        Ok(name) if !name.is_empty() => Ok(Some(name)),
        Ok(_) | Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn require_thread_row(state: &rusqlite::Connection, id: &str) -> AppResult<()> {
    match state.query_row("SELECT 1 FROM threads WHERE id = ?", [id], |_| Ok(())) {
        Ok(()) => Ok(()),
        Err(rusqlite::Error::QueryReturnedNoRows) => {
            Err(AppError::NotFound(format!("threads 中未找到 id: {}", id)))
        }
        Err(e) => Err(e.into()),
    }
}

fn mark_thread_archived(
    state: &rusqlite::Connection,
    id: &str,
    archived_rollout_path: &Path,
) -> AppResult<()> {
    let now = chrono::Utc::now().timestamp();
    let rows = state.execute(
        "UPDATE threads SET archived = 1, archived_at = ?, rollout_path = ? WHERE id = ?",
        rusqlite::params![now, archived_rollout_path.to_string_lossy(), id],
    )?;
    if rows == 0 {
        return Err(AppError::NotFound(format!("threads 中未找到 id: {}", id)));
    }
    Ok(())
}

fn remove_index_line(codex: &Path, id: &str) -> AppResult<()> {
    let path = paths::session_index_path(codex);
    if !path.is_file() {
        return Ok(());
    }
    let expected = atomic_file::fingerprint(&path)?;
    let content = fs::read_to_string(&path)?;
    let mut kept = Vec::new();
    let mut removed = false;
    for line in content.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let keep = match serde_json::from_str::<Value>(line) {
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
    atomic_file::replace_with_writer_if_unchanged(&path, &expected, |file| {
        for line in kept {
            writeln!(file, "{line}")?;
        }
        Ok(())
    })?;
    Ok(())
}

#[derive(Debug, Clone)]
struct ThreadRepairState {
    rollout_path: Option<String>,
    model_provider: Option<String>,
    source: Option<String>,
    archived: bool,
}

struct RepairScanContext {
    thread_states: BTreeMap<String, ThreadRepairState>,
    index_ids: BTreeSet<String>,
}

impl RepairScanContext {
    fn read(codex: &Path) -> AppResult<Self> {
        Ok(Self {
            thread_states: read_thread_state_map(codex)?,
            index_ids: read_session_index_ids(codex)?,
        })
    }
}

fn read_thread_states_for_ids<'a>(
    codex: &Path,
    ids: impl IntoIterator<Item = &'a str>,
) -> AppResult<BTreeMap<String, ThreadRepairState>> {
    use rusqlite::OptionalExtension;
    let mut states = BTreeMap::new();
    if !paths::state_db_path(codex)?.is_file() {
        return Ok(states);
    }
    let conn = state_db::open_ro(codex)?;
    let snapshot = conn.unchecked_transaction()?;
    let mut stmt = snapshot.prepare("SELECT rollout_path, model_provider, source, COALESCE(archived,0) FROM threads WHERE id=?1")?;
    for id in ids {
        crate::operation_metrics::record(|c| c.local_thread_queries += 1);
        if let Some(state) = stmt
            .query_row([id], |row| {
                Ok(ThreadRepairState {
                    rollout_path: row.get(0)?,
                    model_provider: row.get(1)?,
                    source: row.get(2)?,
                    archived: row.get::<_, i64>(3)? != 0,
                })
            })
            .optional()?
        {
            states.insert(id.to_owned(), state);
        }
    }
    Ok(states)
}

fn read_thread_state_map(codex: &Path) -> AppResult<BTreeMap<String, ThreadRepairState>> {
    crate::operation_metrics::record(|c| c.thread_table_scans += 1);
    let mut out = BTreeMap::new();
    if !paths::state_db_path(codex)?.is_file() {
        return Ok(out);
    }
    let conn = state_db::open_ro(codex)?;
    let mut stmt = conn.prepare(
        "SELECT id, rollout_path, model_provider, source, COALESCE(archived,0) FROM threads",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            ThreadRepairState {
                rollout_path: r.get::<_, Option<String>>(1)?,
                model_provider: r.get::<_, Option<String>>(2)?,
                source: r.get::<_, Option<String>>(3)?,
                archived: r.get::<_, i64>(4)? != 0,
            },
        ))
    })?;
    for row in rows {
        let (id, state) = row?;
        out.insert(id, state);
    }
    Ok(out)
}

pub(crate) fn read_session_index_ids(codex: &Path) -> AppResult<BTreeSet<String>> {
    crate::operation_metrics::record(|c| c.index_scans += 1);
    let path = paths::session_index_path(codex);
    let mut ids = BTreeSet::new();
    if !path.is_file() {
        return Ok(ids);
    }
    for (line_no, line) in BufReader::new(fs::File::open(&path)?).lines().enumerate() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let value: Value = serde_json::from_str(&line).map_err(|error| {
            AppError::Other(format!(
                "session_index.jsonl 第 {} 行损坏: {error}",
                line_no + 1
            ))
        })?;
        let id = value
            .get("id")
            .or_else(|| value.get("session_id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .ok_or_else(|| {
                AppError::Other(format!(
                    "session_index.jsonl 第 {} 行缺少有效 id",
                    line_no + 1
                ))
            })?;
        ids.insert(id.to_string());
    }
    Ok(ids)
}

fn rollout_is_usable_provider_session(
    codex: &Path,
    states: &BTreeMap<String, ThreadRepairState>,
    index_ids: &BTreeSet<String>,
    id: &str,
    expected_provider: &str,
    rollout: &Path,
) -> AppResult<bool> {
    let Some(state) = states.get(id) else {
        return Ok(false);
    };
    rollout_record_is_usable_provider(
        codex,
        id,
        expected_provider,
        rollout,
        state.rollout_path.as_deref(),
        state.model_provider.as_deref(),
        state.source.as_deref(),
        state.archived,
        index_ids.contains(id),
    )
}

fn usable_family_branch_rollout(
    codex: &Path,
    states: &BTreeMap<String, ThreadRepairState>,
    index_ids: &BTreeSet<String>,
    branch: &FamilyBranch,
    expected_provider: &str,
) -> AppResult<Option<PathBuf>> {
    let relative = paths::checked_relative_path(&branch.rollout_relpath)?;
    if !relative.starts_with("sessions") {
        return Ok(None);
    }
    let Some(state) = states.get(&branch.id) else {
        return Ok(None);
    };
    usable_recorded_provider_rollout(
        codex,
        &branch.id,
        expected_provider,
        state.rollout_path.as_deref(),
        state.model_provider.as_deref(),
        state.source.as_deref(),
        state.archived,
        index_ids.contains(&branch.id),
    )
}

pub(crate) fn thread_fields_match_usable_provider(
    provider: Option<&str>,
    source: Option<&str>,
    archived: bool,
    expected: &str,
) -> bool {
    provider == Some(expected) && is_desktop_visible_source(source) && !archived
}

/// 解析并核对 threads 当前指向的可用 provider 文件。
///
/// 分页续写后 family 的旧路径可能已过期；可用性由当前文件的身份和
/// provider 决定，后续操作也应使用这个经过核对的路径。
#[allow(clippy::too_many_arguments)]
pub(crate) fn usable_recorded_provider_rollout(
    codex: &Path,
    id: &str,
    expected_provider: &str,
    recorded_rollout_path: Option<&str>,
    recorded_provider: Option<&str>,
    recorded_source: Option<&str>,
    archived: bool,
    indexed: bool,
) -> AppResult<Option<PathBuf>> {
    let Some(recorded) = recorded_rollout_path else {
        return Ok(None);
    };
    let rollout = paths::host_path_from_codex_record(codex, recorded);
    let rollout = match crate::rollout_io::resolve(&rollout) {
        Ok(path) => path,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let sessions = paths::sessions_dir(codex);
    if !rollout.is_file()
        || !sessions.is_dir()
        || !rollout
            .canonicalize()?
            .starts_with(sessions.canonicalize()?)
    {
        return Ok(None);
    }
    Ok(rollout_record_is_usable_provider(
        codex,
        id,
        expected_provider,
        &rollout,
        recorded_rollout_path,
        recorded_provider,
        recorded_source,
        archived,
        indexed,
    )?
    .then_some(rollout))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn rollout_record_is_usable_provider(
    codex: &Path,
    id: &str,
    expected_provider: &str,
    rollout: &Path,
    recorded_rollout_path: Option<&str>,
    recorded_provider: Option<&str>,
    recorded_source: Option<&str>,
    archived: bool,
    indexed: bool,
) -> AppResult<bool> {
    if !thread_fields_match_usable_provider(
        recorded_provider,
        recorded_source,
        archived,
        expected_provider,
    ) || !indexed
        || crate::rollout_io::resolve(rollout).is_err()
    {
        return Ok(false);
    }
    let Some(recorded_rollout_path) = recorded_rollout_path else {
        return Ok(false);
    };
    let recorded_path = paths::host_path_from_codex_record(codex, recorded_rollout_path);
    if !crate::rollout_io::same_file(&recorded_path, rollout).unwrap_or(false) {
        return Ok(false);
    }
    let Some(identity) = read_rollout_identity(rollout)? else {
        return Ok(false);
    };
    // The verified threads row is current; session_meta retains the creation provider.
    Ok(identity.id == id)
}

fn thread_state_is_subagent(states: &BTreeMap<String, ThreadRepairState>, id: &str) -> bool {
    states
        .get(id)
        .is_some_and(|state| is_subagent_source(state.source.as_deref()))
}

// ========================= Provider 克隆 =========================

pub(crate) fn new_session_id() -> String {
    // 与 codex protocol::ThreadId::new() 等价：UUIDv7（毫秒时间序 + 随机）
    use std::time::{SystemTime, UNIX_EPOCH};
    let ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    let mut bytes = [0u8; 16];
    bytes[0] = ((ms >> 40) & 0xFF) as u8;
    bytes[1] = ((ms >> 32) & 0xFF) as u8;
    bytes[2] = ((ms >> 24) & 0xFF) as u8;
    bytes[3] = ((ms >> 16) & 0xFF) as u8;
    bytes[4] = ((ms >> 8) & 0xFF) as u8;
    bytes[5] = (ms & 0xFF) as u8;
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let rnd =
        nanos ^ ((std::process::id() as u128).rotate_left(17)) ^ ((ms as u128).rotate_left(37));
    for (i, b) in rnd.to_le_bytes().iter().enumerate().take(10) {
        bytes[6 + i] = *b;
    }
    bytes[6] = (bytes[6] & 0x0F) | 0x70; // version 7
    bytes[8] = (bytes[8] & 0x3F) | 0x80; // RFC4122 variant
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0], bytes[1], bytes[2], bytes[3],
        bytes[4], bytes[5],
        bytes[6], bytes[7],
        bytes[8], bytes[9],
        bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15]
    )
}

/// 与 codex 原生 recorder 一致：sessions/YYYY/MM/DD/rollout-<ts>-<uuid>.jsonl
/// 文件名时间戳与 UUID 一一对应；调用方传入新生成的 UUIDv7 与对应时间。
pub(crate) fn build_clone_path(
    codex_dir: &Path,
    new_id: &str,
    ts: &chrono::DateTime<chrono::Utc>,
) -> PathBuf {
    let dir = codex_dir
        .join("sessions")
        .join(ts.format("%Y").to_string())
        .join(ts.format("%m").to_string())
        .join(ts.format("%d").to_string());
    let stem = format!("rollout-{}-{}", ts.format("%Y-%m-%dT%H-%M-%S"), new_id);
    dir.join(format!("{}.jsonl", stem))
}

/// 验证生成的文件名能被 codex 的 parse_timestamp_uuid_from_filename 解析。
pub(crate) fn validate_rollout_filename(path: &Path) -> AppResult<()> {
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .ok_or_else(|| AppError::Other("rollout 路径缺少文件名".into()))?;
    let rest = stem
        .strip_prefix("rollout-")
        .ok_or_else(|| AppError::Other(format!("rollout 文件名缺少前缀: {}", stem)))?;
    if rest.len() < 37 {
        return Err(AppError::Other(format!(
            "rollout 文件名过短无法解析: {}",
            stem
        )));
    }
    let (ts_part, uuid_part) = rest.split_at(rest.len() - 37);
    if !uuid_part.starts_with('-') {
        return Err(AppError::Other(format!(
            "rollout 文件名 UUID 段格式异常: {}",
            stem
        )));
    }
    let uuid_str = &uuid_part[1..];
    // UUID 必须是合法的 8-4-4-4-12，且只能有 4 个 '-'
    if uuid_str.matches('-').count() != 4 || uuid_str.len() != 36 {
        return Err(AppError::Other(format!(
            "rollout 文件名 UUID 段不合法: {}",
            stem
        )));
    }
    if !uuid_str.chars().all(|c| c.is_ascii_hexdigit() || c == '-') {
        return Err(AppError::Other(format!(
            "rollout 文件名 UUID 段含非法字符: {}",
            stem
        )));
    }
    let ts_str = ts_part.trim_end_matches('-');
    // 期望格式：YYYY-MM-DDTHH-MM-SS（19 个字符）
    if ts_str.len() != 19
        || ts_str.as_bytes()[10] != b'T'
        || ts_str.as_bytes()[4] != b'-'
        || ts_str.as_bytes()[7] != b'-'
        || ts_str.as_bytes()[13] != b'-'
        || ts_str.as_bytes()[16] != b'-'
    {
        return Err(AppError::Other(format!(
            "rollout 文件名时间戳段不符合 codex 解析规则: {}",
            stem
        )));
    }
    Ok(())
}

fn rewrite_session_meta_identity(
    line: &str,
    source_session_id: &str,
    target_session_id: &str,
    provider: &str,
    timestamp_override: Option<&str>,
) -> AppResult<Option<String>> {
    let Ok(mut value) = serde_json::from_str::<Value>(line) else {
        return Ok(None);
    };
    if value.get("type").and_then(Value::as_str) != Some("session_meta") {
        return Ok(None);
    }

    if let Some(timestamp) = timestamp_override {
        value["timestamp"] = Value::String(timestamp.to_string());
    }
    let payload = value
        .get_mut("payload")
        .and_then(Value::as_object_mut)
        .ok_or_else(|| AppError::Other("session_meta 缺少有效 payload".into()))?;
    if payload.get("id").and_then(Value::as_str) != Some(source_session_id) {
        return Ok(None);
    }
    payload.insert("id".into(), Value::String(target_session_id.into()));
    payload.insert("session_id".into(), Value::String(target_session_id.into()));
    payload.insert("model_provider".into(), Value::String(provider.into()));
    if let Some(timestamp) = timestamp_override {
        payload.insert("timestamp".into(), Value::String(timestamp.to_string()));
    }
    // 血统信息由 family store 维护，不向 Codex 原生元数据注入私有字段。
    payload.remove("clone_timestamp");
    payload.remove("cloned_from");
    Ok(Some(serde_json::to_string(&value)?))
}

fn source_session_meta(line: &str, source_session_id: &str) -> AppResult<Option<Value>> {
    let Ok(value) = serde_json::from_str::<Value>(line) else {
        return Ok(None);
    };
    if value.get("type").and_then(Value::as_str) != Some("session_meta") {
        return Ok(None);
    }
    let payload = value
        .get("payload")
        .and_then(Value::as_object)
        .ok_or_else(|| AppError::Other("session_meta 缺少有效 payload".into()))?;
    if payload.get("id").and_then(Value::as_str) != Some(source_session_id) {
        return Ok(None);
    }
    Ok(Some(value))
}

fn ensure_legacy_history_mode(meta: &Value, operation: &str) -> AppResult<()> {
    let history_mode = meta
        .get("payload")
        .and_then(|payload| payload.get("history_mode"));
    match history_mode {
        None => Ok(()),
        Some(Value::String(mode)) if mode == "legacy" => Ok(()),
        Some(Value::String(mode)) if mode == "paginated" => Err(AppError::Other(format!(
            "{operation}暂不支持 history_mode=paginated；请使用 Codex 官方“在新任务中继续”完成派生"
        ))),
        Some(other) => Err(AppError::Other(format!(
            "{operation}遇到不支持的 history_mode={}；请升级工具或使用 Codex 官方派生功能",
            other
        ))),
    }
}

fn create_rollout_from_source_snapshot(
    src_abs: &Path,
    dest_abs: &Path,
    source_fingerprint: &atomic_file::FileFingerprint,
    writer: impl FnOnce(&mut crate::atomic_file::AtomicWriter) -> AppResult<()>,
) -> AppResult<()> {
    if let Some(parent) = dest_abs.parent() {
        fs::create_dir_all(parent)?;
    }
    atomic_file::create_with_writer_if_absent(dest_abs, |out| {
        writer(out)?;
        if atomic_file::fingerprint(src_abs)? != *source_fingerprint {
            return Err(AppError::Other(format!(
                "源 rollout 在复制期间发生变化，已取消新会话创建: {}",
                src_abs.to_string_lossy()
            )));
        }
        Ok(())
    })?;

    let post_commit = atomic_file::fingerprint(src_abs);
    if matches!(post_commit.as_ref(), Ok(current) if current == source_fingerprint) {
        return Ok(());
    }
    let source_detail = post_commit
        .err()
        .map(|error| format!(": {error}"))
        .unwrap_or_default();
    match fs::remove_file(dest_abs) {
        Ok(()) => Err(AppError::Other(format!(
            "源 rollout 在复制提交时发生变化，已移除未登记会话{}: {}",
            source_detail,
            src_abs.to_string_lossy()
        ))),
        Err(error) => Err(AppError::Other(format!(
            "源 rollout 在复制提交时发生变化{}，且未登记会话清理失败 {}: {error}",
            source_detail,
            dest_abs.to_string_lossy()
        ))),
    }
}

/// 深拷 rollout 到新 id + 新 provider；返回新文件绝对路径。
fn write_cloned_rollout(
    src_abs: &Path,
    dest_abs: &Path,
    new_id: &str,
    new_provider: &str,
    source_id: &str,
) -> AppResult<()> {
    let source_fingerprint = atomic_file::fingerprint(src_abs)?;
    create_rollout_from_source_snapshot(src_abs, dest_abs, &source_fingerprint, |out| {
        let reader = crate::rollout_io::reader_exact(src_abs)?;
        let clone_timestamp = chrono::Utc::now().to_rfc3339();
        let mut found_session_meta = false;
        for line in reader.lines() {
            let line = line?;
            if line.trim().is_empty() {
                continue;
            }
            if !found_session_meta {
                if let Some(meta) = source_session_meta(&line, source_id)? {
                    ensure_legacy_history_mode(&meta, "provider 克隆")?;
                }
            }
            let timestamp_override = (!found_session_meta).then_some(clone_timestamp.as_str());
            if let Some(rewritten) = rewrite_session_meta_identity(
                &line,
                source_id,
                new_id,
                new_provider,
                timestamp_override,
            )? {
                writeln!(out, "{rewritten}")?;
                found_session_meta = true;
                continue;
            }
            writeln!(out, "{}", line)?;
        }
        if !found_session_meta {
            return Err(AppError::Other(format!(
                "源 rollout 缺少有效 session_meta，拒绝创建 provider 分支: {}",
                src_abs.to_string_lossy()
            )));
        }
        Ok(())
    })
}

#[derive(Default)]
struct DuplicateTailState {
    turn_active: bool,
    active_turn_id: Option<String>,
    pending_tool_calls: HashSet<String>,
    unterminated_user_turn: bool,
}

impl DuplicateTailState {
    fn observe(&mut self, value: &Value) {
        let outer_type = value
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let payload = value.get("payload").unwrap_or(value);
        let payload_type = payload
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();

        if outer_type == "event_msg" {
            match payload_type {
                "task_started" | "turn_started" => {
                    self.turn_active = true;
                    self.active_turn_id = payload
                        .get("turn_id")
                        .and_then(Value::as_str)
                        .map(String::from);
                    self.pending_tool_calls.clear();
                    self.unterminated_user_turn = false;
                }
                "task_complete" | "turn_complete" | "turn_aborted" => {
                    self.turn_active = false;
                    self.active_turn_id = None;
                    self.pending_tool_calls.clear();
                    self.unterminated_user_turn = false;
                }
                "user_message" => self.unterminated_user_turn = true,
                _ => {}
            }
            return;
        }
        if outer_type != "response_item" {
            return;
        }

        match payload_type {
            "message" => {
                if let Some(role) = payload.get("role").and_then(Value::as_str) {
                    if role == "user" {
                        self.unterminated_user_turn = true;
                    }
                }
            }
            "function_call" | "custom_tool_call" | "tool_search_call" => {
                if let Some(call_id) = response_item_call_id(payload) {
                    self.pending_tool_calls.insert(call_id);
                }
            }
            "function_call_output" | "custom_tool_call_output" | "tool_search_output" => {
                if let Some(call_id) = response_item_call_id(payload) {
                    self.pending_tool_calls.remove(&call_id);
                }
            }
            _ => {}
        }
    }

    fn needs_interruption(&self) -> bool {
        self.turn_active || self.unterminated_user_turn || !self.pending_tool_calls.is_empty()
    }
}

fn response_item_call_id(payload: &Value) -> Option<String> {
    payload
        .get("call_id")
        .or_else(|| payload.get("id"))
        .and_then(Value::as_str)
        .map(String::from)
}

fn build_independent_duplicate_meta(
    mut source_meta: Value,
    new_id: &str,
    provider: &str,
    source_id: &str,
    timestamp: &str,
) -> AppResult<String> {
    ensure_legacy_history_mode(&source_meta, "完整 Fork")?;
    source_meta["timestamp"] = Value::String(timestamp.to_string());
    let payload = source_meta
        .get_mut("payload")
        .and_then(Value::as_object_mut)
        .ok_or_else(|| AppError::Other("session_meta 缺少有效 payload".into()))?;
    let source_is_subagent = payload
        .get("source")
        .and_then(metadata_string_value)
        .as_deref()
        .is_some_and(|source| is_subagent_source(Some(source)));

    payload.insert("id".into(), Value::String(new_id.to_string()));
    payload.insert("session_id".into(), Value::String(new_id.to_string()));
    payload.insert(
        "forked_from_id".into(),
        Value::String(source_id.to_string()),
    );
    payload.insert("timestamp".into(), Value::String(timestamp.to_string()));
    payload.insert("model_provider".into(), Value::String(provider.to_string()));
    payload.insert("thread_source".into(), Value::String("user".to_string()));
    payload.insert("history_mode".into(), Value::String("legacy".to_string()));
    if source_is_subagent || !payload.contains_key("source") {
        payload.insert(
            "source".into(),
            Value::String(DEFAULT_THREAD_SOURCE.to_string()),
        );
    }
    for field in [
        "parent_thread_id",
        "agent_nickname",
        "agent_role",
        "agent_type",
        "agent_path",
        "subagent_history_start_ordinal",
        "history_base",
        "context_window",
        "clone_timestamp",
        "cloned_from",
    ] {
        payload.remove(field);
    }
    Ok(serde_json::to_string(&source_meta)?)
}

fn write_interrupted_duplicate_boundary(
    out: &mut impl Write,
    turn_id: Option<&str>,
) -> AppResult<()> {
    const GUIDANCE: &str = "The user interrupted the previous turn on purpose. Any running unified exec processes may still be running in the background. If any tools/commands were aborted, they may have partially executed.";
    let timestamp = chrono::Utc::now().to_rfc3339();
    let marker = serde_json::json!({
        "timestamp": timestamp,
        "type": "response_item",
        "payload": {
            "type": "message",
            "role": "user",
            "content": [{
                "type": "input_text",
                "text": format!("<turn_aborted>\n{GUIDANCE}\n</turn_aborted>")
            }]
        }
    });
    let aborted = serde_json::json!({
        "timestamp": timestamp,
        "type": "event_msg",
        "payload": {
            "type": "turn_aborted",
            "turn_id": turn_id,
            "reason": "interrupted"
        }
    });
    writeln!(out, "{}", serde_json::to_string(&marker)?)?;
    writeln!(out, "{}", serde_json::to_string(&aborted)?)?;
    Ok(())
}

fn write_duplicated_rollout(
    src_abs: &Path,
    dest_abs: &Path,
    new_id: &str,
    provider: &str,
    source_id: &str,
) -> AppResult<()> {
    let source_fingerprint = atomic_file::fingerprint(src_abs)?;
    let source_meta = {
        let reader = crate::rollout_io::reader_exact(src_abs)?;
        let mut found = None;
        for line in reader.lines() {
            let line = line?;
            if let Some(meta) = source_session_meta(&line, source_id)? {
                found = Some(meta);
                break;
            }
        }
        found.ok_or_else(|| {
            AppError::Other(format!(
                "源 rollout 缺少当前会话的 session_meta: {}",
                src_abs.to_string_lossy()
            ))
        })?
    };
    let clone_timestamp = chrono::Utc::now().to_rfc3339();
    let canonical = build_independent_duplicate_meta(
        source_meta,
        new_id,
        provider,
        source_id,
        &clone_timestamp,
    )?;

    create_rollout_from_source_snapshot(src_abs, dest_abs, &source_fingerprint, |out| {
        writeln!(out, "{canonical}")?;
        let reader = crate::rollout_io::reader_exact(src_abs)?;
        let mut skipped_canonical = false;
        let mut tail = DuplicateTailState::default();
        for line in reader.lines() {
            let line = line?;
            if line.trim().is_empty() {
                continue;
            }
            if !skipped_canonical && source_session_meta(&line, source_id)?.is_some() {
                skipped_canonical = true;
                continue;
            }
            if let Ok(value) = serde_json::from_str::<Value>(&line) {
                tail.observe(&value);
            }
            writeln!(out, "{line}")?;
        }
        if !skipped_canonical {
            return Err(AppError::Other(
                "复制期间未找到源会话 canonical meta".into(),
            ));
        }
        if tail.needs_interruption() {
            write_interrupted_duplicate_boundary(out, tail.active_turn_id.as_deref())?;
        }
        Ok(())
    })
}

fn require_unchanged_snapshot(
    path: &Path,
    expected: &atomic_file::FileFingerprint,
    label: &str,
) -> AppResult<()> {
    let current = atomic_file::fingerprint(path)?;
    if &current == expected {
        Ok(())
    } else {
        Err(AppError::Other(format!(
            "{label}在操作期间发生变化，已取消提交: {}",
            path.to_string_lossy()
        )))
    }
}

#[cfg(test)]
#[derive(Debug)]
enum RepairTestFaultAction {
    Error,
    Append(PathBuf),
    CreateAndError(PathBuf),
}

#[cfg(test)]
#[derive(Debug)]
struct RepairTestFault {
    stage: &'static str,
    action: RepairTestFaultAction,
}

#[cfg(test)]
std::thread_local! {
    static REPAIR_TEST_FAULT: std::cell::RefCell<Option<RepairTestFault>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
struct RepairTestFaultGuard;

#[cfg(test)]
impl RepairTestFaultGuard {
    fn error(stage: &'static str) -> Self {
        REPAIR_TEST_FAULT.with(|fault| {
            *fault.borrow_mut() = Some(RepairTestFault {
                stage,
                action: RepairTestFaultAction::Error,
            });
        });
        Self
    }

    fn append(stage: &'static str, path: PathBuf) -> Self {
        REPAIR_TEST_FAULT.with(|fault| {
            *fault.borrow_mut() = Some(RepairTestFault {
                stage,
                action: RepairTestFaultAction::Append(path),
            });
        });
        Self
    }

    fn create_and_error(stage: &'static str, path: PathBuf) -> Self {
        REPAIR_TEST_FAULT.with(|fault| {
            *fault.borrow_mut() = Some(RepairTestFault {
                stage,
                action: RepairTestFaultAction::CreateAndError(path),
            });
        });
        Self
    }
}

#[cfg(test)]
impl Drop for RepairTestFaultGuard {
    fn drop(&mut self) {
        REPAIR_TEST_FAULT.with(|fault| *fault.borrow_mut() = None);
    }
}

#[cfg(test)]
fn inject_repair_fault(stage: &'static str) -> AppResult<()> {
    let fault = REPAIR_TEST_FAULT.with(|fault| {
        let mut fault = fault.borrow_mut();
        if fault.as_ref().is_some_and(|fault| fault.stage == stage) {
            fault.take()
        } else {
            None
        }
    });
    let Some(fault) = fault else {
        return Ok(());
    };
    match fault.action {
        RepairTestFaultAction::Error => {
            Err(AppError::Other(format!("测试故障注入: {}", fault.stage)))
        }
        RepairTestFaultAction::Append(path) => {
            let mut file = fs::OpenOptions::new().append(true).open(&path)?;
            writeln!(
                file,
                "{{\"type\":\"event_msg\",\"payload\":{{\"type\":\"test_append\"}}}}"
            )?;
            file.flush()?;
            Ok(())
        }
        RepairTestFaultAction::CreateAndError(path) => {
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(&path, "test compensation conflict")?;
            Err(AppError::Other(format!("测试故障注入: {}", fault.stage)))
        }
    }
}

#[cfg(not(test))]
fn inject_repair_fault(_stage: &'static str) -> AppResult<()> {
    Ok(())
}

#[derive(Debug, Clone)]
struct StablePrefixLine {
    physical_index: usize,
    raw_line: String,
    value: Value,
}

#[derive(Debug, Clone)]
struct StableCutInfo {
    role: String,
    kind: String,
    summary: String,
}

#[derive(Debug, Clone)]
struct StablePrefix {
    lines: Vec<StablePrefixLine>,
    cut: StableCutInfo,
}

fn stable_cut_event(raw: &Value) -> Option<StableCutInfo> {
    let outer_type = raw.get("type").and_then(|x| x.as_str()).unwrap_or("");
    let payload = raw.get("payload").unwrap_or(raw);
    let payload_type = payload.get("type").and_then(|x| x.as_str()).unwrap_or("");

    match (outer_type, payload_type) {
        ("event_msg", "user_message") => Some(StableCutInfo {
            role: "user".to_string(),
            kind: "user_message".to_string(),
            summary: payload
                .get("message")
                .and_then(|x| x.as_str())
                .map(strip_user_message_prefix)
                .map(|s| trim_flat(s, 120))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| IMAGE_ONLY_USER_MESSAGE_PLACEHOLDER.to_string()),
        }),
        ("event_msg", "agent_message") => Some(StableCutInfo {
            role: "assistant".to_string(),
            kind: "agent_message".to_string(),
            summary: payload
                .get("message")
                .and_then(|x| x.as_str())
                .map(|s| trim_flat(s, 120))
                .unwrap_or_default(),
        }),
        ("response_item", "message") => {
            let role = payload.get("role").and_then(|x| x.as_str()).unwrap_or("");
            if !matches!(role, "user" | "assistant") {
                return None;
            }
            let summary = flatten_message_content(payload.get("content"))
                .map(|s| trim_flat(&s, 120))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| {
                    if message_has_image_content(payload.get("content")) {
                        IMAGE_ONLY_USER_MESSAGE_PLACEHOLDER.to_string()
                    } else {
                        String::new()
                    }
                });
            Some(StableCutInfo {
                role: role.to_string(),
                kind: "message".to_string(),
                summary,
            })
        }
        _ => None,
    }
}

fn flatten_message_content(v: Option<&Value>) -> Option<String> {
    match v {
        Some(Value::String(s)) => Some(s.clone()),
        Some(Value::Array(items)) => {
            let text = items
                .iter()
                .filter_map(|item| {
                    item.get("text")
                        .and_then(|x| x.as_str())
                        .or_else(|| item.as_str())
                        .map(String::from)
                })
                .collect::<Vec<_>>()
                .join("\n");
            if text.trim().is_empty() {
                None
            } else {
                Some(text)
            }
        }
        _ => None,
    }
}

fn message_has_image_content(v: Option<&Value>) -> bool {
    match v {
        Some(Value::Array(items)) => items.iter().any(|item| {
            item.get("type")
                .and_then(|x| x.as_str())
                .is_some_and(|t| t.contains("image"))
                || item.get("image_url").is_some()
                || item.get("image").is_some()
        }),
        _ => false,
    }
}

fn trim_flat(text: &str, max_chars: usize) -> String {
    let flat = text
        .chars()
        .map(|c| if c == '\n' || c == '\r' { ' ' } else { c })
        .collect::<String>();
    let flat = flat.trim();
    if flat.chars().count() <= max_chars {
        return flat.to_string();
    }
    let mut out = flat.chars().take(max_chars).collect::<String>();
    out.push('…');
    out
}

fn collect_stable_prefix(src_abs: &Path, event_index: usize) -> AppResult<StablePrefix> {
    let reader = crate::rollout_io::reader_exact(src_abs)?;
    let mut lines: Vec<StablePrefixLine> = Vec::new();
    let mut cut: Option<StableCutInfo> = None;

    for (physical_index, line) in reader.lines().enumerate() {
        if physical_index > event_index {
            break;
        }
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let value = serde_json::from_str::<Value>(&line).map_err(|err| {
            AppError::Other(format!(
                "无法创建回溯分支：目标节点之前第 {} 行不是有效 JSONL: {}",
                physical_index + 1,
                err
            ))
        })?;
        if physical_index == event_index {
            cut = Some(stable_cut_event(&value).ok_or_else(|| {
                AppError::Other(format!(
                    "只能从稳定对话节点创建分支；第 {} 行不是用户或助手消息节点",
                    physical_index + 1
                ))
            })?);
        }
        lines.push(StablePrefixLine {
            physical_index,
            raw_line: line,
            value,
        });
    }

    let cut = cut.ok_or_else(|| {
        AppError::Other(format!(
            "未找到 index={} 对应的事件行；目标可能是空行或超出 rollout 范围",
            event_index
        ))
    })?;
    let first = lines
        .first()
        .ok_or_else(|| AppError::Other("无法创建回溯分支：目标节点之前没有任何有效事件".into()))?;
    if first.value.get("type").and_then(|x| x.as_str()) != Some("session_meta") {
        return Err(AppError::Other(format!(
            "无法创建回溯分支：第一个有效事件必须是 session_meta，实际位于第 {} 行",
            first.physical_index + 1
        )));
    }

    Ok(StablePrefix { lines, cut })
}

fn write_forked_rollout_prefix(
    prefix: &StablePrefix,
    dest_abs: &Path,
    new_id: &str,
    provider: &str,
) -> AppResult<u64> {
    if let Some(parent) = dest_abs.parent() {
        fs::create_dir_all(parent)?;
    }
    atomic_file::create_with_writer_if_absent(dest_abs, |out| {
        for (idx, item) in prefix.lines.iter().enumerate() {
            if idx == 0 {
                let now_iso = chrono::Utc::now().to_rfc3339();
                let source_id = item
                    .value
                    .get("payload")
                    .and_then(|payload| payload.get("id"))
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        AppError::Other("session_meta.payload.id 缺失，无法创建新分支".into())
                    })?;
                let canonical = build_independent_duplicate_meta(
                    item.value.clone(),
                    new_id,
                    provider,
                    source_id,
                    &now_iso,
                )?;
                writeln!(out, "{canonical}")?;
            } else {
                writeln!(out, "{}", item.raw_line)?;
            }
        }
        Ok(())
    })?;
    Ok(prefix.lines.len() as u64)
}

fn resolve_fork_source_rollout(
    codex: &Path,
    session_id: &str,
    rollout_path: &str,
) -> AppResult<(PathBuf, RolloutBrief)> {
    let supplied = paths::host_path_from_codex_record(codex, rollout_path);
    let source = if supplied.is_absolute() {
        supplied
    } else {
        codex.join(supplied)
    };
    let source_abs = crate::rollout_io::resolve(&source)
        .and_then(|p| p.canonicalize())
        .map_err(|err| {
            AppError::NotFound(format!(
                "源 rollout 不存在或无法访问: {} ({})",
                source.to_string_lossy(),
                err
            ))
        })?;
    let sessions_dir = codex.join("sessions").canonicalize().map_err(|err| {
        AppError::InvalidCodexDir(format!(
            "Codex sessions 目录不存在或无法访问: {} ({})",
            codex.join("sessions").to_string_lossy(),
            err
        ))
    })?;
    if !source_abs.starts_with(&sessions_dir) {
        return Err(AppError::Other(format!(
            "只能从 active sessions/ 下的 rollout 创建回溯分支: {}",
            source_abs.to_string_lossy()
        )));
    }
    let brief = read_rollout_brief(codex, &source_abs)?.ok_or_else(|| {
        AppError::Other(format!(
            "源 rollout 缺少有效 session_meta.id: {}",
            source_abs.to_string_lossy()
        ))
    })?;
    if brief.id != session_id {
        return Err(AppError::Other(format!(
            "源 rollout id 与会话不一致：期望 {}，实际 {}",
            session_id, brief.id
        )));
    }
    Ok((source_abs, brief))
}

pub fn fork_session_at_event_with_lock(
    codex_dir: String,
    session_id: String,
    rollout_path: String,
    event_index: usize,
    lock: &family::FamilyLock,
) -> AppResult<ForkSessionReport> {
    family::with_lock(lock, &PathBuf::from(&codex_dir), |_g| {
        fork_session_at_event_locked(codex_dir, session_id, rollout_path, event_index)
    })
}

fn duplicate_session_locked(
    codex_dir: String,
    session_id: String,
    rollout_path: String,
) -> AppResult<DuplicateSessionReport> {
    let mut forker = OfficialProviderThreadForker::new(PathBuf::from(&codex_dir));
    duplicate_session_locked_with_forker(codex_dir, session_id, rollout_path, &mut forker)
}

fn duplicate_session_locked_with_forker(
    codex_dir: String,
    session_id: String,
    rollout_path: String,
    provider_forker: &mut dyn ProviderThreadForker,
) -> AppResult<DuplicateSessionReport> {
    let codex = PathBuf::from(&codex_dir);
    let codex = codex.canonicalize().unwrap_or(codex);

    let source = paths::host_path_from_codex_record(&codex, &rollout_path);
    let source_abs = crate::rollout_io::resolve(&source)
        .and_then(|p| p.canonicalize())
        .map_err(|error| {
            AppError::NotFound(format!(
                "源 rollout 不存在或无法访问: {} ({error})",
                source.to_string_lossy()
            ))
        })?;
    crate::sessions::validate_codex_rollout_path(&codex, &source_abs, &session_id)?;
    let source_brief = read_rollout_brief(&codex, &source_abs)?.ok_or_else(|| {
        AppError::NotFound(format!(
            "无法读取源 rollout 元数据: {}",
            source_abs.to_string_lossy()
        ))
    })?;
    if source_brief.id != session_id {
        return Err(AppError::Other(format!(
            "源 rollout id 与会话不一致：期望 {}，实际 {}",
            session_id, source_brief.id
        )));
    }

    if source_brief.history_mode == "paginated" {
        // paginated rollout 只是 history_base 链上的增量，不能按 JSONL 整体复制；
        // 交给官方 thread/fork（带全部对话）生成，再登记到本工具的索引与项目状态。
        return duplicate_paginated_session(&codex, &session_id, &source_brief, provider_forker);
    }

    let activity = crate::codex_activity::SessionActivityGuard::observe(
        &codex,
        vec![(session_id.clone(), vec![source_abs.clone()])],
    )?;
    let provider = source_brief
        .model_provider
        .clone()
        .unwrap_or_else(|| DEFAULT_PROVIDER.to_string());

    let new_id = new_session_id();
    let now = chrono::Utc::now();
    let new_abs = build_clone_path(&codex, &new_id, &now);
    validate_rollout_filename(&new_abs)?;

    ensure_state_db_exists(&codex)?;
    let state = state_db::open(&codex)?;
    let transaction =
        rusqlite::Transaction::new_unchecked(&state, rusqlite::TransactionBehavior::Immediate)?;
    let mut journal = MutationJournal::default();
    let operation = (|| -> AppResult<u64> {
        activity.ensure_unchanged()?;
        journal.mutate_file(&new_abs, || {
            write_duplicated_rollout(&source_abs, &new_abs, &new_id, &provider, &session_id)
        })?;
        sync_thread_from_rollout(&codex, &transaction, &new_abs)?;
        carry_thread_title(&transaction, &session_id, &new_id)?;

        let provenance_path = paths::session_provenance_path(&codex);
        journal.mutate_file(&provenance_path, || {
            crate::provenance::copy_conversion_origin(&codex, "codex", &session_id, &new_id)
        })?;

        let new_brief = read_rollout_brief(&codex, &new_abs)?
            .ok_or_else(|| AppError::Other("新 rollout 缺少有效 session_meta.id".into()))?;
        let thread_name = if new_brief.first_user_message.is_empty() {
            source_brief.first_user_message.clone()
        } else {
            new_brief.first_user_message.clone()
        };
        let index_path = paths::session_index_path(&codex);
        journal.mutate_file(&index_path, || {
            append_index_line(&codex, &new_id, &thread_name, &new_abs)
        })?;
        if let Some((thread_id, host_cwd)) = project_assignment_record(&codex, &new_brief) {
            if let Some(receipt) =
                crate::codex_projects::sync_thread_project_assignment_with_receipt(
                    &codex, &thread_id, &host_cwd,
                )?
            {
                journal.register_project_state_receipt(receipt);
            }
        }

        let file = fs::File::open(&new_abs)?;
        Ok(std::io::BufReader::new(file).lines().count() as u64)
    })();
    let total_lines = match operation {
        Ok(total_lines) => {
            commit_transaction_with_compensation(transaction, journal)?;
            total_lines
        }
        Err(error) => {
            return Err(rollback_transaction_with_compensation(
                transaction,
                journal,
                error,
            ));
        }
    };

    Ok(DuplicateSessionReport {
        source_id: session_id,
        new_id,
        new_rollout_path: new_abs.to_string_lossy().into_owned(),
        total_lines,
        desktop_restart_required: crate::codex_projects::should_defer_desktop_state_mutation(),
    })
}

/// paginated 会话的“完整 Fork”：官方 thread/fork 负责 rollout + threads 行，
/// 本工具补齐标题、来源溯源、session_index 与项目归属；任一步失败则删除官方 fork。
fn duplicate_paginated_session(
    codex: &Path,
    session_id: &str,
    source_brief: &RolloutBrief,
    provider_forker: &mut dyn ProviderThreadForker,
) -> AppResult<DuplicateSessionReport> {
    let provider = source_brief
        .model_provider
        .clone()
        .unwrap_or_else(|| DEFAULT_PROVIDER.to_string());
    let defer_desktop_state = crate::codex_projects::should_defer_desktop_state_mutation();
    let source_thread_name = {
        ensure_state_db_exists(codex)?;
        let state = state_db::open_ro(codex)?;
        thread_display_name(&state, session_id)?.or_else(|| {
            (!source_brief.first_user_message.is_empty())
                .then(|| source_brief.first_user_message.clone())
        })
    };

    let fork = provider_forker.fork_paginated_thread_with_turns(session_id, &provider)?;
    if fork.id == session_id {
        return Err(AppError::Other(
            "Codex thread/fork 返回了源会话 ID，拒绝继续登记".into(),
        ));
    }
    let new_id = fork.id.clone();
    let result = (|| -> AppResult<(PathBuf, u64)> {
        if let Some(name) = source_thread_name.as_deref() {
            provider_forker.set_forked_thread_name(&new_id, name)?;
        }
        let response_path = fork
            .path
            .as_ref()
            .ok_or_else(|| AppError::Other("Codex thread/fork 响应缺少 rollout 路径".into()))?;
        let fork_path = paths::host_path_from_codex_record(codex, &response_path.to_string_lossy());
        let new_abs = fork_path.canonicalize().map_err(|error| {
            AppError::NotFound(format!(
                "Codex thread/fork 未生成可访问的 rollout：{} ({error})",
                fork_path.to_string_lossy()
            ))
        })?;
        crate::sessions::validate_codex_rollout_path(codex, &new_abs, &new_id)?;
        let new_brief = read_rollout_brief(codex, &new_abs)?.ok_or_else(|| {
            AppError::Other(format!(
                "Codex thread/fork rollout 缺少有效 session_meta.id：{}",
                new_abs.to_string_lossy()
            ))
        })?;
        if new_brief.id != new_id {
            return Err(AppError::Other(format!(
                "Codex thread/fork 响应 ID 与 rollout 不一致：响应 {new_id}，rollout {}",
                new_brief.id
            )));
        }
        if new_brief.history_mode != "paginated" {
            return Err(AppError::Other(format!(
                "Codex thread/fork 返回 history_mode={}，期望 paginated",
                new_brief.history_mode
            )));
        }

        let state = state_db::open(codex)?;
        require_thread_row(&state, &new_id)?;
        let transaction =
            rusqlite::Transaction::new_unchecked(&state, rusqlite::TransactionBehavior::Immediate)?;
        let mut journal = MutationJournal::default();
        let operation = (|| -> AppResult<u64> {
            carry_thread_title(&transaction, session_id, &new_id)?;
            let provenance_path = paths::session_provenance_path(codex);
            journal.mutate_file(&provenance_path, || {
                crate::provenance::copy_conversion_origin(codex, "codex", session_id, &new_id)
            })?;
            let thread_name = thread_display_name(&transaction, &new_id)?
                .or_else(|| source_thread_name.clone())
                .unwrap_or_else(|| new_brief.first_user_message.clone());
            let index_path = paths::session_index_path(codex);
            journal.mutate_file(&index_path, || {
                append_index_line(codex, &new_id, &thread_name, &new_abs)
            })?;
            if !defer_desktop_state {
                if let Some((thread_id, host_cwd)) = project_assignment_record(codex, &new_brief) {
                    if let Some(receipt) =
                        crate::codex_projects::sync_thread_project_assignment_with_receipt(
                            codex, &thread_id, &host_cwd,
                        )?
                    {
                        journal.register_project_state_receipt(receipt);
                    }
                }
            }
            inject_repair_fault("paginated_duplicate_after_index")?;
            // paginated fork 自身只含增量行，继承的历史长度记录在 history_base 中；
            // 合并后才与“完整 Fork”对旧版 rollout 报告的行数语义一致。
            let file = fs::File::open(&new_abs)?;
            let own_lines = std::io::BufReader::new(file).lines().count() as u64;
            Ok(own_lines + paginated_history_base_len(&new_abs)?)
        })();
        let manager_result = match operation {
            Ok(total_lines) => {
                commit_transaction_with_compensation(transaction, journal).map(|()| total_lines)
            }
            Err(error) => Err(rollback_transaction_with_compensation(
                transaction,
                journal,
                error,
            )),
        };
        drop(state);
        let total_lines = manager_result?;
        Ok((new_abs, total_lines))
    })();

    let (new_abs, total_lines) = match result {
        Ok(value) => value,
        Err(error) => {
            return Err(compensate_official_provider_fork(
                provider_forker,
                &new_id,
                error,
            ));
        }
    };
    Ok(DuplicateSessionReport {
        source_id: session_id.to_string(),
        new_id,
        new_rollout_path: paths::strip_verbatim(&new_abs.to_string_lossy()),
        total_lines,
        desktop_restart_required: defer_desktop_state,
    })
}

/// 读取 paginated rollout 首行 `history_base.end_ordinal_exclusive`，即从源会话继承的历史行数。
fn paginated_history_base_len(rollout: &Path) -> AppResult<u64> {
    let meta = family::read_session_meta(rollout)?;
    Ok(meta
        .get("payload")
        .and_then(|payload| payload.get("history_base"))
        .and_then(|base| base.get("end_ordinal_exclusive"))
        .and_then(Value::as_u64)
        .unwrap_or(0))
}

pub fn duplicate_session_with_lock(
    codex_dir: String,
    session_id: String,
    rollout_path: String,
    lock: &family::FamilyLock,
) -> AppResult<DuplicateSessionReport> {
    family::with_lock(lock, &PathBuf::from(&codex_dir), |_g| {
        duplicate_session_locked(codex_dir, session_id, rollout_path)
    })
}

fn fork_session_at_event_locked(
    codex_dir: String,
    session_id: String,
    rollout_path: String,
    event_index: usize,
) -> AppResult<ForkSessionReport> {
    let codex = PathBuf::from(&codex_dir);
    let codex = codex.canonicalize().unwrap_or(codex);
    let (source_abs, source_brief) =
        resolve_fork_source_rollout(&codex, &session_id, &rollout_path)?;
    let activity = crate::codex_activity::SessionActivityGuard::observe(
        &codex,
        vec![(session_id.clone(), vec![source_abs.clone()])],
    )?;
    let prefix = collect_stable_prefix(&source_abs, event_index)?;
    let provider = source_brief
        .model_provider
        .clone()
        .unwrap_or_else(|| DEFAULT_PROVIDER.to_string());

    let mut store = family::load(&codex)?;
    let family_id = family::ensure_family_for(
        &mut store,
        &session_id,
        &provider,
        &source_brief.relpath.to_string_lossy(),
        &source_brief.first_user_message,
    );
    let family_snapshot = store
        .families
        .get(&family_id)
        .cloned()
        .ok_or_else(|| AppError::NotFound(format!("family not found: {}", family_id)))?;
    if family_snapshot.active_id != session_id {
        return Err(AppError::Other(format!(
            "只能从当前 active 分支创建回溯分支；当前 active={}，请求源={}",
            family_snapshot.active_id, session_id
        )));
    }
    let active_branch = family_snapshot
        .chain
        .iter()
        .find(|b| b.id == session_id)
        .cloned()
        .ok_or_else(|| AppError::NotFound(format!("branch not found: {}", session_id)))?;
    let active_abs = codex
        .join(paths::checked_relative_path(
            &active_branch.rollout_relpath,
        )?)
        .canonicalize()?;
    if active_abs != source_abs {
        return Err(AppError::Other(format!(
            "请求的 rollout 不是当前 active 分支文件：{}",
            source_abs.to_string_lossy()
        )));
    }

    ensure_state_db_exists(&codex)?;
    let state = state_db::open(&codex)?;
    let new_id = new_session_id();
    let now = chrono::Utc::now();
    let new_abs = build_clone_path(&codex, &new_id, &now);
    validate_rollout_filename(&new_abs)?;
    let fallback_rel = PathBuf::from(format!(
        "sessions/{}/{}/{}/{}",
        now.format("%Y"),
        now.format("%m"),
        now.format("%d"),
        new_abs
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| format!("rollout-{}.jsonl", new_id))
    ));
    let new_rel = new_abs
        .strip_prefix(&codex)
        .map(|p| p.to_path_buf())
        .unwrap_or(fallback_rel);

    let archived_dir = paths::archived_sessions_dir(&codex);
    let archived_dest = archived_dir.join(source_abs.file_name().unwrap_or_default());
    if archived_dest.exists() {
        return Err(AppError::Other(format!(
            "源分支归档目标已存在，拒绝覆盖: {}",
            archived_dest.to_string_lossy()
        )));
    }

    let transaction =
        rusqlite::Transaction::new_unchecked(&state, rusqlite::TransactionBehavior::Immediate)?;
    let mut journal = MutationJournal::default();
    let operation = (|| -> AppResult<u64> {
        activity.ensure_unchanged()?;
        let included_lines = journal.mutate_file(&new_abs, || {
            write_forked_rollout_prefix(&prefix, &new_abs, &new_id, &provider)
        })?;
        sync_thread_from_rollout(&codex, &transaction, &new_abs)?;
        sync_thread_from_rollout(&codex, &transaction, &source_abs)?;
        carry_thread_title(&transaction, &active_branch.id, &new_id)?;

        family::archive_with_integrity(&mut store, &codex, &family_id, &active_branch.id)?;
        fs::create_dir_all(&archived_dir)?;
        journal.move_file(&source_abs, &archived_dest)?;
        mark_thread_archived(&transaction, &active_branch.id, &archived_dest)?;
        let index_path = paths::session_index_path(&codex);
        journal.mutate_file(&index_path, || remove_index_line(&codex, &active_branch.id))?;

        // 归档来源账本：fork 源分支归因于"用户从较早位置创建回溯分支"（D10），
        // 纳入同一 journal，失败回滚时 ledger 一并还原。
        let ledger_path = paths::archive_ledger_path(&codex);
        journal.mutate_file(&ledger_path, || {
            let sha256 = store
                .families
                .get(&family_id)
                .and_then(|f| f.chain.iter().find(|b| b.id == active_branch.id))
                .and_then(|b| b.sha256.clone());
            crate::archive_ledger::record(
                &codex,
                &active_branch.id,
                ArchiveOrigin::Fork,
                Some(chrono::Utc::now().timestamp()),
                Some(archived_dest.to_string_lossy().into_owned()),
                sha256,
            )
        })?;

        let new_brief = read_rollout_brief(&codex, &new_abs)?.ok_or_else(|| {
            AppError::Other(format!(
                "新分支 rollout 缺少有效 session_meta.id: {}",
                new_abs.to_string_lossy()
            ))
        })?;
        let thread_name = if new_brief.first_user_message.is_empty() {
            source_brief.first_user_message.clone()
        } else {
            new_brief.first_user_message.clone()
        };
        let new_branch = FamilyBranch {
            id: new_id.clone(),
            provider: provider.clone(),
            created_at: chrono::Utc::now().to_rfc3339(),
            status: BranchStatus::Active,
            rollout_relpath: new_rel.to_string_lossy().into_owned(),
            sha256: None,
            line_count: None,
            note: Some(format!(
                "forked_from:{}@line:{}",
                active_branch.id, event_index
            )),
            archive_origin: None,
        };
        family::append_branch(&mut store, &family_id, new_branch)?;
        journal.mutate_file(&index_path, || {
            append_index_line(&codex, &new_id, &thread_name, &new_abs)
        })?;
        let family_path = paths::family_store_path(&codex);
        journal.mutate_file(&family_path, || family::save(&codex, &store))?;
        if let Some((thread_id, host_cwd)) = project_assignment_record(&codex, &new_brief) {
            if let Some(receipt) =
                crate::codex_projects::sync_thread_project_assignment_with_receipt(
                    &codex, &thread_id, &host_cwd,
                )?
            {
                journal.register_project_state_receipt(receipt);
            }
        }
        Ok(included_lines)
    })();
    let included_lines = match operation {
        Ok(included_lines) => {
            commit_transaction_with_compensation(transaction, journal)?;
            included_lines
        }
        Err(error) => {
            return Err(rollback_transaction_with_compensation(
                transaction,
                journal,
                error,
            ));
        }
    };

    Ok(ForkSessionReport {
        desktop_restart_required: crate::codex_projects::should_defer_desktop_state_mutation(),
        source_id: session_id,
        new_id,
        new_rollout_path: new_abs.to_string_lossy().into_owned(),
        event_index,
        included_lines,
        cut_role: prefix.cut.role,
        cut_kind: prefix.cut.kind,
        cut_summary: prefix.cut.summary,
    })
}

/// 把一个会话克隆到指定 provider（或当前 provider）。
pub fn clone_session_for_provider_with_lock(
    codex_dir: String,
    session_id: String,
    target_provider: Option<String>,
    strategy: SwitchStrategy,
    dry_run: bool,
    lock: &family::FamilyLock,
) -> AppResult<CloneReport> {
    family::with_lock(lock, &PathBuf::from(&codex_dir), |_g| {
        clone_session_for_provider_locked(codex_dir, session_id, target_provider, strategy, dry_run)
    })
}

#[path = "repair/provider_migration.rs"]
mod provider_migration;

trait ProviderThreadForker {
    fn read_provider_thread(
        &mut self,
        thread_id: &str,
    ) -> AppResult<crate::codex_app_server::ForkedThread>;
    fn resume_provider_thread(
        &mut self,
        thread_id: &str,
        provider: &str,
    ) -> AppResult<crate::codex_app_server::ForkedThread>;
    fn close_provider_thread(&mut self) {}

    fn fork_paginated_thread(
        &mut self,
        thread_id: &str,
        model_provider: &str,
    ) -> AppResult<crate::codex_app_server::ForkedThread>;

    /// 官方 thread/fork 带全部对话（excludeTurns=false），用于 paginated 会话的“完整 Fork”。
    fn fork_paginated_thread_with_turns(
        &mut self,
        thread_id: &str,
        model_provider: &str,
    ) -> AppResult<crate::codex_app_server::ForkedThread>;

    fn set_forked_thread_name(&mut self, thread_id: &str, name: &str) -> AppResult<()>;

    fn delete_forked_thread(&mut self, thread_id: &str) -> AppResult<()>;
}

struct OfficialProviderThreadForker {
    codex: PathBuf,
    app_server: Option<crate::codex_app_server::CodexAppServer>,
}

impl OfficialProviderThreadForker {
    fn new(codex: PathBuf) -> Self {
        Self {
            codex,
            app_server: None,
        }
    }

    fn validate_native_thread(&self, thread_id: &str) -> AppResult<()> {
        use rusqlite::OptionalExtension;
        let state = state_db::open_ro(&self.codex)?;
        let cwd: Option<String> = state
            .query_row(
                "SELECT COALESCE(cwd, '') FROM threads WHERE id = ?1",
                [thread_id],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(cwd) = cwd {
            crate::codex_app_server::validate_native_thread_cwd(&cwd)?;
        }
        Ok(())
    }

    fn app_server(&mut self) -> AppResult<&mut crate::codex_app_server::CodexAppServer> {
        if self.app_server.is_none() {
            self.app_server = Some(crate::codex_app_server::CodexAppServer::start(&self.codex)?);
        }
        self.app_server
            .as_mut()
            .ok_or_else(|| AppError::Other("Codex app-server 未初始化".into()))
    }
}

impl ProviderThreadForker for OfficialProviderThreadForker {
    fn read_provider_thread(
        &mut self,
        thread_id: &str,
    ) -> AppResult<crate::codex_app_server::ForkedThread> {
        self.validate_native_thread(thread_id)?;
        self.app_server()?.read_thread(thread_id)
    }

    fn resume_provider_thread(
        &mut self,
        thread_id: &str,
        provider: &str,
    ) -> AppResult<crate::codex_app_server::ForkedThread> {
        self.validate_native_thread(thread_id)?;
        self.app_server()?.resume_for_provider(thread_id, provider)
    }

    fn close_provider_thread(&mut self) {
        self.app_server.take();
    }

    fn fork_paginated_thread(
        &mut self,
        thread_id: &str,
        model_provider: &str,
    ) -> AppResult<crate::codex_app_server::ForkedThread> {
        self.validate_native_thread(thread_id)?;
        self.app_server()?
            .fork_thread_for_provider(thread_id, model_provider)
    }

    fn fork_paginated_thread_with_turns(
        &mut self,
        thread_id: &str,
        model_provider: &str,
    ) -> AppResult<crate::codex_app_server::ForkedThread> {
        self.validate_native_thread(thread_id)?;
        self.app_server()?
            .fork_thread(thread_id, model_provider, false)
    }

    fn delete_forked_thread(&mut self, thread_id: &str) -> AppResult<()> {
        self.app_server()?.delete_thread(thread_id)
    }

    fn set_forked_thread_name(&mut self, thread_id: &str, name: &str) -> AppResult<()> {
        self.app_server()?.set_thread_name(thread_id, name)
    }
}

fn clone_session_for_provider_locked(
    codex_dir: String,
    session_id: String,
    target_provider: Option<String>,
    strategy: SwitchStrategy,
    dry_run: bool,
) -> AppResult<CloneReport> {
    let mut forker = OfficialProviderThreadForker::new(PathBuf::from(&codex_dir));
    clone_session_for_provider_locked_with_hint(
        codex_dir,
        session_id,
        target_provider,
        strategy,
        dry_run,
        None,
        &mut forker,
    )
}

fn clone_session_for_provider_locked_with_hint(
    codex_dir: String,
    session_id: String,
    target_provider: Option<String>,
    strategy: SwitchStrategy,
    dry_run: bool,
    source_rollout_hint: Option<&Path>,
    provider_forker: &mut dyn ProviderThreadForker,
) -> AppResult<CloneReport> {
    clone_session_for_provider_with_activity(
        codex_dir,
        session_id,
        target_provider,
        strategy,
        dry_run,
        source_rollout_hint,
        provider_forker,
        None,
    )
}

enum ProviderSyncActivity {
    Observed(crate::codex_activity::SessionActivityGuard),
    Paginated,
}

fn clone_session_for_provider_with_activity(
    codex_dir: String,
    session_id: String,
    target_provider: Option<String>,
    strategy: SwitchStrategy,
    dry_run: bool,
    source_rollout_hint: Option<&Path>,
    provider_forker: &mut dyn ProviderThreadForker,
    observed_activity: Option<ProviderSyncActivity>,
) -> AppResult<CloneReport> {
    let codex = PathBuf::from(&codex_dir);
    if matches!(strategy, SwitchStrategy::Follow) {
        let result = provider_migration::migrate(
            &codex,
            &session_id,
            target_provider,
            dry_run,
            source_rollout_hint,
            provider_forker,
            observed_activity,
        );
        provider_forker.close_provider_thread();
        return result;
    }
    let defer_desktop_state =
        !dry_run && crate::codex_projects::should_defer_desktop_state_mutation();
    let configured_provider = effective_current_provider(&codex)?;
    let provider = match target_provider {
        Some(provider) => {
            let provider = provider.trim();
            if provider.is_empty() {
                return Err(AppError::Other("目标 provider 不能为空".into()));
            }
            provider.to_string()
        }
        None => configured_provider,
    };

    let mut report = CloneReport {
        source_id: session_id.clone(),
        new_id: None,
        new_rollout_path: None,
        new_provider: provider.clone(),
        backup_path: None,
        desktop_restart_required: false,
        ok: false,
        skipped_reason: None,
        error: None,
    };

    // 加载 family store
    let mut store = family::load(&codex)?;
    // 批量同步已在计划阶段完成过全目录扫描，此处直接复用目标路径，避免每条会话
    // 都重新遍历并完整解析此前的所有 rollout，导致会话数增加时接近 O(n²)。
    let mut src_brief: Option<RolloutBrief> = match source_rollout_hint {
        Some(path) => read_rollout_brief(&codex, path)?,
        None => None,
    };
    if source_rollout_hint.is_none() {
        for p in family::scan_rollouts(&codex)? {
            let Some(identity) = read_rollout_identity(&p)? else {
                continue;
            };
            if identity.id == session_id {
                src_brief = read_rollout_brief(&codex, &p)?;
                break;
            }
        }
    }
    if src_brief
        .as_ref()
        .is_some_and(|brief| brief.id != session_id)
    {
        return Err(AppError::Other(format!(
            "provider 同步计划路径与会话 ID 不一致: 期望 {session_id}，实际 {}",
            src_brief
                .as_ref()
                .map(|brief| brief.id.as_str())
                .unwrap_or("")
        )));
    }
    let src_brief = match src_brief {
        Some(b) => b,
        None => {
            report.error = Some(format!("未在 sessions/ 中找到 id={}", session_id));
            return Ok(report);
        }
    };

    let activity = if !dry_run && src_brief.history_mode != "paginated" {
        Some(match observed_activity {
            Some(ProviderSyncActivity::Observed(guard)) => {
                guard.ensure_unchanged()?;
                guard
            }
            Some(ProviderSyncActivity::Paginated) => {
                // The batch omitted local observation only for a paginated source. A format
                // change requires a new plan, not a fresh wait while holding the write lock.
                return Err(AppError::SessionBusy(session_id));
            }
            None => crate::codex_activity::SessionActivityGuard::observe(
                &codex,
                vec![(session_id.clone(), vec![src_brief.path.clone()])],
            )?,
        })
    } else {
        None
    };
    // 注册/定位家族
    let family_was_registered = store.index.contains_key(&session_id);
    let family_id = family::ensure_family_for(
        &mut store,
        &session_id,
        src_brief.model_provider.as_deref().unwrap_or(""),
        &src_brief.relpath.to_string_lossy(),
        &src_brief.first_user_message,
    );

    // 已在当前 provider 且是 active → 无需克隆
    let active_branch = {
        let f = store.families.get(&family_id).cloned();
        f.and_then(|f| f.chain.into_iter().find(|b| b.id == f.active_id))
    };
    if let Some(active) = active_branch.as_ref() {
        if active.id != session_id {
            return Err(AppError::Other(format!(
                "provider 切换只能操作 family 当前 active 分支：当前 active={}，请求会话={}",
                active.id, session_id
            )));
        }
    }
    if let Some(b) = active_branch.as_ref() {
        if b.provider == provider {
            // 分页会话的 rollout 只是 history_base 链上的存根，完整历史在同目录的
            // 延续文件（文件名带 _<子会话ID> 后缀）里；threads 表由 Codex App 自己
            // 维护并指向延续文件。此处按存根 upsert 会把 rollout_path 改回存根、
            // 回退 updated_at，导致 Codex App 中该会话只剩中断的存根内容。
            if src_brief.history_mode == "paginated" {
                report.skipped_reason =
                    Some("分页会话（paginated）已属于当前 provider，跳过本地索引可见性修复以保留 Codex App 指向延续文件的记录".into());
                report.ok = true;
                return Ok(report);
            }
            if dry_run {
                report.skipped_reason = Some("dry_run: 将复核并修复本地索引可见性".into());
            } else {
                ensure_state_db_exists(&codex)?;
                let state = state_db::open(&codex)?;
                let project_assignment = project_assignment_record(&codex, &src_brief);
                if !defer_desktop_state {
                    if let Some(record) = project_assignment.as_ref() {
                        crate::codex_projects::validate_missing_thread_project_assignment_records(
                            &codex,
                            std::slice::from_ref(record),
                        )?;
                    }
                }

                let transaction = rusqlite::Transaction::new_unchecked(
                    &state,
                    rusqlite::TransactionBehavior::Immediate,
                )?;
                let mut journal = MutationJournal::default();
                let operation = (|| -> AppResult<IndexEntryLocation> {
                    if let Some(activity) = &activity {
                        activity.ensure_unchanged()?;
                    }
                    sync_thread_from_rollout(&codex, &transaction, &src_brief.path)?;
                    let index_path = paths::session_index_path(&codex);
                    let index_entry = journal.mutate_file(&index_path, || {
                        append_index_line_with_location(
                            &codex,
                            &src_brief.id,
                            &src_brief.first_user_message,
                            &src_brief.path,
                        )
                    })?;
                    if !defer_desktop_state {
                        if let Some(record) = project_assignment.as_ref() {
                            if let Some(receipt) = crate::codex_projects::sync_missing_thread_project_assignment_records_with_receipt(
                                &codex,
                                std::slice::from_ref(record),
                            )? {
                                journal.register_project_state_receipt(receipt);
                            }
                        }
                    }
                    if !family_was_registered {
                        let family_path = paths::family_store_path(&codex);
                        journal.mutate_file(&family_path, || family::save(&codex, &store))?;
                    }
                    inject_repair_fault("provider_visibility_after_family_save")?;
                    Ok(index_entry)
                })();
                let index_entry = match operation {
                    Ok(entry) => entry,
                    Err(error) => {
                        return Err(rollback_transaction_with_compensation(
                            transaction,
                            journal,
                            error,
                        ))
                    }
                };
                commit_transaction_with_compensation(transaction, journal)?;
                let states = read_thread_states_for_ids(&codex, [src_brief.id.as_str()])?;
                let index_ids = if index_entry.is_current(&codex)? {
                    BTreeSet::from([src_brief.id.clone()])
                } else {
                    BTreeSet::new()
                };
                if !rollout_is_usable_provider_session(
                    &codex,
                    &states,
                    &index_ids,
                    &src_brief.id,
                    &provider,
                    &src_brief.path,
                )? {
                    return Err(AppError::Other(format!(
                        "会话 {} 的可见性修复后复核仍未通过",
                        src_brief.id
                    )));
                }
                report.skipped_reason = Some("已修复并复核本地索引可见性".into());
            }
            report.desktop_restart_required = defer_desktop_state;
            report.ok = true;
            return Ok(report);
        }
    }

    let mut existing_usable_target = None;
    if let Some(family) = store.families.get(&family_id) {
        if family
            .chain
            .iter()
            .any(|branch| branch.provider == provider)
        {
            let thread_states = read_thread_states_for_ids(
                &codex,
                family
                    .chain
                    .iter()
                    .filter(|branch| branch.provider == provider)
                    .map(|branch| branch.id.as_str()),
            )?;
            let index_ids = read_session_index_ids(&codex)?;
            for branch in &family.chain {
                if branch.provider != provider {
                    continue;
                }
                if let Some(rollout) = usable_family_branch_rollout(
                    &codex,
                    &thread_states,
                    &index_ids,
                    branch,
                    &provider,
                )? {
                    existing_usable_target = Some((branch, rollout));
                    break;
                }
            }
        }
    }
    if let Some((branch, target_rollout)) = existing_usable_target {
        report.new_id = Some(branch.id.clone());
        report.skipped_reason = Some("目标 provider 已有可用分支".into());
        report.ok = true;
        if !dry_run {
            let target_cwd =
                crate::codex_rollout_cwd::read_effective_cwd(&target_rollout, &branch.id)?;
            let project_assignment = target_cwd
                .as_deref()
                .map(str::trim)
                .filter(|cwd| !cwd.is_empty())
                .map(|cwd| {
                    (
                        branch.id.clone(),
                        paths::host_path_string_from_codex_record(&codex, cwd),
                    )
                });
            if !defer_desktop_state {
                if let Some(record) = project_assignment.as_ref() {
                    crate::codex_projects::validate_missing_thread_project_assignment_records(
                        &codex,
                        std::slice::from_ref(record),
                    )?;
                }
            }

            let mut journal = MutationJournal::default();
            let operation = (|| -> AppResult<()> {
                if let Some(activity) = &activity {
                    activity.ensure_unchanged()?;
                }
                if !defer_desktop_state {
                    if let Some(record) = project_assignment.as_ref() {
                        if let Some(receipt) = crate::codex_projects::sync_missing_thread_project_assignment_records_with_receipt(
                            &codex,
                            std::slice::from_ref(record),
                        )? {
                            journal.register_project_state_receipt(receipt);
                        }
                    }
                }
                if !family_was_registered {
                    let family_path = paths::family_store_path(&codex);
                    journal.mutate_file(&family_path, || family::save(&codex, &store))?;
                }
                Ok(())
            })();
            if let Err(error) = operation {
                return Err(journal.compensate_without_transaction(error));
            }
            journal.finalize()?;
        }
        report.desktop_restart_required = defer_desktop_state;
        return Ok(report);
    }

    if src_brief.history_mode == "paginated" && matches!(&strategy, SwitchStrategy::Continuous) {
        return Err(AppError::Other(
            "分页会话不支持连续模式；请选择散点模式（scatter），通过 Codex 官方派生保留完整历史，可在 Codex App 运行时执行"
                .into(),
        ));
    }
    if src_brief.history_mode == "paginated" && matches!(&strategy, SwitchStrategy::Scatter) {
        if dry_run {
            report.ok = true;
            report.skipped_reason =
                Some("dry_run: 将通过 Codex 官方 thread/fork 同步分页会话".into());
            return Ok(report);
        }
        return clone_paginated_session_for_provider(
            &codex,
            &session_id,
            &provider,
            &src_brief,
            &mut store,
            &family_id,
            active_branch.as_ref(),
            defer_desktop_state,
            report,
            provider_forker,
        );
    }

    match strategy {
        SwitchStrategy::Follow => unreachable!("handled by native provider migration"),
        SwitchStrategy::Scatter | SwitchStrategy::Continuous => {
            // 从 active 分支对应的最新 rollout 文件深拷一份（保证内容连续）
            let source_rollout: PathBuf = match active_branch.as_ref() {
                Some(b) => codex.join(paths::checked_relative_path(&b.rollout_relpath)?),
                None => src_brief.path.clone(),
            };
            if !source_rollout.is_file() {
                report.error = Some(format!(
                    "源 rollout 不存在: {}",
                    source_rollout.to_string_lossy()
                ));
                return Ok(report);
            }
            let new_id = new_session_id();
            let now = chrono::Utc::now();
            let new_abs = build_clone_path(&codex, &new_id, &now);
            validate_rollout_filename(&new_abs)?;
            let fallback_rel = PathBuf::from(format!(
                "sessions/{}/{}/{}/{}",
                now.format("%Y"),
                now.format("%m"),
                now.format("%d"),
                new_abs
                    .file_name()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_else(|| format!("rollout-{}.jsonl", new_id))
            ));
            let new_rel = new_abs
                .strip_prefix(&codex)
                .map(|p| p.to_path_buf())
                .unwrap_or(fallback_rel);

            if dry_run {
                report.ok = true;
                report.new_id = Some(new_id);
                report.new_rollout_path = Some(new_abs.to_string_lossy().into_owned());
                report.skipped_reason = Some("dry_run: 不会写入磁盘".into());
                return Ok(report);
            }
            ensure_state_db_exists(&codex)?;
            let state = state_db::open(&codex)?;

            let continuous_archive = if matches!(strategy, SwitchStrategy::Continuous) {
                let branch = active_branch.as_ref().ok_or_else(|| {
                    AppError::Other("continuous 模式缺少 active family 分支".into())
                })?;
                let old_rel = paths::checked_relative_path(&branch.rollout_relpath)?;
                let old_abs = codex.join(old_rel);
                if !old_abs.is_file() {
                    return Err(AppError::NotFound(format!(
                        "旧 active rollout 不存在，不能归档: {}",
                        old_abs.to_string_lossy()
                    )));
                }
                require_thread_row(&state, &branch.id)?;
                family::compute_integrity(&old_abs)?;
                let archived_dir = paths::archived_sessions_dir(&codex);
                let destination = archived_dir.join(old_abs.file_name().ok_or_else(|| {
                    AppError::Path(format!("rollout 缺少文件名: {}", old_abs.to_string_lossy()))
                })?);
                if destination.exists() {
                    return Err(AppError::Other(format!(
                        "归档目标已存在，拒绝覆盖: {}",
                        destination.to_string_lossy()
                    )));
                }
                Some((branch.id.clone(), old_abs, destination))
            } else {
                None
            };
            let source_snapshot = atomic_file::fingerprint(&source_rollout)?;
            let transaction = rusqlite::Transaction::new_unchecked(
                &state,
                rusqlite::TransactionBehavior::Immediate,
            )?;
            let mut journal = MutationJournal::default();
            let operation = (|| -> AppResult<()> {
                if let Some(activity) = &activity {
                    activity.ensure_unchanged()?;
                }
                // 1) 基于固定源快照写新文件并登记新 threads 行。
                journal.mutate_file(&new_abs, || {
                    write_cloned_rollout(
                        &source_rollout,
                        &new_abs,
                        &new_id,
                        &provider,
                        active_branch
                            .as_ref()
                            .map(|b| b.id.as_str())
                            .unwrap_or(&session_id),
                    )
                })?;
                inject_repair_fault("clone_after_new_rollout")?;
                require_unchanged_snapshot(&source_rollout, &source_snapshot, "克隆源 rollout ")?;
                sync_thread_from_rollout(&codex, &transaction, &new_abs)?;
                let new_brief = read_rollout_brief(&codex, &new_abs)?.ok_or_else(|| {
                    AppError::Other(format!(
                        "新分支 rollout 缺少有效 session_meta.id: {}",
                        new_abs.to_string_lossy()
                    ))
                })?;
                if !defer_desktop_state {
                    if let Some((thread_id, host_cwd)) =
                        project_assignment_record(&codex, &new_brief)
                    {
                        if let Some(receipt) =
                            crate::codex_projects::sync_thread_project_assignment_with_receipt(
                                &codex, &thread_id, &host_cwd,
                            )?
                        {
                            journal.register_project_state_receipt(receipt);
                        }
                    }
                }
                carry_thread_title(
                    &transaction,
                    active_branch
                        .as_ref()
                        .map(|b| b.id.as_str())
                        .unwrap_or(&session_id),
                    &new_id,
                )?;
                inject_repair_fault("clone_after_thread")?;

                // 2) Continuous 在移动旧 active 前再次绑定克隆时的同一源快照。
                if let Some((branch_id, old_abs, destination)) = continuous_archive.as_ref() {
                    require_unchanged_snapshot(old_abs, &source_snapshot, "旧 active rollout ")?;
                    family::archive_with_integrity(&mut store, &codex, &family_id, branch_id)?;
                    family::set_archive_origin(
                        &mut store,
                        &family_id,
                        branch_id,
                        ArchiveOrigin::ProviderSync,
                    )?;
                    require_unchanged_snapshot(old_abs, &source_snapshot, "旧 active rollout ")?;
                    if let Some(parent) = destination.parent() {
                        fs::create_dir_all(parent)?;
                    }
                    journal.move_file(old_abs, destination)?;
                    require_unchanged_snapshot(
                        destination,
                        &source_snapshot,
                        "已归档旧 active rollout ",
                    )?;
                    inject_repair_fault("clone_after_old_archive")?;
                    mark_thread_archived(&transaction, branch_id, destination)?;
                    let index_path = paths::session_index_path(&codex);
                    journal.mutate_file(&index_path, || remove_index_line(&codex, branch_id))?;
                    // 归档来源账本：切换 provider 的旧分支归因 ProviderSync（D10），
                    // 纳入同一 journal，失败回滚时 ledger 一并还原。
                    let ledger_path = paths::archive_ledger_path(&codex);
                    journal.mutate_file(&ledger_path, || {
                        let sha256 = store
                            .families
                            .get(&family_id)
                            .and_then(|f| f.chain.iter().find(|b| b.id == *branch_id))
                            .and_then(|b| b.sha256.clone());
                        crate::archive_ledger::record(
                            &codex,
                            branch_id,
                            ArchiveOrigin::ProviderSync,
                            Some(chrono::Utc::now().timestamp()),
                            Some(destination.to_string_lossy().into_owned()),
                            sha256,
                        )
                    })?;
                }

                // 3) 追加新分支为 active（Scatter 不移动旧文件，但 family active 同步切换）。
                let cloned_from_id = active_branch
                    .as_ref()
                    .map(|b| b.id.clone())
                    .unwrap_or_else(|| session_id.clone());
                let new_branch = FamilyBranch {
                    id: new_id.clone(),
                    provider: provider.clone(),
                    created_at: chrono::Utc::now().to_rfc3339(),
                    status: BranchStatus::Active,
                    rollout_relpath: new_rel.to_string_lossy().into_owned(),
                    sha256: None,
                    line_count: None,
                    note: Some(format!("cloned_from:{}", cloned_from_id)),
                    archive_origin: None,
                };
                if matches!(strategy, SwitchStrategy::Scatter) {
                    if let Some(f) = store.families.get_mut(&family_id) {
                        for b in f.chain.iter_mut() {
                            if matches!(b.status, BranchStatus::Active) {
                                b.status = BranchStatus::Archived;
                                b.archive_origin = Some(ArchiveOrigin::ProviderSync);
                            }
                        }
                        f.chain.push(new_branch);
                        f.active_id = new_id.clone();
                        f.updated_at = chrono::Utc::now().to_rfc3339();
                    }
                    store.index.insert(new_id.clone(), family_id.clone());
                } else {
                    family::append_branch(&mut store, &family_id, new_branch)?;
                }

                // 4) 索引和 family 都完成后才提交 SQLite 事务。
                let index_path = paths::session_index_path(&codex);
                journal.mutate_file(&index_path, || {
                    append_index_line(&codex, &new_id, &src_brief.first_user_message, &new_abs)
                })?;
                inject_repair_fault("clone_after_index")?;

                let family_path = paths::family_store_path(&codex);
                journal.mutate_file(&family_path, || family::save(&codex, &store))?;
                inject_repair_fault("clone_after_family_save")?;
                Ok(())
            })();
            if let Err(error) = operation {
                return Err(rollback_transaction_with_compensation(
                    transaction,
                    journal,
                    error,
                ));
            }
            commit_transaction_with_compensation(transaction, journal)?;

            report.new_id = Some(new_id);
            report.new_rollout_path = Some(new_abs.to_string_lossy().into_owned());
            report.desktop_restart_required = defer_desktop_state;
            report.ok = true;
            Ok(report)
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn clone_paginated_session_for_provider(
    codex: &Path,
    session_id: &str,
    provider: &str,
    src_brief: &RolloutBrief,
    store: &mut FamilyStore,
    family_id: &str,
    active_branch: Option<&FamilyBranch>,
    defer_desktop_state: bool,
    mut report: CloneReport,
    provider_forker: &mut dyn ProviderThreadForker,
) -> AppResult<CloneReport> {
    let source_thread_name = {
        let state = state_db::open_ro(codex)?;
        thread_display_name(&state, session_id)?.or_else(|| {
            (!src_brief.first_user_message.is_empty()).then(|| src_brief.first_user_message.clone())
        })
    };
    let fork = provider_forker.fork_paginated_thread(session_id, provider)?;
    if fork.id == session_id {
        return Err(AppError::Other(
            "Codex thread/fork 返回了源会话 ID，拒绝继续登记".into(),
        ));
    }
    let new_id = fork.id.clone();
    let result = (|| -> AppResult<PathBuf> {
        if let Some(name) = source_thread_name.as_deref() {
            provider_forker.set_forked_thread_name(&new_id, name)?;
        }
        let codex_root = codex.canonicalize().unwrap_or_else(|_| codex.to_path_buf());
        let response_path = fork
            .path
            .as_ref()
            .ok_or_else(|| AppError::Other("Codex thread/fork 响应缺少 rollout 路径".into()))?;
        let fork_path = paths::host_path_from_codex_record(codex, &response_path.to_string_lossy());
        let new_abs = fork_path.canonicalize().map_err(|error| {
            AppError::NotFound(format!(
                "Codex thread/fork 未生成可访问的 rollout：{} ({error})",
                fork_path.to_string_lossy()
            ))
        })?;
        crate::sessions::validate_codex_rollout_path(&codex_root, &new_abs, &new_id)?;
        let new_brief = read_rollout_brief(&codex_root, &new_abs)?.ok_or_else(|| {
            AppError::Other(format!(
                "Codex thread/fork rollout 缺少有效 session_meta.id：{}",
                new_abs.to_string_lossy()
            ))
        })?;
        if new_brief.id != new_id {
            return Err(AppError::Other(format!(
                "Codex thread/fork 响应 ID 与 rollout 不一致：响应 {new_id}，rollout {}",
                new_brief.id
            )));
        }
        if new_brief.model_provider.as_deref() != Some(provider)
            || fork.model_provider.as_deref() != Some(provider)
        {
            return Err(AppError::Other(format!(
                "Codex thread/fork 未写入目标 provider={provider}"
            )));
        }
        if new_brief.history_mode != "paginated" {
            return Err(AppError::Other(format!(
                "Codex thread/fork 返回 history_mode={}，期望 paginated",
                new_brief.history_mode
            )));
        }
        let new_rel = new_abs
            .strip_prefix(&codex_root)
            .map(Path::to_path_buf)
            .map_err(|_| {
                AppError::Path(format!(
                    "Codex thread/fork rollout 不在 Codex 目录内：{}",
                    new_abs.to_string_lossy()
                ))
            })?;

        let cloned_from_id = active_branch
            .map(|branch| branch.id.clone())
            .unwrap_or_else(|| session_id.to_string());
        let family = store
            .families
            .get_mut(family_id)
            .ok_or_else(|| AppError::NotFound(format!("provider 同步 family：{family_id}")))?;
        for branch in &mut family.chain {
            if matches!(branch.status, BranchStatus::Active) {
                branch.status = BranchStatus::Archived;
                branch.archive_origin = Some(ArchiveOrigin::ProviderSync);
            }
        }
        family.chain.push(FamilyBranch {
            id: new_id.clone(),
            provider: provider.to_string(),
            created_at: chrono::Utc::now().to_rfc3339(),
            status: BranchStatus::Active,
            rollout_relpath: new_rel.to_string_lossy().into_owned(),
            sha256: None,
            line_count: None,
            note: Some(format!("official_fork_from:{cloned_from_id}")),
            archive_origin: None,
        });
        family.active_id = new_id.clone();
        family.updated_at = chrono::Utc::now().to_rfc3339();
        store.index.insert(new_id.clone(), family_id.to_string());

        ensure_state_db_exists(codex)?;
        let state = state_db::open(codex)?;
        require_thread_row(&state, &new_id)?;
        let transaction =
            rusqlite::Transaction::new_unchecked(&state, rusqlite::TransactionBehavior::Immediate)?;
        let mut journal = MutationJournal::default();
        let mut thread_name = src_brief.first_user_message.clone();
        let operation = (|| -> AppResult<()> {
            carry_thread_title(&transaction, session_id, &new_id)?;
            if let Some(name) = thread_display_name(&transaction, &new_id)? {
                thread_name = name;
            }
            if !defer_desktop_state {
                if let Some((thread_id, host_cwd)) = project_assignment_record(codex, &new_brief) {
                    if let Some(receipt) =
                        crate::codex_projects::sync_thread_project_assignment_with_receipt(
                            codex, &thread_id, &host_cwd,
                        )?
                    {
                        journal.register_project_state_receipt(receipt);
                    }
                }
            }
            let index_path = paths::session_index_path(codex);
            let index_entry = journal.mutate_file(&index_path, || {
                append_index_line_with_location(codex, &new_id, &thread_name, &new_abs)
            })?;
            let family_path = paths::family_store_path(codex);
            journal.mutate_file(&family_path, || family::save(codex, store))?;
            inject_repair_fault("paginated_clone_after_family_save")?;

            let states = read_thread_states_for_ids(codex, [new_id.as_str()])?;
            let index_ids = if index_entry.is_current(codex)? {
                BTreeSet::from([new_id.clone()])
            } else {
                BTreeSet::new()
            };
            if !rollout_is_usable_provider_session(
                codex, &states, &index_ids, &new_id, provider, &new_abs,
            )? {
                return Err(AppError::Other(format!(
                    "Codex 官方 fork {} 的 provider 可见性复核未通过",
                    new_id
                )));
            }
            Ok(())
        })();
        let manager_result = match operation {
            Ok(()) => commit_transaction_with_compensation(transaction, journal),
            Err(error) => Err(rollback_transaction_with_compensation(
                transaction,
                journal,
                error,
            )),
        };
        drop(state);
        manager_result?;
        Ok(new_abs)
    })();

    let new_abs = match result {
        Ok(path) => path,
        Err(error) => {
            return Err(compensate_official_provider_fork(
                provider_forker,
                &new_id,
                error,
            ));
        }
    };
    report.new_id = Some(new_id);
    report.new_rollout_path = Some(paths::strip_verbatim(&new_abs.to_string_lossy()));
    report.desktop_restart_required = defer_desktop_state;
    report.ok = true;
    Ok(report)
}

fn compensate_official_provider_fork(
    provider_forker: &mut dyn ProviderThreadForker,
    thread_id: &str,
    primary_error: AppError,
) -> AppError {
    match provider_forker.delete_forked_thread(thread_id) {
        Ok(()) => primary_error,
        Err(cleanup_error) => AppError::Other(format!(
            "{primary_error}；清理 Codex 官方 fork {thread_id} 失败：{cleanup_error}"
        )),
    }
}

pub(crate) fn append_index_line(
    codex: &Path,
    id: &str,
    thread_name: &str,
    _rollout_abs: &Path,
) -> AppResult<()> {
    append_index_line_with_location(codex, id, thread_name, _rollout_abs).map(|_| ())
}

struct IndexEntryLocation {
    offset: u64,
    len: u64,
    fingerprint: atomic_file::FileFingerprint,
}

impl IndexEntryLocation {
    fn is_current(&self, codex: &Path) -> AppResult<bool> {
        use std::io::{Seek, SeekFrom};
        crate::operation_metrics::record(|c| c.local_index_checks += 1);
        let mut file = fs::File::open(paths::session_index_path(codex))?;
        file.seek(SeekFrom::Start(self.offset))?;
        Ok(atomic_file::fingerprint_reader(&mut file.take(self.len))? == self.fingerprint)
    }
}

fn append_index_line_with_location(
    codex: &Path,
    id: &str,
    thread_name: &str,
    _rollout_abs: &Path,
) -> AppResult<IndexEntryLocation> {
    let index_path = paths::session_index_path(codex);
    // 与 codex 原生 SessionIndexEntry 对齐：{ id, thread_name, updated_at: RFC3339 }
    // 不再写 rollout_path（codex 不识别），不再用毫秒数字（codex 期望 String）。
    let entry = serde_json::json!({
        "id": id,
        "thread_name": thread_name,
        "updated_at": chrono::Utc::now().to_rfc3339(),
    });
    let entry_line = serde_json::to_string(&entry)?;

    let expected = if index_path.is_file() {
        Some(atomic_file::fingerprint(&index_path)?)
    } else {
        None
    };
    let mut lines: Vec<String> = Vec::new();
    let mut replaced = false;
    if index_path.is_file() {
        let f = fs::File::open(&index_path)?;
        for line in BufReader::new(f).lines() {
            let line = line?;
            let is_match = match serde_json::from_str::<Value>(&line) {
                Ok(v) => {
                    v.get("id").and_then(|x| x.as_str()) == Some(id)
                        || v.get("session_id").and_then(|x| x.as_str()) == Some(id)
                }
                Err(_) => false,
            };
            if is_match {
                if !replaced {
                    lines.push(entry_line.clone());
                    replaced = true;
                }
            } else if !line.trim().is_empty() {
                lines.push(line);
            }
        }
    }
    if !replaced {
        lines.push(entry_line.clone());
    }

    let entry_bytes = format!("{entry_line}\n");
    let location = IndexEntryLocation {
        offset: lines
            .iter()
            .take_while(|line| *line != &entry_line)
            .map(|line| line.len() as u64 + 1)
            .sum(),
        len: entry_bytes.len() as u64,
        fingerprint: atomic_file::fingerprint_bytes(entry_bytes.as_bytes()),
    };
    let write_index = |file: &mut crate::atomic_file::AtomicWriter| -> AppResult<()> {
        for line in &lines {
            writeln!(file, "{line}")?;
        }
        Ok(())
    };
    if let Some(expected) = expected.as_ref() {
        atomic_file::replace_with_writer_if_unchanged(&index_path, expected, write_index)?;
    } else {
        atomic_file::create_with_writer_if_absent(&index_path, write_index)?;
    }
    Ok(location)
}

/// 列出"active 分支 provider ≠ target_provider"的 session id（去重，稳定顺序）。
///
/// - 优先读 `session_family.json`（单点真相）
/// - 对尚未进入 family store 的历史会话继续扫描 rollout，避免部分迁移状态漏处理
/// - 已在 target_provider 下存在 clone（同家族有匹配 provider 的分支）的不计入
#[derive(Debug, Clone, PartialEq, Eq)]
struct ProviderSyncTarget {
    session_id: String,
    rollout_path: PathBuf,
    is_paginated: bool,
}

fn list_mismatched_sessions(
    codex: &Path,
    target_provider: &str,
) -> AppResult<Vec<ProviderSyncTarget>> {
    list_mismatched_sessions_from_rollouts(
        codex,
        target_provider,
        scan_active_rollout_identities(codex)?,
    )
}

fn list_mismatched_sessions_from_rollouts(
    codex: &Path,
    target_provider: &str,
    active_rollouts: Vec<(PathBuf, RolloutIdentity)>,
) -> AppResult<Vec<ProviderSyncTarget>> {
    let scan = RepairScanContext::read(codex)?;
    list_mismatched_sessions_from_scan(codex, target_provider, active_rollouts, &scan)
}

fn list_mismatched_sessions_from_scan(
    codex: &Path,
    target_provider: &str,
    active_rollouts: Vec<(PathBuf, RolloutIdentity)>,
    scan: &RepairScanContext,
) -> AppResult<Vec<ProviderSyncTarget>> {
    use std::collections::BTreeSet;
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut family_managed_ids: BTreeSet<String> = BTreeSet::new();
    let mut out: Vec<ProviderSyncTarget> = Vec::new();
    let thread_states = &scan.thread_states;
    let index_ids = &scan.index_ids;
    // 同一逻辑会话只检查一次。优先采用 threads 中仍存在且身份匹配的路径；
    // 无记录时按续写文件及文件名选择，诊断无需为此读取完整对话。
    let mut selected_rollouts: BTreeMap<String, (PathBuf, RolloutIdentity)> = BTreeMap::new();
    for (path, identity) in active_rollouts {
        let replace = match selected_rollouts.get(&identity.id) {
            Some((existing_path, _)) => {
                let recorded_path = thread_states
                    .get(&identity.id)
                    .and_then(|state| state.rollout_path.as_deref())
                    .and_then(|recorded| {
                        crate::rollout_io::resolve(&paths::host_path_from_codex_record(
                            codex, recorded,
                        ))
                        .and_then(|path| path.canonicalize())
                        .ok()
                    });
                let matches_recorded = |path: &Path| {
                    recorded_path.as_ref().is_some_and(|recorded| {
                        path.canonicalize()
                            .is_ok_and(|candidate| candidate == *recorded)
                    })
                };
                (
                    matches_recorded(&path),
                    rollout_filename_is_paginated_continuation(&path),
                    path.file_name(),
                    &path,
                ) > (
                    matches_recorded(existing_path),
                    rollout_filename_is_paginated_continuation(existing_path),
                    existing_path.file_name(),
                    existing_path,
                )
            }
            None => true,
        };
        if replace {
            selected_rollouts.insert(identity.id.clone(), (path, identity));
        }
    }
    let active_rollouts: Vec<_> = selected_rollouts.into_values().collect();
    let paginated_ids: BTreeSet<_> = active_rollouts
        .iter()
        .filter(|(_, identity)| identity.is_paginated)
        .map(|(_, identity)| identity.id.as_str())
        .collect();
    let active_rollout_paths = active_rollouts
        .iter()
        .map(|(path, identity)| (identity.id.as_str(), path))
        .collect::<BTreeMap<_, _>>();
    let branch_is_usable = |branch: &FamilyBranch, expected_provider: &str| -> AppResult<bool> {
        let Some(path) = active_rollout_paths.get(branch.id.as_str()) else {
            return Ok(false);
        };
        rollout_is_usable_provider_session(
            codex,
            &thread_states,
            &index_ids,
            &branch.id,
            expected_provider,
            path,
        )
    };

    let store = family::load(codex)?;
    family_managed_ids.extend(store.index.keys().cloned());
    for f in store.families.values() {
        family_managed_ids.extend(f.chain.iter().map(|b| b.id.clone()));
        if let Some(active) = f.chain.iter().find(|b| b.id == f.active_id) {
            if !matches!(active.status, BranchStatus::Active) {
                continue;
            }
            // family/threads 可能遗留已经不存在的 active 分支。没有源 rollout 时，
            // provider 克隆无从执行；这类记录应由 orphan 清理处理，而不是制造必然失败的同步任务。
            let Some(active_rollout_path) = active_rollout_paths.get(active.id.as_str()) else {
                continue;
            };
            // 手工归档的 family head 仍保持逻辑 Active 角色，但不应被 provider
            // 批量同步重新复制成一条可见会话。
            if thread_states
                .get(&active.id)
                .is_some_and(|state| state.archived)
            {
                continue;
            }
            if thread_state_is_subagent(&thread_states, &active.id) {
                continue;
            }
            let active_provider = thread_states
                .get(&active.id)
                .and_then(|s| s.model_provider.as_deref())
                .unwrap_or(&active.provider);
            let state_drift = !branch_is_usable(active, active_provider)?;
            if (active_provider != target_provider || state_drift) && seen.insert(active.id.clone())
            {
                out.push(ProviderSyncTarget {
                    session_id: active.id.clone(),
                    rollout_path: (*active_rollout_path).clone(),
                    is_paginated: paginated_ids.contains(active.id.as_str()),
                });
            }
        }
    }

    for (p, identity) in active_rollouts {
        if family_managed_ids.contains(&identity.id) {
            continue;
        }
        if is_subagent_source(identity.source.as_deref()) {
            continue;
        }
        let provider = thread_states
            .get(&identity.id)
            .and_then(|s| s.model_provider.as_deref())
            .unwrap_or(identity.model_provider.as_str());
        let state_drift = !rollout_is_usable_provider_session(
            codex,
            &thread_states,
            &index_ids,
            &identity.id,
            provider,
            &p,
        )?;
        if (provider != target_provider || state_drift) && seen.insert(identity.id.clone()) {
            out.push(ProviderSyncTarget {
                session_id: identity.id,
                rollout_path: p,
                is_paginated: identity.is_paginated,
            });
        }
    }
    Ok(out)
}

fn list_mismatched_session_ids(codex: &Path, target_provider: &str) -> AppResult<Vec<String>> {
    Ok(list_mismatched_sessions(codex, target_provider)?
        .into_iter()
        .map(|target| target.session_id)
        .collect())
}

/// 返回当前 provider 实际会被批量同步处理的会话 ID。
///
/// 该计划与 `batch_clone_for_current_provider_with_lock` 复用同一套扫描逻辑，
/// 因此也包含尚未登记进 family store 的历史 rollout。
pub fn get_provider_sync_plan_with_lock(
    codex_dir: String,
    lock: &family::FamilyLock,
) -> AppResult<Vec<String>> {
    family::with_lock(lock, &PathBuf::from(&codex_dir), |_g| {
        let codex = PathBuf::from(codex_dir);
        let current_provider = effective_current_provider(&codex)?;
        list_mismatched_session_ids(&codex, &current_provider)
    })
}

/// 对所有 active 分支 provider ≠ 当前 provider 的家族批量克隆。
pub fn batch_clone_for_current_provider_with_lock(
    codex_dir: String,
    strategy: SwitchStrategy,
    dry_run: bool,
    lock: &family::FamilyLock,
) -> AppResult<Vec<CloneReport>> {
    batch_clone_for_current_provider_with_progress(
        codex_dir,
        strategy,
        dry_run,
        lock,
        |_, _, _, _| {},
    )
}

pub fn batch_clone_for_current_provider_with_progress<F>(
    codex_dir: String,
    strategy: SwitchStrategy,
    dry_run: bool,
    lock: &family::FamilyLock,
    mut on_progress: F,
) -> AppResult<Vec<CloneReport>>
where
    F: FnMut(usize, usize, Option<String>, Option<CloneReport>),
{
    let _measurement = crate::operation_metrics::Measurement::start("batch_provider_sync");
    let codex = PathBuf::from(&codex_dir);
    let cur = effective_current_provider(&codex)?;

    let targets = list_mismatched_sessions(&codex, &cur)?;
    let total = targets.len();
    let migrate_in_place = matches!(strategy, SwitchStrategy::Follow);
    on_progress(0, total, None, None);
    let mut activity = if dry_run {
        Vec::new()
    } else {
        crate::codex_activity::SessionActivityGuard::observe_batch(
            &codex,
            targets
                .iter()
                .filter(|target| migrate_in_place || !target.is_paginated)
                .map(|target| (target.session_id.clone(), vec![target.rollout_path.clone()]))
                .collect(),
        )?
    }
    .into_iter();

    let mut out: Vec<CloneReport> = Vec::new();
    let mut provider_forker = OfficialProviderThreadForker::new(codex.clone());
    for target in targets {
        let id = target.session_id;
        on_progress(out.len(), total, Some(id.clone()), None);
        let observed = if dry_run {
            Ok(None)
        } else if target.is_paginated && !migrate_in_place {
            Ok(Some(ProviderSyncActivity::Paginated))
        } else {
            activity
                .next()
                .expect("one observation per legacy target")
                .map(|guard| Some(ProviderSyncActivity::Observed(guard)))
        };
        let report = match observed.and_then(|observed| {
            family::with_lock(lock, &PathBuf::from(&codex_dir), |_g| {
                clone_session_for_provider_with_activity(
                    codex_dir.clone(),
                    id.clone(),
                    Some(cur.clone()),
                    strategy.clone(),
                    dry_run,
                    Some(&target.rollout_path),
                    &mut provider_forker,
                    observed,
                )
            })
        }) {
            Ok(report) => report,
            Err(e) => CloneReport {
                source_id: id,
                new_id: None,
                new_rollout_path: None,
                new_provider: cur.clone(),
                backup_path: None,
                desktop_restart_required: false,
                ok: false,
                skipped_reason: None,
                error: Some(e.to_string()),
            },
        };
        out.push(report.clone());
        on_progress(out.len(), total, None, Some(report));
    }
    Ok(out)
}

/// 回滚：把家族的 active 切回某个历史分支（把当前 active 归档，目标分支从归档恢复）。
pub fn rollback_family_active_with_lock(
    codex_dir: String,
    family_id: String,
    target_branch_id: String,
    lock: &family::FamilyLock,
) -> AppResult<()> {
    family::with_lock(lock, &PathBuf::from(&codex_dir), |_g| {
        rollback_family_active_locked(codex_dir, family_id, target_branch_id)
    })
}

fn rollback_family_active_locked(
    codex_dir: String,
    family_id: String,
    target_branch_id: String,
) -> AppResult<()> {
    let codex = PathBuf::from(&codex_dir);
    ensure_state_db_exists(&codex)?;
    let state = state_db::open(&codex)?;
    let mut store = family::load(&codex)?;
    let family = store
        .families
        .get(&family_id)
        .cloned()
        .ok_or_else(|| AppError::NotFound(format!("family: {}", family_id)))?;
    if family.active_id == target_branch_id {
        return Err(AppError::Other("目标分支已经是当前 active".into()));
    }

    // 先完成所有可预见条件的预检，再开始移动当前 active，避免目标异常造成半完成状态。
    let cur_active = family
        .chain
        .iter()
        .find(|b| b.id == family.active_id)
        .cloned()
        .ok_or_else(|| AppError::NotFound(format!("active branch: {}", family.active_id)))?;
    let target = family
        .chain
        .iter()
        .find(|b| b.id == target_branch_id)
        .cloned()
        .ok_or_else(|| {
            AppError::NotFound(format!(
                "branch not in family {}: {}",
                family_id, target_branch_id
            ))
        })?;

    let thread_states =
        read_thread_states_for_ids(&codex, [cur_active.id.as_str(), target.id.as_str()])?;
    let cur_abs =
        resolve_current_branch_rollout(&codex, &cur_active, thread_states.get(&cur_active.id))?;
    let cur_rel = paths::rollout_relpath(&cur_abs.to_string_lossy(), &codex);
    if !cur_rel.starts_with("sessions") {
        return Err(AppError::Other(
            "当前分支的 rollout 已归档，请刷新后重试".into(),
        ));
    }
    if !cur_abs.is_file() {
        return Err(AppError::NotFound(format!(
            "当前 active rollout 不存在，不能归档: {}",
            cur_abs.to_string_lossy()
        )));
    }
    require_thread_row(&state, &cur_active.id)?;
    let archived_dir = paths::archived_sessions_dir(&codex);
    let cur_archived_abs = archived_dir.join(cur_abs.file_name().unwrap_or_default());
    if cur_archived_abs.exists() {
        return Err(AppError::Other(format!(
            "当前 active 的归档目标已存在，取消切换: {}",
            cur_archived_abs.to_string_lossy()
        )));
    }

    let target_source_abs =
        resolve_current_branch_rollout(&codex, &target, thread_states.get(&target.id)).map_err(
            |e| match e {
                AppError::NotFound(message) => {
                    AppError::NotFound(format!("目标分支 rollout 丢失: {message}"))
                }
                other => other,
            },
        )?;
    let target_actual_rel = paths::rollout_relpath(&target_source_abs.to_string_lossy(), &codex);
    let target_rel = if target_actual_rel.starts_with("sessions") {
        target_actual_rel
    } else {
        let recorded = paths::checked_relative_path(&target.rollout_relpath)?;
        let filename = target_source_abs
            .file_name()
            .ok_or_else(|| AppError::Path("分支路径缺少文件名".into()))?;
        if recorded.starts_with("sessions") && recorded.file_name() == Some(filename) {
            recorded
        } else {
            let (y, m, d) = crate::sessions::active_rollout_date(
                &target_source_abs,
                &filename.to_string_lossy(),
            );
            PathBuf::from("sessions")
                .join(y)
                .join(m)
                .join(d)
                .join(filename)
        }
    };
    let expected_abs = codex.join(&target_rel);
    let archived_target_abs = archived_dir.join(target_rel.file_name().unwrap_or_default());
    let target_already_active = expected_abs.is_file();
    if target_already_active && archived_target_abs.exists() {
        return Err(AppError::Other(format!(
            "目标分支同时存在 active 与 archived 副本，取消切换: {} / {}",
            expected_abs.to_string_lossy(),
            archived_target_abs.to_string_lossy()
        )));
    }
    if !target_already_active && expected_abs.exists() {
        return Err(AppError::Other(format!(
            "目标分支恢复路径已被非文件条目占用: {}",
            expected_abs.to_string_lossy()
        )));
    }
    let target_brief = read_rollout_brief(&codex, &target_source_abs)?.ok_or_else(|| {
        AppError::Other(format!(
            "目标分支 rollout 缺少有效 session_meta.id: {}",
            target_source_abs.to_string_lossy()
        ))
    })?;
    if target_brief.id != target_branch_id {
        return Err(AppError::Other(format!(
            "目标分支 rollout id 不匹配：期望 {}，实际 {}",
            target_branch_id, target_brief.id
        )));
    }
    let activity = crate::codex_activity::SessionActivityGuard::observe(
        &codex,
        vec![
            (cur_active.id.clone(), vec![cur_abs.clone()]),
            (target_branch_id.clone(), vec![target_source_abs.clone()]),
        ],
    )?;
    // 分页分支切换保留各自历史，不把增量存根当作可逐行同步的完整文件。
    if !crate::logical_history::is_paginated(&cur_abs)? && target_brief.history_mode != "paginated"
    {
        let current_lines = read_rollout_lines(&cur_abs)?;
        let target_lines = read_rollout_lines(&target_source_abs)?;
        let (relation, _, appendable_to_target) =
            compare_rollout_lines(&current_lines, &target_lines);
        if relation == "active_ahead" {
            return Err(AppError::Other(format!(
                "目标分支落后当前 active {appendable_to_target} 行；请先把当前分支增量同步到目标分支，再设为当前"
            )));
        }
    }
    let current_snapshot = atomic_file::fingerprint(&cur_abs)?;
    let target_snapshot = atomic_file::fingerprint(&target_source_abs)?;
    let transaction =
        rusqlite::Transaction::new_unchecked(&state, rusqlite::TransactionBehavior::Immediate)?;
    let mut journal = MutationJournal::default();
    let operation = (|| -> AppResult<()> {
        activity.ensure_unchanged()?;
        // 原生 resume/revert 可能在预检与静默观察之间更换当前 rollout。
        // 事务内核对本次选取的路径，不让旧 family 路径覆盖新的 threads 指针。
        use rusqlite::OptionalExtension;
        for id in [&cur_active.id, &target.id] {
            let now: Option<Option<String>> = transaction
                .query_row(
                    "SELECT rollout_path FROM threads WHERE id = ?1",
                    [id],
                    |r| r.get(0),
                )
                .optional()?;
            if now != thread_states.get(id).map(|s| s.rollout_path.clone()) {
                return Err(AppError::SessionBusy(id.clone()));
            }
        }
        if let Some(record) = project_assignment_record(&codex, &target_brief) {
            if let Some(receipt) =
                crate::codex_projects::sync_missing_thread_project_assignment_records_with_receipt(
                    &codex,
                    &[record],
                )?
            {
                journal.register_project_state_receipt(receipt);
            }
        }

        // 当前 active 归档，并在同一 SQLite 事务内更新 threads。
        require_unchanged_snapshot(&cur_abs, &current_snapshot, "当前 active rollout ")?;
        if let Some(f) = store.families.get_mut(&family_id) {
            for branch in &mut f.chain {
                if branch.id == cur_active.id {
                    branch.rollout_relpath = cur_rel.to_string_lossy().into_owned();
                } else if branch.id == target.id {
                    branch.rollout_relpath = target_rel.to_string_lossy().into_owned();
                    branch.provider = target_brief
                        .model_provider
                        .clone()
                        .unwrap_or_else(|| DEFAULT_PROVIDER.into());
                }
            }
        }
        family::archive_with_integrity(&mut store, &codex, &family_id, &cur_active.id)?;
        require_unchanged_snapshot(&cur_abs, &current_snapshot, "当前 active rollout ")?;
        fs::create_dir_all(&archived_dir)?;
        journal.move_file(&cur_abs, &cur_archived_abs)?;
        require_unchanged_snapshot(
            &cur_archived_abs,
            &current_snapshot,
            "已归档当前 active rollout ",
        )?;
        inject_repair_fault("rollback_after_current_archive")?;
        mark_thread_archived(&transaction, &cur_active.id, &cur_archived_abs)?;
        let index_path = paths::session_index_path(&codex);
        journal.mutate_file(&index_path, || remove_index_line(&codex, &cur_active.id))?;
        // 归档来源账本：切换当前分支是被归档分支的归因 Manual（D10），
        // 纳入同一 journal，失败回滚时 ledger 一并还原。
        let ledger_path = paths::archive_ledger_path(&codex);
        journal.mutate_file(&ledger_path, || {
            let sha256 = store
                .families
                .get(&family_id)
                .and_then(|f| f.chain.iter().find(|b| b.id == cur_active.id))
                .and_then(|b| b.sha256.clone());
            crate::archive_ledger::record(
                &codex,
                &cur_active.id,
                ArchiveOrigin::Manual,
                Some(chrono::Utc::now().timestamp()),
                Some(cur_archived_abs.to_string_lossy().into_owned()),
                sha256,
            )
        })?;

        // 目标分支从归档恢复；Scatter 分支本就在 sessions/ 时无需移动。
        if !target_already_active {
            require_unchanged_snapshot(
                &target_source_abs,
                &target_snapshot,
                "待恢复目标 rollout ",
            )?;
            if let Some(parent) = expected_abs.parent() {
                fs::create_dir_all(parent)?;
            }
            journal.move_file(&target_source_abs, &expected_abs)?;
            require_unchanged_snapshot(&expected_abs, &target_snapshot, "已恢复目标 rollout ")?;
        } else {
            require_unchanged_snapshot(&expected_abs, &target_snapshot, "目标 rollout ")?;
        }
        inject_repair_fault("rollback_after_target_restore")?;
        sync_thread_from_rollout(&codex, &transaction, &expected_abs)?;
        let index_path = paths::session_index_path(&codex);
        journal.mutate_file(&index_path, || {
            append_index_line(
                &codex,
                &target_branch_id,
                &target_brief.first_user_message,
                &expected_abs,
            )
        })?;
        inject_repair_fault("rollback_after_index")?;

        family::set_active(&mut store, &family_id, &target_branch_id)?;
        let family_path = paths::family_store_path(&codex);
        journal.mutate_file(&family_path, || family::save(&codex, &store))?;
        inject_repair_fault("rollback_after_family_save")?;
        // 归档来源账本：目标分支已恢复为活跃，不再是归档会话，清理其 ledger 记录
        //（如 Continuous 切换时留下的 ProviderSync），纳入同一 journal 一并还原。
        let ledger_path = paths::archive_ledger_path(&codex);
        journal.mutate_file(&ledger_path, || {
            crate::archive_ledger::remove(&codex, &target_branch_id)
        })?;
        Ok(())
    })();
    if let Err(error) = operation {
        return Err(rollback_transaction_with_compensation(
            transaction,
            journal,
            error,
        ));
    }
    commit_transaction_with_compensation(transaction, journal)?;
    Ok(())
}

/// 删除一个家族分支：清理 family.chain + 复用 sessions::delete_one 的全套清理。
/// 不允许删除 active 分支（必须先切换或回滚）。
pub fn delete_family_branch_with_lock(
    codex_dir: String,
    family_id: String,
    branch_id: String,
    lock: &family::FamilyLock,
) -> AppResult<crate::models::DeleteResult> {
    family::with_lock(lock, &PathBuf::from(&codex_dir), |_g| {
        delete_family_branch_locked(codex_dir, family_id, branch_id)
    })
}

fn delete_family_branch_locked(
    codex_dir: String,
    family_id: String,
    branch_id: String,
) -> AppResult<crate::models::DeleteResult> {
    let codex = PathBuf::from(&codex_dir);
    let mut store = family::load(&codex)?;
    let family = store
        .families
        .get(&family_id)
        .cloned()
        .ok_or_else(|| AppError::NotFound(format!("family: {}", family_id)))?;
    if family.active_id == branch_id {
        return Err(AppError::Other(
            "不能删除当前 active 分支，请先切换到其他分支".into(),
        ));
    }
    if !family.chain.iter().any(|b| b.id == branch_id) {
        return Err(AppError::NotFound(format!(
            "branch not in family {}: {}",
            family_id, branch_id
        )));
    }

    // sessions 层按数据库、活动/归档 rollout、session_index 三处事实做完整清理与复核。
    let outcome = crate::sessions::delete_codex_artifacts(&codex, &branch_id)?;
    if outcome.structurally_removed {
        family::remove_non_active_branch(&mut store, &family_id, &branch_id)?;
        family::save(&codex, &store)?;
    }
    Ok(outcome.result)
}

/// 读取每个非 active 分支相对当前 active 分支的可同步状态。
/// 分页分支按有界继承链比较历史；旧格式保留物理行前缀同步口径。
pub fn get_family_branch_sync_states_with_lock(
    codex_dir: String,
    family_id: String,
    lock: &family::FamilyLock,
) -> AppResult<Vec<BranchSyncState>> {
    family::with_lock(lock, &PathBuf::from(&codex_dir), |_g| {
        get_family_branch_sync_states_locked(codex_dir, family_id)
    })
}

fn get_family_branch_sync_states_locked(
    codex_dir: String,
    family_id: String,
) -> AppResult<Vec<BranchSyncState>> {
    let codex = PathBuf::from(&codex_dir);
    let store = family::load(&codex)?;
    let family = store
        .families
        .get(&family_id)
        .cloned()
        .ok_or_else(|| AppError::NotFound(format!("family: {}", family_id)))?;
    let active_index = family
        .chain
        .iter()
        .position(|b| b.id == family.active_id)
        .ok_or_else(|| AppError::NotFound("active 分支缺失".into()))?;
    let thread_states =
        read_thread_states_for_ids(&codex, family.chain.iter().map(|b| b.id.as_str()))?;
    let histories: Vec<_> = family
        .chain
        .iter()
        .map(|branch| read_branch_history(&codex, branch, thread_states.get(&branch.id)))
        .collect();
    let active = &histories[active_index];
    let mut states = Vec::with_capacity(family.chain.len());
    for (branch, history) in family.chain.iter().zip(&histories) {
        let mut state = BranchSyncState {
            branch_id: branch.id.clone(),
            provider: history.as_ref().ok().map(|h| h.provider.clone()),
            rollout_relpath: history.as_ref().ok().map(|h| h.relpath.clone()),
            relation: "unavailable".into(),
            active_lines: active.as_ref().ok().map(|h| h.lines),
            branch_lines: history.as_ref().ok().map(|h| h.lines),
            appendable_lines_to_active: 0,
            appendable_lines_to_branch: 0,
            error: None,
        };
        match (active, history) {
            (Ok(a), Ok(b)) if a.paginated == b.paginated => {
                let (relation, to_active, to_branch) = compare_bodies(&a.body, &b.body);
                if branch.id == family.active_id {
                    state.relation = "current".into();
                } else {
                    state.relation = relation;
                    if !a.paginated {
                        state.appendable_lines_to_active = to_active;
                        state.appendable_lines_to_branch = to_branch;
                    }
                    if state.relation == "diverged" {
                        state.error =
                            Some(describe_rollout_divergence(&a.body, &b.body, a.paginated));
                    }
                }
            }
            (Ok(_), Ok(_)) => state.error = Some("两个分支的历史格式不同，暂不能比较".into()),
            (_, Err(e)) | (Err(e), _) => {
                if matches!(e, AppError::NotFound(_)) {
                    state.relation = "missing".into();
                }
                state.error = Some(e.to_string());
            }
        }
        states.push(state);
    }
    Ok(states)
}

struct BranchHistory {
    provider: String,
    relpath: String,
    paginated: bool,
    lines: u64,
    body: Vec<[u8; 32]>,
}

fn read_branch_history(
    codex: &Path,
    branch: &FamilyBranch,
    thread: Option<&ThreadRepairState>,
) -> AppResult<BranchHistory> {
    use sha2::{Digest, Sha256};
    let path = resolve_current_branch_rollout(codex, branch, thread)?;
    let identity = read_rollout_identity(&path)?
        .ok_or_else(|| AppError::Other("分支缺少 session_meta".into()))?;
    let (lines, body) = if identity.is_paginated {
        let history = crate::logical_history::read_view(&path, None)?;
        let mut body = Vec::new();
        let mut lines = 0;
        for record in history.records() {
            lines += 1;
            // 原生 fork/resume 写入分支自己的设置快照，不代表新增对话。
            // 保留所有正文、工具、上下文和未知记录的完整值，不做模糊匹配。
            if record["type"] == "session_meta"
                || (record["type"] == "event_msg"
                    && matches!(
                        record["payload"]["type"].as_str(),
                        Some("thread_settings_applied" | "session_cloned")
                    ))
            {
                continue;
            }
            body.push(Sha256::digest(serde_json::to_vec(record)?).into());
        }
        (lines, body)
    } else {
        let lines = read_rollout_lines(&path)?;
        let body = comparable_body(&lines)
            .iter()
            .map(|line| Sha256::digest(line.as_bytes()).into())
            .collect();
        (lines.len() as u64, body)
    };
    Ok(BranchHistory {
        provider: thread
            .and_then(|s| s.model_provider.clone())
            .unwrap_or(identity.model_provider),
        relpath: paths::rollout_relpath(&path.to_string_lossy(), codex)
            .to_string_lossy()
            .into_owned(),
        paginated: identity.is_paginated,
        lines,
        body,
    })
}

fn resolve_current_branch_rollout(
    codex: &Path,
    branch: &FamilyBranch,
    thread: Option<&ThreadRepairState>,
) -> AppResult<PathBuf> {
    let path = match thread
        .and_then(|t| t.rollout_path.as_deref())
        .filter(|p| !p.is_empty())
    {
        Some(raw) => {
            let path = paths::host_path_from_codex_record(codex, raw);
            if path.is_absolute() {
                path
            } else {
                codex.join(path)
            }
        }
        None => resolve_branch_rollout(codex, branch)?,
    };
    let path = crate::rollout_io::resolve(&path)?;
    let relative = paths::rollout_relpath(&path.to_string_lossy(), codex);
    let root = relative.components().next().map(|c| c.as_os_str());
    if !matches!(
        root.and_then(|r| r.to_str()),
        Some("sessions" | "archived_sessions")
    ) {
        return Err(AppError::Path(
            "分支 rollout 不在当前数据根的会话目录内".into(),
        ));
    }
    crate::path_safety::validate_descendant(
        codex,
        &path,
        crate::path_safety::EntryKind::File,
        false,
        "分支 rollout",
    )?;
    if read_rollout_identity(&path)?
        .as_ref()
        .map(|m| m.id.as_str())
        != Some(branch.id.as_str())
    {
        return Err(AppError::Other(format!(
            "分支 rollout 身份与会话 {} 不一致",
            branch.id
        )));
    }
    Ok(path)
}

/// 把某个非 active 分支的新增内容安全合并到当前 active 分支。
/// 场景：克隆 / 修复后继续在旧分支（如 archived 的 custom）上追加了新消息，
/// 希望这部分增量也能在当前 provider 的 active 分支里可见。
/// 策略：仅当源分支是 active 分支的"行级前缀超集"时允许合并。
pub fn sync_branch_into_active_with_lock(
    codex_dir: String,
    family_id: String,
    source_branch_id: String,
    lock: &family::FamilyLock,
) -> AppResult<SyncBranchReport> {
    family::with_lock(lock, &PathBuf::from(&codex_dir), |_g| {
        sync_branch_into_active_locked(codex_dir, family_id, source_branch_id)
    })
}

fn sync_branch_into_active_locked(
    codex_dir: String,
    family_id: String,
    source_branch_id: String,
) -> AppResult<SyncBranchReport> {
    let active_id = active_branch_id(&codex_dir, &family_id)?;
    if active_id == source_branch_id {
        return Err(AppError::Other("源分支即为当前 active，无需同步".into()));
    }
    let r = append_branch_extras_locked(codex_dir, family_id, source_branch_id, active_id.clone())?;
    Ok(SyncBranchReport {
        active_id,
        source_id: r.source_id,
        appended_lines: r.appended_lines,
        total_lines: r.total_lines,
    })
}

/// 把当前 active 分支新增内容同步到某个历史分支。
/// 场景：当前 provider 继续对话后，历史 provider 分支落后；同步后再切回该 provider
/// 时也能带上当前分支的新增上下文。
pub fn sync_active_into_branch_with_lock(
    codex_dir: String,
    family_id: String,
    target_branch_id: String,
    lock: &family::FamilyLock,
) -> AppResult<BranchSyncReport> {
    family::with_lock(lock, &PathBuf::from(&codex_dir), |_g| {
        let active_id = active_branch_id(&codex_dir, &family_id)?;
        if active_id == target_branch_id {
            return Err(AppError::Other("目标分支即为当前 active，无需同步".into()));
        }
        append_branch_extras_locked(codex_dir, family_id, active_id, target_branch_id)
    })
}

fn active_branch_id(codex_dir: &str, family_id: &str) -> AppResult<String> {
    let codex = PathBuf::from(codex_dir);
    let store = family::load(&codex)?;
    let family = store
        .families
        .get(family_id)
        .ok_or_else(|| AppError::NotFound(format!("family: {}", family_id)))?;
    Ok(family.active_id.clone())
}

fn append_branch_extras_locked(
    codex_dir: String,
    family_id: String,
    source_branch_id: String,
    target_branch_id: String,
) -> AppResult<BranchSyncReport> {
    let codex = PathBuf::from(&codex_dir);
    let mut store = family::load(&codex)?;
    let family = store
        .families
        .get(&family_id)
        .cloned()
        .ok_or_else(|| AppError::NotFound(format!("family: {}", family_id)))?;
    if source_branch_id == target_branch_id {
        return Err(AppError::Other("源分支和目标分支相同，无需同步".into()));
    }
    let source_branch = family
        .chain
        .iter()
        .find(|b| b.id == source_branch_id)
        .cloned()
        .ok_or_else(|| AppError::NotFound(format!("branch: {}", source_branch_id)))?;
    let mut target_branch = family
        .chain
        .iter()
        .find(|b| b.id == target_branch_id)
        .cloned()
        .ok_or_else(|| AppError::NotFound(format!("branch: {}", target_branch_id)))?;

    let thread_states = read_thread_states_for_ids(
        &codex,
        [source_branch.id.as_str(), target_branch.id.as_str()],
    )?;
    let source_abs = resolve_current_branch_rollout(
        &codex,
        &source_branch,
        thread_states.get(&source_branch.id),
    )?;
    let target_abs = resolve_current_branch_rollout(
        &codex,
        &target_branch,
        thread_states.get(&target_branch.id),
    )?;
    let target_abs = crate::rollout_io::materialize_for_write(&target_abs)?;
    store = family::load(&codex)?;
    target_branch.provider = read_rollout_identity(&target_abs)?
        .ok_or_else(|| AppError::Other("目标分支缺少 session_meta".into()))?
        .model_provider;
    let target_archived = target_abs.starts_with(paths::archived_sessions_dir(&codex));
    let activity = crate::codex_activity::SessionActivityGuard::observe(
        &codex,
        vec![
            (source_branch_id.clone(), vec![source_abs.clone()]),
            (target_branch_id.clone(), vec![target_abs.clone()]),
        ],
    )?;
    let source_lines = read_rollout_lines(&source_abs)?;
    let target_fingerprint = atomic_file::fingerprint(&target_abs)?;
    let target_lines = read_rollout_lines(&target_abs)?;

    validate_source_has_target_prefix(&source_lines, &target_lines)?;

    // 取过滤掉克隆痕迹行后的"可比较 body"；写入时也按这个口径来，
    // 避免把 source 里的 trace 又传染给 target。
    let source_body = comparable_body(&source_lines);
    let target_body = comparable_body(&target_lines);
    let extras: Vec<String> = source_body[target_body.len()..]
        .iter()
        .map(|line| {
            rewrite_session_meta_identity(
                line,
                &source_branch.id,
                &target_branch.id,
                &target_branch.provider,
                None,
            )
            .map(|rewritten| rewritten.unwrap_or_else(|| (*line).clone()))
        })
        .collect::<AppResult<_>>()?;
    let appended = u32::try_from(extras.len())
        .map_err(|_| AppError::Other("同步增量行数超过 u32 可表示范围".into()))?;
    let final_line_count = usize::from(!target_lines.is_empty()) + target_body.len() + extras.len();
    let final_line_count = u32::try_from(final_line_count)
        .map_err(|_| AppError::Other("同步后总行数超过 u32 可表示范围".into()))?;

    ensure_state_db_exists(&codex)?;
    let state = state_db::open(&codex)?;
    let transaction =
        rusqlite::Transaction::new_unchecked(&state, rusqlite::TransactionBehavior::Immediate)?;
    let mut journal = MutationJournal::default();
    let operation = (|| -> AppResult<()> {
        activity.ensure_unchanged()?;
        journal.mutate_file(&target_abs, || {
            atomic_file::replace_with_writer_if_unchanged(
                &target_abs,
                &target_fingerprint,
                |file| {
                    // 保留目标的 session_meta（首行），后续 body 一律按过滤口径重写
                    if let Some(first) = target_lines.first() {
                        writeln!(file, "{}", first)?;
                    }
                    for line in target_body.iter() {
                        if let Some(rewritten) = rewrite_session_meta_identity(
                            line,
                            &target_branch.id,
                            &target_branch.id,
                            &target_branch.provider,
                            None,
                        )? {
                            writeln!(file, "{rewritten}")?;
                        } else {
                            writeln!(file, "{}", line)?;
                        }
                    }
                    for line in extras.iter() {
                        writeln!(file, "{}", line)?;
                    }
                    Ok(())
                },
            )
        })?;

        if !upsert_thread_from_rollout(&codex, &transaction, &target_abs, target_archived)? {
            return Err(AppError::InvalidCodexDir(format!(
                "同步后的 rollout 缺少有效 session_meta.id: {}",
                target_abs.to_string_lossy()
            )));
        }
        if !target_archived {
            let brief = read_rollout_brief(&codex, &target_abs)?.ok_or_else(|| {
                AppError::InvalidCodexDir(format!(
                    "同步后的 rollout 缺少有效 session_meta.id: {}",
                    target_abs.to_string_lossy()
                ))
            })?;
            let thread_name = brief.first_user_message.clone();
            let index_path = paths::session_index_path(&codex);
            journal.mutate_file(&index_path, || {
                append_index_line(&codex, &target_branch.id, &thread_name, &target_abs)
            })?;
            if let Some(record) = project_assignment_record(&codex, &brief) {
                if let Some(receipt) = crate::codex_projects::sync_missing_thread_project_assignment_records_with_receipt(
                    &codex,
                    &[record],
                )? {
                    journal.register_project_state_receipt(receipt);
                }
            }
        }

        if let Some(f) = store.families.get_mut(&family_id) {
            if let Some(b) = f.chain.iter_mut().find(|b| b.id == target_branch_id) {
                if target_branch.id == family.active_id {
                    b.sha256 = None;
                    b.line_count = None;
                } else {
                    let (sha, lines) = family::compute_integrity(&target_abs)?;
                    b.sha256 = Some(sha);
                    b.line_count = Some(lines);
                }
                b.note = Some(format!("synced_from:{}", source_branch_id));
            }
            f.updated_at = chrono::Utc::now().to_rfc3339();
        }
        let family_path = paths::family_store_path(&codex);
        journal.mutate_file(&family_path, || family::save(&codex, &store))?;
        inject_repair_fault("branch_sync_after_family_save")?;
        Ok(())
    })();
    if let Err(error) = operation {
        return Err(rollback_transaction_with_compensation(
            transaction,
            journal,
            error,
        ));
    }
    commit_transaction_with_compensation(transaction, journal)?;

    Ok(BranchSyncReport {
        source_id: source_branch_id,
        target_id: target_branch_id,
        appended_lines: appended,
        total_lines: final_line_count,
    })
}

fn resolve_branch_rollout(codex: &Path, branch: &FamilyBranch) -> AppResult<PathBuf> {
    let rel = paths::checked_relative_path(&branch.rollout_relpath)?;
    let main = codex.join(&rel);
    if let Ok(main) = crate::rollout_io::resolve(&main) {
        return Ok(main);
    }
    let archived = paths::archived_sessions_dir(codex).join(rel.file_name().unwrap_or_default());
    if let Ok(archived) = crate::rollout_io::resolve(&archived) {
        return Ok(archived);
    }
    Err(AppError::NotFound(format!(
        "分支 rollout 丢失: {}",
        rel.to_string_lossy()
    )))
}

fn read_rollout_lines(path: &Path) -> AppResult<Vec<String>> {
    Ok(crate::rollout_io::reader(path)?
        .lines()
        .collect::<std::io::Result<Vec<_>>>()?)
}

/// 判断一行是否是"克隆痕迹"（本工具早期写入的元事件，对内容比较来说是噪声）。
/// 这类行只在新分支里出现，不应让两份 rollout 被判为分叉。
fn is_clone_trace_line(line: &str) -> bool {
    serde_json::from_str::<Value>(line)
        .ok()
        .and_then(|v| {
            let typ = v.get("type")?.as_str()?.to_string();
            if typ != "event_msg" {
                return None;
            }
            let sub = v.get("payload")?.get("type")?.as_str()?.to_string();
            Some(sub == "session_cloned")
        })
        .unwrap_or(false)
}

/// 取 rollout 的可比较 body：跳过第 1 行 session_meta，过滤已知的克隆痕迹行。
fn comparable_body(lines: &[String]) -> Vec<&String> {
    lines
        .iter()
        .skip(1)
        .filter(|l| !is_clone_trace_line(l))
        .collect()
}

fn compare_rollout_lines(active_lines: &[String], branch_lines: &[String]) -> (String, u32, u32) {
    let active_body = comparable_body(active_lines);
    let branch_body = comparable_body(branch_lines);
    compare_bodies(&active_body, &branch_body)
}

fn compare_bodies<T: PartialEq>(active_body: &[T], branch_body: &[T]) -> (String, u32, u32) {
    if branch_body == active_body {
        ("same".into(), 0, 0)
    } else if branch_body.len() > active_body.len() && branch_body.starts_with(&active_body[..]) {
        (
            "branch_ahead".into(),
            (branch_body.len() - active_body.len()) as u32,
            0,
        )
    } else if active_body.len() > branch_body.len() && active_body.starts_with(&branch_body[..]) {
        (
            "active_ahead".into(),
            0,
            (active_body.len() - branch_body.len()) as u32,
        )
    } else {
        ("diverged".into(), 0, 0)
    }
}

fn describe_rollout_divergence<T: PartialEq>(
    active_body: &[T],
    branch_body: &[T],
    paginated: bool,
) -> String {
    let common_lines = active_body
        .iter()
        .zip(branch_body.iter())
        .take_while(|(active, branch)| active == branch)
        .count();
    if paginated {
        format!("两个分支在共同历史 {common_lines} 条后有不同记录；切换分支不会自动合并历史")
    } else {
        format!("两份 rollout 在共同前缀 {common_lines} 行后均有不同记录，无法安全做前缀同步；模型切换本身不会创建会话分支")
    }
}

fn validate_source_has_target_prefix(
    source_lines: &[String],
    target_lines: &[String],
) -> AppResult<()> {
    if [source_lines, target_lines].iter().any(|lines| {
        lines
            .first()
            .and_then(|line| serde_json::from_str::<Value>(line).ok())
            .is_some_and(|v| v["payload"]["history_mode"] == "paginated")
    }) {
        return Err(AppError::Other(
            "分页分支通过继承链共享历史，不能使用旧格式的逐行追加同步；可切换到所需分支继续对话"
                .into(),
        ));
    }
    if source_lines.is_empty() || target_lines.is_empty() {
        return Err(AppError::Other("源或目标分支为空 rollout".into()));
    }
    let source_body = comparable_body(source_lines);
    let target_body = comparable_body(target_lines);
    if source_body.len() <= target_body.len() {
        return Err(AppError::Other(format!(
            "源分支无新增内容（源 {} 行，目标 {} 行；不计 session_meta 与克隆痕迹）",
            source_body.len(),
            target_body.len()
        )));
    }
    if !source_body.starts_with(&target_body[..]) {
        for (i, target_line) in target_body.iter().enumerate() {
            if source_body.get(i) != Some(target_line) {
                return Err(AppError::Other(format!(
                    "两份内容从第 {} 行（不计 session_meta 与克隆痕迹）开始出现冲突，无法安全同步。请先切换分支后人工处理",
                    i + 1
                )));
            }
        }
        return Err(AppError::Other("两份内容已分叉，无法安全同步".into()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{BranchStatus, Family, FamilyBranch, FamilyStore};
    use std::collections::BTreeMap;

    #[test]
    fn round2_diagnosis_reuses_one_index_and_thread_scan() -> AppResult<()> {
        let codex = temp_codex_dir("round2-diagnosis-scans");
        let state = create_full_state(&codex)?;
        write_rollout(&codex, "scan-a", DEFAULT_PROVIDER)?;
        let (report, counters) = crate::operation_metrics::measured(|| {
            diagnose_codex_state(codex.to_string_lossy().into_owned())
        });
        assert_eq!(report?.rollout_count, 1);
        assert_eq!(counters.thread_table_scans, 1);
        assert_eq!(counters.index_scans, 1);
        drop(state);
        fs::remove_dir_all(codex)?;
        Ok(())
    }

    #[test]
    fn round2_batch_verification_only_reads_affected_records() -> AppResult<()> {
        let codex = temp_codex_dir("round2-batch-scans");
        let state = create_full_state(&codex)?;
        for id in ["scan-a", "scan-b", "scan-c"] {
            write_rollout(&codex, id, DEFAULT_PROVIDER)?;
        }
        let (reports, counters) = crate::operation_metrics::measured(|| {
            batch_clone_for_current_provider_with_lock(
                codex.to_string_lossy().into_owned(),
                SwitchStrategy::Scatter,
                false,
                &family::FamilyLock::default(),
            )
        });
        assert!(reports?.iter().all(|report| report.ok));
        assert_eq!(counters.thread_table_scans, 1);
        assert_eq!(counters.index_scans, 1);
        assert_eq!(counters.local_thread_queries, 3);
        assert_eq!(counters.local_index_checks, 3);
        drop(state);
        fs::remove_dir_all(codex)?;
        Ok(())
    }

    #[test]
    fn round2_local_verification_rejects_changed_records() -> AppResult<()> {
        let codex = temp_codex_dir("round2-local-checks");
        let state = create_full_state(&codex)?;
        write_rollout(&codex, "local-a", DEFAULT_PROVIDER)?;
        let rollout = family::scan_rollouts(&codex)?.remove(0);
        let entry = append_index_line_with_location(&codex, "local-a", "old name", &rollout)?;
        assert!(entry.is_current(&codex)?);
        fs::write(paths::session_index_path(&codex), "{\"id\":\"other\"}\n")?;
        assert!(!entry.is_current(&codex)?);
        sync_thread_from_rollout(&codex, &state, &rollout)?;
        state.execute(
            "UPDATE threads SET model_provider='external' WHERE id='local-a'",
            [],
        )?;
        let current = read_thread_states_for_ids(&codex, ["local-a"])?;
        assert_eq!(
            current["local-a"].model_provider.as_deref(),
            Some("external")
        );
        drop(state);
        fs::remove_dir_all(codex)?;
        Ok(())
    }

    #[test]
    fn round2_core_repairs_share_the_source_write_lock() -> AppResult<()> {
        let codex = temp_codex_dir("round2-core-lock");
        fs::create_dir_all(&codex)?;
        let mutex = family::test_mutex(&codex);
        let guard = mutex.lock().unwrap();
        let source = codex.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            tx.send(repair_session_index(
                source.to_string_lossy().into_owned(),
                false,
            ))
            .unwrap()
        });
        let before_release = rx.recv_timeout(std::time::Duration::from_millis(100));
        drop(guard);
        assert!(
            before_release.is_err(),
            "core repair must wait for a same-source mutation"
        );
        rx.recv_timeout(std::time::Duration::from_secs(5))
            .unwrap()?;
        worker.join().unwrap();
        fs::remove_dir_all(codex)?;
        Ok(())
    }

    #[test]
    fn opencode_parent_sources_are_subagent_sessions() {
        assert!(is_subagent_source(Some("parent:ses_parent")));
        assert!(is_subagent_source(Some("PARENT: ses_parent")));
        assert!(!is_subagent_source(Some("parent:")));
    }

    fn temp_codex_dir(name: &str) -> PathBuf {
        let unique = format!(
            "{}-{}-{}",
            name,
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap()
        );
        std::env::temp_dir().join(unique)
    }

    struct FakeProviderThreadForker {
        codex: PathBuf,
        fork_count: usize,
        delete_count: usize,
        resume_count: usize,
        resume_outcome: &'static str,
    }

    impl FakeProviderThreadForker {
        fn new(codex: PathBuf) -> Self {
            Self {
                codex,
                fork_count: 0,
                delete_count: 0,
                resume_count: 0,
                resume_outcome: "ok",
            }
        }
    }

    impl FakeProviderThreadForker {
        fn fake_fork(
            &mut self,
            thread_id: &str,
            model_provider: &str,
            include_turns: bool,
        ) -> AppResult<crate::codex_app_server::ForkedThread> {
            self.fork_count += 1;
            let source = family::scan_rollouts(&self.codex)?
                .into_iter()
                .find(|path| {
                    read_rollout_identity(path)
                        .ok()
                        .flatten()
                        .is_some_and(|identity| identity.id == thread_id)
                })
                .ok_or_else(|| AppError::NotFound(format!("test source: {thread_id}")))?;
            let raw = fs::read_to_string(source)?;
            let mut meta: Value = serde_json::from_str(
                raw.lines()
                    .next()
                    .ok_or_else(|| AppError::Other("test source is empty".into()))?,
            )?;
            let new_id = format!("official-paginated-fork-{}", self.fork_count);
            meta["payload"]["id"] = Value::String(new_id.clone());
            meta["payload"]["model_provider"] = Value::String(model_provider.to_string());
            meta["payload"]["history_mode"] = Value::String("paginated".to_string());
            meta["payload"]["history_base"] = serde_json::json!({"thread_id": thread_id});
            let path = self
                .codex
                .join("sessions/2026/04/24")
                .join(format!("rollout-{new_id}.jsonl"));
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
            let mut lines = vec![serde_json::to_string(&meta)?];
            if include_turns {
                lines.extend(raw.lines().skip(1).map(str::to_string));
            }
            fs::write(&path, format!("{}\n", lines.join("\n")))?;
            let state = state_db::open(&self.codex)?;
            sync_thread_from_rollout(&self.codex, &state, &path)?;
            Ok(crate::codex_app_server::ForkedThread {
                id: new_id,
                path: Some(path),
                model_provider: Some(model_provider.to_string()),
            })
        }
    }

    impl ProviderThreadForker for FakeProviderThreadForker {
        fn read_provider_thread(
            &mut self,
            id: &str,
        ) -> AppResult<crate::codex_app_server::ForkedThread> {
            let states = read_thread_states_for_ids(&self.codex, [id])?;
            let state = &states[id];
            let provider = if self.resume_outcome == "legacy_creation_provider" {
                Some("custom".into())
            } else {
                state.model_provider.clone()
            };
            Ok(crate::codex_app_server::ForkedThread {
                id: id.into(),
                model_provider: provider,
                path: state.rollout_path.as_ref().map(PathBuf::from),
            })
        }

        fn resume_provider_thread(
            &mut self,
            id: &str,
            provider: &str,
        ) -> AppResult<crate::codex_app_server::ForkedThread> {
            self.resume_count += 1;
            if self.resume_outcome.starts_with("mismatch_") && self.resume_count == 1 {
                return Err(AppError::NativeProviderMismatch {
                    method: "thread/resume".into(),
                    message: "synthetic modelProviderMismatch".into(),
                    native_version: Some(
                        if self.resume_outcome == "mismatch_future" {
                            "0.168.0"
                        } else {
                            "0.167.1"
                        }
                        .into(),
                    ),
                    model_provider: "custom".into(),
                    current_model_provider: provider.into(),
                });
            }
            if self.resume_outcome == "mismatch_then_fail" && self.resume_count > 1 {
                return Err(AppError::Other(
                    "synthetic resume failed before persistence".into(),
                ));
            }
            if self.resume_outcome == "before_write" {
                return Err(AppError::Other("native resume unavailable".into()));
            }
            let before = self.read_provider_thread(id)?;
            let path = before.path.as_ref().unwrap();
            let mut file = fs::OpenOptions::new().append(true).open(path)?;
            if self.resume_outcome != "database_only" {
                writeln!(
                    file,
                    "{}",
                    serde_json::json!({"type": "event_msg", "payload": {
                        "type": "thread_settings_applied", "thread_id": id,
                        "thread_settings": {"model_provider_id": provider}
                    }})
                )?;
            }
            if self.resume_outcome == "concurrent_history" {
                writeln!(
                    file,
                    "{}",
                    serde_json::json!({"type": "event_msg", "payload": {
                        "type": "user_message", "message": "new user content"
                    }})
                )?;
            }
            let state = state_db::open(&self.codex)?;
            state.execute(
                "UPDATE threads SET model_provider=?1 WHERE id=?2",
                [provider, id],
            )?;
            if let Some(column) = self.resume_outcome.strip_prefix("change_db_") {
                assert!(["cwd", "sandbox_policy", "approval_mode", "source"].contains(&column));
                state.execute(
                    &format!("UPDATE threads SET {column}='unexpected' WHERE id=?1"),
                    [id],
                )?;
            }
            if matches!(
                self.resume_outcome,
                "change_settings_permissions" | "foreign_settings_permissions"
            ) {
                let settings_owner = if self.resume_outcome == "foreign_settings_permissions" {
                    "other-thread"
                } else {
                    id
                };
                writeln!(
                    file,
                    "{}",
                    serde_json::json!({
                        "type": "event_msg", "payload": {
                            "type": "thread_settings_applied", "thread_id": settings_owner,
                            "thread_settings": {
                                "model_provider_id": provider,
                                "permission_profile": {"type": "unrestricted"},
                                "approvals_reviewer": "unexpected"
                            }
                        }
                    })
                )?;
            }
            if matches!(
                self.resume_outcome,
                "change_header_source" | "change_header_instructions"
            ) {
                drop(file);
                let raw = fs::read_to_string(path)?;
                let mut lines = raw.lines();
                let mut header: Value = serde_json::from_str(lines.next().unwrap())?;
                let field = if self.resume_outcome == "change_header_instructions" {
                    "base_instructions"
                } else {
                    "source"
                };
                header["payload"][field] = Value::String("unexpected".into());
                fs::write(
                    path,
                    format!("{header}\n{}\n", lines.collect::<Vec<_>>().join("\n")),
                )?;
            }
            if self.resume_outcome == "lost_reply" {
                return Err(AppError::Other("response lost".into()));
            }
            let mut result = self.read_provider_thread(id)?;
            result.model_provider = Some(provider.into());
            if self.resume_outcome == "wrong_id" {
                result.id = "wrong-id".into();
            }
            Ok(result)
        }

        fn fork_paginated_thread(
            &mut self,
            thread_id: &str,
            model_provider: &str,
        ) -> AppResult<crate::codex_app_server::ForkedThread> {
            self.fake_fork(thread_id, model_provider, false)
        }

        fn fork_paginated_thread_with_turns(
            &mut self,
            thread_id: &str,
            model_provider: &str,
        ) -> AppResult<crate::codex_app_server::ForkedThread> {
            self.fake_fork(thread_id, model_provider, true)
        }

        fn delete_forked_thread(&mut self, thread_id: &str) -> AppResult<()> {
            self.delete_count += 1;
            let state = state_db::open(&self.codex)?;
            state.execute("DELETE FROM threads WHERE id = ?", [thread_id])?;
            drop(state);
            for path in family::scan_rollouts(&self.codex)? {
                if read_rollout_identity(&path)?.is_some_and(|identity| identity.id == thread_id) {
                    fs::remove_file(path)?;
                }
            }
            Ok(())
        }

        fn set_forked_thread_name(&mut self, _thread_id: &str, _name: &str) -> AppResult<()> {
            Ok(())
        }
    }

    fn write_global_state(codex: &Path, state: Value) -> AppResult<()> {
        fs::create_dir_all(codex)?;
        fs::write(
            paths::codex_global_state_json_path(codex),
            serde_json::to_vec(&state)?,
        )?;
        Ok(())
    }

    fn thread_project_assignment(codex: &Path, thread_id: &str) -> AppResult<Option<Value>> {
        let state: Value =
            serde_json::from_slice(&fs::read(paths::codex_global_state_json_path(codex))?)?;
        Ok(state
            .get("thread-project-assignments")
            .and_then(Value::as_object)
            .and_then(|assignments| assignments.get(thread_id))
            .cloned())
    }

    fn assert_thread_project_cwd(codex: &Path, thread_id: &str, cwd: &str) -> AppResult<()> {
        let assignment = thread_project_assignment(codex, thread_id)?
            .unwrap_or_else(|| panic!("missing project assignment for {thread_id}"));
        assert_eq!(assignment["projectKind"], "local");
        assert_eq!(assignment["cwd"], cwd);
        Ok(())
    }

    fn write_rollout_in(codex: &Path, root: &str, id: &str, provider: &str) -> AppResult<()> {
        let rollout_dir = codex.join(root).join("2026").join("04").join("22");
        fs::create_dir_all(&rollout_dir)?;
        let path = rollout_dir.join(format!("rollout-{}.jsonl", id));
        let line = serde_json::json!({
            "timestamp": "2026-04-22T00:00:00Z",
            "type": "session_meta",
            "payload": {
                "id": id,
                "model_provider": provider,
                "cwd": "F:\\project\\example"
            }
        });
        fs::write(path, format!("{}\n", serde_json::to_string(&line)?))?;
        Ok(())
    }

    fn write_rollout(codex: &Path, id: &str, provider: &str) -> AppResult<()> {
        write_rollout_in(codex, "sessions", id, provider)
    }

    fn write_rollout_with_events(codex: &Path, id: &str, events: &[Value]) -> AppResult<PathBuf> {
        let rollout_dir = codex.join("sessions").join("2026").join("04").join("22");
        fs::create_dir_all(&rollout_dir)?;
        let rollout = rollout_dir.join(format!("rollout-{id}.jsonl"));
        let mut lines = vec![serde_json::json!({
            "timestamp": "2026-04-22T00:00:00Z",
            "type": "session_meta",
            "payload": {
                "id": id,
                "model_provider": DEFAULT_PROVIDER,
                "cwd": r"F:\project\example",
                "history_mode": "paginated"
            }
        })];
        lines.extend_from_slice(events);
        fs::write(
            &rollout,
            format!(
                "{}\n",
                lines
                    .iter()
                    .map(Value::to_string)
                    .collect::<Vec<_>>()
                    .join("\n")
            ),
        )?;
        Ok(rollout)
    }

    #[test]
    fn rollout_brief_reads_paginated_user_message() -> AppResult<()> {
        let codex = temp_codex_dir("cc-session-manager-paginated-preview-test");
        let rollout = write_rollout_with_events(
            &codex,
            "paginated-preview",
            &[serde_json::json!({
                "timestamp": "2026-04-22T00:00:01Z",
                "type": "event_msg",
                "payload": {
                    "type": "item_completed",
                    "thread_id": "paginated-preview",
                    "turn_id": "turn-1",
                    "item": {
                        "type": "UserMessage",
                        "content": [
                            {"type": "text", "text": "## My request for Codex:\n修复新版会话"},
                            {"type": "local_image", "path": r"C:\temp\reference.png"}
                        ]
                    }
                }
            })],
        )?;

        let brief = read_rollout_brief(&codex, &rollout)?.expect("rollout brief");
        assert_eq!(brief.first_user_message, "修复新版会话");

        fs::remove_dir_all(&codex).ok();
        Ok(())
    }

    #[test]
    fn rollout_brief_uses_placeholder_for_paginated_image_only_message() -> AppResult<()> {
        let codex = temp_codex_dir("cc-session-manager-paginated-image-preview-test");
        let rollout = write_rollout_with_events(
            &codex,
            "paginated-image-preview",
            &[serde_json::json!({
                "timestamp": "2026-04-22T00:00:01Z",
                "type": "event_msg",
                "payload": {
                    "type": "item_completed",
                    "item": {
                        "type": "UserMessage",
                        "content": [{"type": "local_image", "path": r"C:\temp\reference.png"}]
                    }
                }
            })],
        )?;

        let brief = read_rollout_brief(&codex, &rollout)?.expect("rollout brief");
        assert_eq!(
            brief.first_user_message,
            IMAGE_ONLY_USER_MESSAGE_PLACEHOLDER
        );

        fs::remove_dir_all(&codex).ok();
        Ok(())
    }

    /// 与 write_rollout_in 相同，但 session_meta 带 source 字段（子代理场景）。
    fn write_rollout_with_source(
        codex: &Path,
        root: &str,
        id: &str,
        provider: &str,
        source: &str,
    ) -> AppResult<()> {
        let rollout_dir = codex.join(root).join("2026").join("04").join("22");
        fs::create_dir_all(&rollout_dir)?;
        let path = rollout_dir.join(format!("rollout-{id}.jsonl"));
        let line = serde_json::json!({
            "timestamp": "2026-04-22T00:00:00Z",
            "type": "session_meta",
            "payload": {
                "id": id,
                "model_provider": provider,
                "cwd": "F:\\project\\example",
                "source": source
            }
        });
        fs::write(path, format!("{}\n", serde_json::to_string(&line)?))?;
        Ok(())
    }

    fn write_rollout_with_cwd(codex: &Path, id: &str, cwd: &Path) -> AppResult<()> {
        let rollout_dir = codex.join("sessions").join("2026").join("04").join("22");
        fs::create_dir_all(&rollout_dir)?;
        let path = rollout_dir.join(format!("rollout-{}.jsonl", id));
        let line = serde_json::json!({
            "timestamp": "2026-04-22T00:00:00Z",
            "type": "session_meta",
            "payload": {
                "id": id,
                "model_provider": DEFAULT_PROVIDER,
                "cwd": cwd.to_string_lossy()
            }
        });
        fs::write(path, format!("{}\n", serde_json::to_string(&line)?))?;
        Ok(())
    }

    #[test]
    fn rollout_brief_prefers_latest_turn_context_cwd_over_session_meta() -> AppResult<()> {
        let codex = temp_codex_dir("cc-session-manager-latest-turn-cwd-test");
        let rollout_dir = codex.join("sessions").join("2026").join("04").join("22");
        fs::create_dir_all(&rollout_dir)?;
        let rollout = rollout_dir.join("rollout-latest-turn-cwd.jsonl");
        let lines = [
            serde_json::json!({
                "timestamp": "2026-04-22T00:00:00Z",
                "type": "session_meta",
                "payload": {
                    "id": "latest-turn-cwd",
                    "model_provider": DEFAULT_PROVIDER,
                    "cwd": r"F:\project\old"
                }
            }),
            serde_json::json!({
                "timestamp": "2026-04-22T00:00:01Z",
                "type": "turn_context",
                "payload": {"cwd": r"F:\project\intermediate"}
            }),
            serde_json::json!({
                "timestamp": "2026-04-22T00:00:02Z",
                "type": "turn_context",
                "payload": {"cwd": r"F:\project\current"}
            }),
        ];
        fs::write(
            &rollout,
            format!(
                "{}\n",
                lines
                    .iter()
                    .map(Value::to_string)
                    .collect::<Vec<_>>()
                    .join("\n")
            ),
        )?;

        let brief = read_rollout_brief(&codex, &rollout)?.expect("rollout brief");
        assert_eq!(brief.cwd.as_deref(), Some(r"F:\project\current"));

        fs::remove_dir_all(&codex).ok();
        Ok(())
    }

    #[test]
    fn rebuild_threads_keeps_cwd_rewritten_by_move_instead_of_restoring_old_turn() -> AppResult<()>
    {
        let codex = temp_codex_dir("cc-session-manager-move-repair-cwd-test");
        let id = "move-then-repair-cwd";
        let rollout_dir = codex.join("sessions").join("2026").join("04").join("22");
        fs::create_dir_all(&rollout_dir)?;
        let rollout = rollout_dir.join(format!("rollout-{id}.jsonl"));
        let lines = [
            serde_json::json!({
                "timestamp": "2026-04-22T00:00:00Z",
                "type": "session_meta",
                "payload": {"id": id, "model_provider": DEFAULT_PROVIDER, "cwd": r"F:\old"}
            }),
            serde_json::json!({
                "timestamp": "2026-04-22T00:00:01Z",
                "type": "turn_context",
                "payload": {"cwd": r"F:\historical"}
            }),
            serde_json::json!({
                "timestamp": "2026-04-22T00:00:02Z",
                "type": "turn_context",
                "payload": {"cwd": r"F:\current-before-move"}
            }),
            serde_json::json!({
                "timestamp": "2026-04-22T00:00:03Z",
                "type": "event_msg",
                "payload": {"type": "user_message", "message": "repair me"}
            }),
        ];
        fs::write(
            &rollout,
            format!(
                "{}\n",
                lines
                    .iter()
                    .map(Value::to_string)
                    .collect::<Vec<_>>()
                    .join("\n")
            ),
        )?;
        let state = create_full_state(&codex)?;
        drop(state);

        crate::codex_rollout_cwd::rewrite_effective_cwd(&rollout, id, r"F:\moved")?;
        let report = rebuild_threads_table(codex.to_string_lossy().into_owned(), false)?;
        assert_eq!(report.upserted, 1);

        let state = state_db::open_ro(&codex)?;
        let cwd: String = state.query_row("SELECT cwd FROM threads WHERE id = ?", [id], |row| {
            row.get(0)
        })?;
        assert_eq!(cwd, r"F:\moved");
        let turns = fs::read_to_string(&rollout)?
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|value| value["type"] == "turn_context")
            .collect::<Vec<_>>();
        assert_eq!(turns[0]["payload"]["cwd"], r"F:\historical");
        assert_eq!(turns[1]["payload"]["cwd"], r"F:\moved");

        drop(state);
        fs::remove_dir_all(&codex).ok();
        Ok(())
    }

    fn write_claude_session(claude: &Path, id: &str) -> AppResult<()> {
        let dir = claude.join("projects").join("sample-project");
        fs::create_dir_all(&dir)?;
        let line = serde_json::json!({
            "sessionId": id,
            "cwd": "F:\\project\\example",
            "timestamp": "2026-04-22T00:00:00Z",
            "type": "user",
            "message": {"role": "user", "content": "hello"}
        });
        fs::write(
            dir.join(format!("{id}.jsonl")),
            format!("{}\n", serde_json::to_string(&line)?),
        )?;
        Ok(())
    }

    fn create_minimal_state(codex: &Path) -> AppResult<rusqlite::Connection> {
        fs::create_dir_all(codex)?;
        let conn = rusqlite::Connection::open(codex.join("state_5.sqlite"))?;
        conn.execute(
            "CREATE TABLE threads (
                id TEXT PRIMARY KEY,
                rollout_path TEXT,
                model_provider TEXT,
                source TEXT,
                archived INTEGER
            )",
            [],
        )?;
        Ok(conn)
    }

    fn create_full_state(codex: &Path) -> AppResult<rusqlite::Connection> {
        fs::create_dir_all(codex)?;
        let conn = rusqlite::Connection::open(codex.join("state_5.sqlite"))?;
        let cols = THREADS_COLS
            .iter()
            .map(|name| {
                if *name == "id" {
                    "id TEXT PRIMARY KEY".to_string()
                } else if *name == "archived" {
                    "archived INTEGER".to_string()
                } else {
                    format!("{name} TEXT")
                }
            })
            .collect::<Vec<_>>()
            .join(",");
        conn.execute(&format!("CREATE TABLE threads ({cols})"), [])?;
        Ok(conn)
    }

    fn write_conversation_rollout(codex: &Path, id: &str) -> AppResult<PathBuf> {
        let rollout_dir = codex.join("sessions").join("2026").join("04").join("23");
        fs::create_dir_all(&rollout_dir)?;
        let path = rollout_dir.join(format!("rollout-{id}.jsonl"));
        let lines = vec![
            serde_json::json!({
                "timestamp": "2026-04-23T00:00:00Z",
                "type": "session_meta",
                "payload": {
                    "id": id,
                    "model_provider": DEFAULT_PROVIDER,
                    "cwd": "F:\\project\\example",
                    "source": DEFAULT_THREAD_SOURCE
                }
            })
            .to_string(),
            serde_json::json!({
                "timestamp": "2026-04-23T00:00:01Z",
                "type": "event_msg",
                "payload": {
                    "type": "user_message",
                    "message": "First request"
                }
            })
            .to_string(),
            serde_json::json!({
                "timestamp": "2026-04-23T00:00:02Z",
                "type": "response_item",
                "payload": {
                    "type": "message",
                    "role": "assistant",
                    "content": [{"type": "output_text", "text": "Stable answer"}]
                }
            })
            .to_string(),
            serde_json::json!({
                "timestamp": "2026-04-23T00:00:03Z",
                "type": "response_item",
                "payload": {
                    "type": "function_call",
                    "name": "decode_image"
                }
            })
            .to_string(),
            "{not valid json".to_string(),
        ];
        fs::write(&path, format!("{}\n", lines.join("\n")))?;
        Ok(path)
    }

    fn write_token_rollout(codex: &Path, id: &str) -> AppResult<PathBuf> {
        let rollout_dir = codex.join("sessions").join("2026").join("04").join("24");
        fs::create_dir_all(&rollout_dir)?;
        let path = rollout_dir.join(format!("rollout-{id}.jsonl"));
        let lines = vec![
            serde_json::json!({
                "timestamp": "2026-04-24T00:00:00Z",
                "type": "session_meta",
                "payload": {
                    "id": id,
                    "model_provider": DEFAULT_PROVIDER,
                    "cwd": "F:\\project\\example",
                    "source": DEFAULT_THREAD_SOURCE
                }
            })
            .to_string(),
            serde_json::json!({
                "timestamp": "2026-04-24T00:00:01Z",
                "type": "event_msg",
                "payload": {
                    "type": "token_count",
                    "info": {
                        "total_token_usage": {
                            "total_tokens": 2_468_000
                        }
                    }
                }
            })
            .to_string(),
        ];
        fs::write(&path, format!("{}\n", lines.join("\n")))?;
        Ok(path)
    }

    fn write_index_line(codex: &Path, id: &str) -> AppResult<()> {
        let line = serde_json::json!({
            "id": id,
            "thread_name": "First request",
            "updated_at": "2026-04-23T00:00:02Z"
        });
        fs::write(
            paths::session_index_path(codex),
            format!("{}\n", serde_json::to_string(&line)?),
        )?;
        Ok(())
    }

    fn prepare_provider_switch_fixture(codex: &Path, id: &str) -> AppResult<PathBuf> {
        let source_rel = format!("sessions/2026/04/24/rollout-{id}.jsonl");
        let source = codex.join(&source_rel);
        write_sync_rollout(&source, id, "custom", &[])?;
        create_full_state(codex)?;
        {
            let state = state_db::open(codex)?;
            sync_thread_from_rollout(codex, &state, &source)?;
        }
        write_index_line(codex, id)?;
        write_global_state(codex, serde_json::json!({"local-projects": {}}))?;
        Ok(source)
    }

    fn prepare_paginated_provider_switch_fixture(codex: &Path, id: &str) -> AppResult<PathBuf> {
        let source = prepare_provider_switch_fixture(codex, id)?;
        let raw = fs::read_to_string(&source)?;
        let mut lines = raw.lines();
        let mut meta: Value = serde_json::from_str(lines.next().expect("session meta"))?;
        meta["payload"]["history_mode"] = Value::String("paginated".to_string());
        let mut rewritten = vec![serde_json::to_string(&meta)?];
        rewritten.extend(lines.map(str::to_string));
        fs::write(&source, format!("{}\n", rewritten.join("\n")))?;
        let state = state_db::open(codex)?;
        sync_thread_from_rollout(codex, &state, &source)?;
        drop(state);
        Ok(source)
    }

    fn write_sync_rollout(path: &Path, id: &str, provider: &str, body: &[String]) -> AppResult<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let meta = serde_json::json!({
            "timestamp": "2026-04-24T00:00:00Z",
            "type": "session_meta",
            "payload": {
                "id": id,
                "model_provider": provider,
                "cwd": "F:\\project\\example",
                "source": DEFAULT_THREAD_SOURCE
            }
        })
        .to_string();
        let mut lines = vec![meta];
        lines.extend(body.iter().cloned());
        fs::write(path, format!("{}\n", lines.join("\n")))?;
        Ok(())
    }

    fn save_two_branch_family(
        codex: &Path,
        source_id: &str,
        source_provider: &str,
        source_relpath: &str,
        target_id: &str,
        target_provider: &str,
        target_relpath: &str,
    ) -> AppResult<()> {
        let family = Family {
            family_id: source_id.to_string(),
            root_id: source_id.to_string(),
            title: "sync family".to_string(),
            chain: vec![
                FamilyBranch {
                    id: source_id.to_string(),
                    provider: source_provider.to_string(),
                    created_at: "2026-04-24T00:00:00Z".to_string(),
                    status: BranchStatus::Active,
                    rollout_relpath: source_relpath.to_string(),
                    sha256: None,
                    line_count: None,
                    note: None,
                    archive_origin: None,
                },
                FamilyBranch {
                    id: target_id.to_string(),
                    provider: target_provider.to_string(),
                    created_at: "2026-04-24T00:00:00Z".to_string(),
                    status: BranchStatus::Archived,
                    rollout_relpath: target_relpath.to_string(),
                    sha256: None,
                    line_count: None,
                    note: None,
                    archive_origin: None,
                },
            ],
            active_id: source_id.to_string(),
            updated_at: "2026-04-24T00:00:00Z".to_string(),
        };
        let mut families = BTreeMap::new();
        families.insert(source_id.to_string(), family);
        let mut index = BTreeMap::new();
        index.insert(source_id.to_string(), source_id.to_string());
        index.insert(target_id.to_string(), source_id.to_string());
        family::save(
            codex,
            &FamilyStore {
                version: 1,
                families,
                index,
            },
        )
    }

    struct RollbackFixture {
        source_id: String,
        target_id: String,
        source_path: PathBuf,
        source_archived_path: PathBuf,
        target_active_path: PathBuf,
        target_archived_path: PathBuf,
    }

    fn prepare_rollback_fixture(codex: &Path, suffix: &str) -> AppResult<RollbackFixture> {
        let source_id = format!("rollback-source-{suffix}");
        let target_id = format!("rollback-target-{suffix}");
        let source_rel = format!("sessions/2026/04/24/rollout-{source_id}.jsonl");
        let target_rel = format!("sessions/2026/04/24/rollout-{target_id}.jsonl");
        let source_path = codex.join(&source_rel);
        let target_active_path = codex.join(&target_rel);
        let source_archived_path =
            paths::archived_sessions_dir(codex).join(format!("rollout-{source_id}.jsonl"));
        let target_archived_path =
            paths::archived_sessions_dir(codex).join(format!("rollout-{target_id}.jsonl"));

        write_sync_rollout(&source_path, &source_id, "custom", &[])?;
        write_sync_rollout(&target_archived_path, &target_id, DEFAULT_PROVIDER, &[])?;
        create_full_state(codex)?;
        {
            let state = state_db::open(codex)?;
            sync_thread_from_rollout(codex, &state, &source_path)?;
            assert!(upsert_thread_from_rollout(
                codex,
                &state,
                &target_archived_path,
                true,
            )?);
        }
        write_index_line(codex, &source_id)?;
        write_global_state(codex, serde_json::json!({"local-projects": {}}))?;
        save_two_branch_family(
            codex,
            &source_id,
            "custom",
            &source_rel,
            &target_id,
            DEFAULT_PROVIDER,
            &target_rel,
        )?;
        Ok(RollbackFixture {
            source_id,
            target_id,
            source_path,
            source_archived_path,
            target_active_path,
            target_archived_path,
        })
    }

    fn read_thread_location(codex: &Path, id: &str) -> AppResult<(String, i64)> {
        let state = state_db::open_ro(codex)?;
        Ok(state.query_row(
            "SELECT rollout_path, CAST(archived AS INTEGER) FROM threads WHERE id = ?",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?)
    }

    #[test]
    fn duplicate_session_keeps_source_and_registers_independent_copy() -> AppResult<()> {
        let codex = temp_codex_dir("cc-session-manager-duplicate-session-test");
        let source_id = "duplicate-session-source";
        let source = write_conversation_rollout(&codex, source_id)?;
        let source_before = fs::read(&source)?;
        let state = create_full_state(&codex)?;
        state.execute("ALTER TABLE threads ADD COLUMN name TEXT", [])?;
        sync_thread_from_rollout(&codex, &state, &source)?;
        state.execute(
            "UPDATE threads SET title = 'Pinned source title', name = 'Pinned source name' WHERE id = ?",
            [source_id],
        )?;
        drop(state);
        write_index_line(&codex, source_id)?;
        write_global_state(&codex, serde_json::json!({"local-projects": {}}))?;
        crate::provenance::record_conversion(
            &codex,
            "codex",
            source_id,
            "claude",
            "claude-source-session",
            Some("native"),
        )?;

        let report = duplicate_session_with_lock(
            codex.to_string_lossy().into_owned(),
            source_id.to_string(),
            source.to_string_lossy().into_owned(),
            &family::FamilyLock::default(),
        )?;

        assert_eq!(report.source_id, source_id);
        assert_ne!(report.new_id, source_id);
        assert!(source.is_file());
        assert_eq!(fs::read(&source)?, source_before);
        let duplicated = PathBuf::from(&report.new_rollout_path);
        assert!(duplicated.is_file());
        let duplicated_brief = read_rollout_brief(&codex, &duplicated)?
            .expect("duplicated rollout must contain session metadata");
        assert_eq!(duplicated_brief.id, report.new_id);
        assert_eq!(
            BufReader::new(fs::File::open(&duplicated)?)
                .lines()
                .collect::<Result<Vec<_>, _>>()?
                .len() as u64,
            report.total_lines
        );

        let state = state_db::open_ro(&codex)?;
        let (rollout_path, title, name, archived): (String, String, String, i64) = state
            .query_row(
            "SELECT rollout_path, title, name, CAST(archived AS INTEGER) FROM threads WHERE id = ?",
            [&report.new_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )?;
        assert_eq!(PathBuf::from(rollout_path), duplicated);
        assert_eq!(title, "Pinned source title");
        assert_eq!(name, "Pinned source name");
        assert_eq!(archived, 0);
        let thread_count: i64 =
            state.query_row("SELECT COUNT(*) FROM threads", [], |row| row.get(0))?;
        assert_eq!(thread_count, 2);
        drop(state);

        let index_ids = read_session_index_ids(&codex)?;
        assert!(index_ids.contains(source_id));
        assert!(index_ids.contains(&report.new_id));

        let provenance: Value =
            serde_json::from_slice(&fs::read(paths::session_provenance_path(&codex))?)?;
        let copied_origin = &provenance["sessions"][format!("codex:{}", report.new_id)];
        assert_eq!(copied_origin["source_provider"], "claude");
        assert_eq!(copied_origin["source_id"], "claude-source-session");
        assert_eq!(copied_origin["conversion_mode"], "native");
        assert_thread_project_cwd(&codex, &report.new_id, r"F:\project\example")?;

        fs::remove_dir_all(codex).ok();
        Ok(())
    }

    #[test]
    fn duplicate_session_rolls_back_file_thread_and_index_after_late_failure() -> AppResult<()> {
        let codex = temp_codex_dir("cc-session-manager-duplicate-rollback-test");
        let source_id = "duplicate-rollback-source";
        let source = write_conversation_rollout(&codex, source_id)?;
        let source_before = fs::read(&source)?;
        let state = create_full_state(&codex)?;
        sync_thread_from_rollout(&codex, &state, &source)?;
        drop(state);
        write_index_line(&codex, source_id)?;
        crate::provenance::record_conversion(
            &codex,
            "codex",
            source_id,
            "claude",
            "rollback-source-session",
            Some("native"),
        )?;
        let index_before = fs::read(paths::session_index_path(&codex))?;
        let provenance_before = fs::read(paths::session_provenance_path(&codex))?;
        let global_state = paths::codex_global_state_json_path(&codex);
        fs::write(&global_state, "{broken json")?;
        let global_before = fs::read(&global_state)?;

        let error = duplicate_session_with_lock(
            codex.to_string_lossy().into_owned(),
            source_id.to_string(),
            source.to_string_lossy().into_owned(),
            &family::FamilyLock::default(),
        )
        .expect_err("invalid global state must abort a full duplicate");

        assert!(error.to_string().contains("全局状态 JSON 损坏"), "{error}");
        assert_eq!(fs::read(&source)?, source_before);
        assert_eq!(family::scan_rollouts(&codex)?, vec![source.clone()]);
        assert_eq!(fs::read(paths::session_index_path(&codex))?, index_before);
        assert_eq!(
            fs::read(paths::session_provenance_path(&codex))?,
            provenance_before
        );
        assert_eq!(fs::read(&global_state)?, global_before);
        let state = state_db::open_ro(&codex)?;
        let thread_ids = state
            .prepare("SELECT id FROM threads ORDER BY id")?
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        assert_eq!(thread_ids, vec![source_id.to_string()]);
        drop(state);

        fs::remove_dir_all(codex).ok();
        Ok(())
    }

    #[test]
    fn duplicate_session_rejects_rollout_outside_codex_roots() -> AppResult<()> {
        let codex = temp_codex_dir("cc-session-manager-duplicate-outside-root-test");
        fs::create_dir_all(paths::sessions_dir(&codex))?;
        let source_id = "duplicate-outside-root-source";
        let external_root = temp_codex_dir("cc-session-manager-external-rollout-test");
        let external = external_root.join(format!("rollout-{source_id}.jsonl"));
        write_sync_rollout(&external, source_id, DEFAULT_PROVIDER, &[])?;
        let external_before = fs::read(&external)?;

        let error = duplicate_session_with_lock(
            codex.to_string_lossy().into_owned(),
            source_id.to_string(),
            external.to_string_lossy().into_owned(),
            &family::FamilyLock::default(),
        )
        .expect_err("an external rollout must not be duplicated");

        assert!(error.to_string().contains("不在 sessions"), "{error}");
        assert_eq!(fs::read(&external)?, external_before);
        assert!(family::scan_rollouts(&codex)?.is_empty());
        assert!(!paths::state_db_path(&codex)?.exists());

        fs::remove_dir_all(codex).ok();
        fs::remove_dir_all(external_root).ok();
        Ok(())
    }

    #[test]
    fn provider_config_defaults_only_for_missing_or_valid_omission() -> AppResult<()> {
        let codex = temp_codex_dir("cc-session-manager-provider-config-test");
        fs::create_dir_all(&codex)?;

        assert_eq!(effective_current_provider(&codex)?, DEFAULT_PROVIDER);

        fs::write(paths::config_toml_path(&codex), "")?;
        assert_eq!(effective_current_provider(&codex)?, DEFAULT_PROVIDER);

        fs::write(
            paths::config_toml_path(&codex),
            "[model_providers.custom]\nname = \"Custom\"\n",
        )?;
        assert_eq!(effective_current_provider(&codex)?, DEFAULT_PROVIDER);

        fs::write(
            paths::config_toml_path(&codex),
            "model_provider = \"  custom  \"\n",
        )?;
        assert_eq!(effective_current_provider(&codex)?, "custom");

        for invalid in [
            "model_provider = \"   \"\n",
            "model_provider = 42\n",
            "model_provider = [\n",
        ] {
            fs::write(paths::config_toml_path(&codex), invalid)?;
            assert!(effective_current_provider(&codex).is_err(), "{invalid}");
            assert!(get_provider_info(codex.to_string_lossy().into_owned()).is_err());
            assert!(clone_session_for_provider_locked(
                codex.to_string_lossy().into_owned(),
                "any-session".to_string(),
                Some("custom".to_string()),
                SwitchStrategy::Scatter,
                true,
            )
            .is_err());
        }

        fs::remove_file(paths::config_toml_path(&codex))?;
        fs::create_dir(paths::config_toml_path(&codex))?;
        assert!(effective_current_provider(&codex).is_err());

        fs::remove_dir_all(&codex).ok();
        Ok(())
    }

    #[test]
    fn provider_clone_finds_target_by_header_before_reading_unrelated_rollouts() -> AppResult<()> {
        let codex = temp_codex_dir("cc-session-manager-provider-clone-header-scan-test");
        for id in ["provider-scan-a", "provider-scan-b", "provider-scan-c"] {
            write_rollout(&codex, id, DEFAULT_PROVIDER)?;
        }

        // Select the final path returned by the real scanner. This keeps the regression
        // meaningful without assuming WalkDir's ordering contract.
        let rollouts = family::scan_rollouts(&codex)?;
        let target = rollouts.last().expect("fixture rollouts");
        let target_id = read_rollout_identity(target)?.expect("target identity").id;
        for rollout in rollouts.iter().take(rollouts.len().saturating_sub(1)) {
            append_unfinished_rollout_body(rollout)?;
        }

        let report = clone_session_for_provider_locked(
            codex.to_string_lossy().into_owned(),
            target_id,
            Some("custom".to_string()),
            SwitchStrategy::Scatter,
            true,
        )?;

        assert!(report.ok);
        assert_eq!(report.new_provider, "custom");
        assert_eq!(
            report.skipped_reason.as_deref(),
            Some("dry_run: 不会写入磁盘")
        );
        fs::remove_dir_all(codex).ok();
        Ok(())
    }

    #[test]
    fn cloned_rollout_never_has_updated_at_before_created_at() -> AppResult<()> {
        let codex = temp_codex_dir("cc-session-manager-clone-time-test");
        let source = write_conversation_rollout(&codex, "clone-time-source")?;
        let target = codex
            .join("sessions")
            .join("2026")
            .join("07")
            .join("10")
            .join("rollout-clone-time-target.jsonl");

        write_cloned_rollout(
            &source,
            &target,
            "clone-time-target",
            "custom",
            "clone-time-source",
        )?;
        let brief = read_rollout_brief(&codex, &target)?.expect("cloned rollout brief");

        assert!(brief.created_at_ms > 0);
        assert!(brief.updated_at_ms >= brief.created_at_ms);

        fs::remove_dir_all(&codex).ok();
        Ok(())
    }

    #[test]
    fn cloned_rollout_rewrites_only_the_source_session_meta_identity() -> AppResult<()> {
        let codex = temp_codex_dir("cc-session-manager-clone-repeated-meta-test");
        let source = codex.join("sessions/source.jsonl");
        let target = codex.join("sessions/target.jsonl");
        let ancestor_meta = serde_json::json!({
            "timestamp": "2026-04-24T00:30:00Z",
            "type": "session_meta",
            "payload": {
                "id": "ancestor",
                "session_id": "ancestor",
                "model_provider": "ancestor-provider",
                "cwd": "F:\\project\\ancestor",
                "source": DEFAULT_THREAD_SOURCE
            }
        })
        .to_string();
        let repeated_meta = serde_json::json!({
            "timestamp": "2026-04-24T01:00:00Z",
            "type": "session_meta",
            "payload": {
                "id": "source",
                "session_id": "source",
                "timestamp": "2026-04-24T01:00:00Z",
                "model_provider": DEFAULT_PROVIDER,
                "cwd": "F:\\project\\example",
                "source": DEFAULT_THREAD_SOURCE
            }
        })
        .to_string();
        write_sync_rollout(
            &source,
            "source",
            DEFAULT_PROVIDER,
            &[ancestor_meta, repeated_meta],
        )?;

        write_cloned_rollout(&source, &target, "target", "custom", "source")?;

        let session_meta = read_rollout_lines(&target)?
            .into_iter()
            .filter_map(|line| serde_json::from_str::<Value>(&line).ok())
            .filter(|value| value.get("type").and_then(Value::as_str) == Some("session_meta"))
            .collect::<Vec<_>>();
        assert_eq!(session_meta.len(), 3);
        assert_eq!(session_meta[0]["payload"]["id"], "target");
        assert_eq!(session_meta[0]["payload"]["session_id"], "target");
        assert_eq!(session_meta[0]["payload"]["model_provider"], "custom");
        assert_eq!(session_meta[1]["payload"]["id"], "ancestor");
        assert_eq!(session_meta[1]["payload"]["session_id"], "ancestor");
        assert_eq!(
            session_meta[1]["payload"]["model_provider"],
            "ancestor-provider"
        );
        assert_eq!(session_meta[2]["payload"]["id"], "target");
        assert_eq!(session_meta[2]["payload"]["session_id"], "target");
        assert_eq!(session_meta[2]["payload"]["model_provider"], "custom");
        assert_eq!(
            session_meta[2]["timestamp"],
            Value::String("2026-04-24T01:00:00Z".into())
        );

        fs::remove_dir_all(&codex).ok();
        Ok(())
    }

    #[test]
    fn duplicated_rollout_creates_a_root_meta_and_interrupts_an_unfinished_turn() -> AppResult<()> {
        let codex = temp_codex_dir("cc-session-manager-independent-duplicate-test");
        let source = codex.join("sessions/source.jsonl");
        let target = codex.join("sessions/target.jsonl");
        fs::create_dir_all(source.parent().expect("source parent"))?;
        let dynamic_tools = serde_json::json!([{
            "name": "lookup",
            "description": "keep this dynamic tool description",
            "input_schema": {"type": "object"}
        }]);
        let lines = [
            serde_json::json!({
                "timestamp": "2026-04-24T00:00:00Z",
                "type": "session_meta",
                "payload": {
                    "id": "source",
                    "session_id": "source",
                    "parent_thread_id": "old-parent",
                    "model_provider": DEFAULT_PROVIDER,
                    "cwd": "F:\\project\\example",
                    "source": {"subagent": {"thread_spawn": {"parent_thread_id": "old-parent"}}},
                    "thread_source": "subagent",
                    "agent_nickname": "Worker",
                    "agent_role": "reviewer",
                    "agent_path": "/root/reviewer",
                    "dynamic_tools": dynamic_tools,
                    "history_mode": "legacy"
                }
            }),
            serde_json::json!({
                "timestamp": "2026-04-24T00:00:01Z",
                "type": "session_meta",
                "payload": {
                    "id": "ancestor",
                    "session_id": "ancestor",
                    "model_provider": "ancestor-provider",
                    "cwd": "F:\\project\\ancestor",
                    "source": "vscode"
                }
            }),
            serde_json::json!({
                "timestamp": "2026-04-24T00:00:02Z",
                "type": "session_meta",
                "payload": {
                    "id": "source",
                    "session_id": "source",
                    "model_provider": DEFAULT_PROVIDER,
                    "cwd": "F:\\project\\example",
                    "source": "vscode"
                }
            }),
            serde_json::json!({
                "timestamp": "2026-04-24T00:00:03Z",
                "type": "event_msg",
                "payload": {"type": "task_started", "turn_id": "active-turn"}
            }),
            serde_json::json!({
                "timestamp": "2026-04-24T00:00:04Z",
                "type": "response_item",
                "payload": {"type": "custom_tool_call", "call_id": "call-1", "name": "lookup", "input": "{}"}
            }),
        ];
        fs::write(
            &source,
            format!(
                "{}\n",
                lines
                    .iter()
                    .map(Value::to_string)
                    .collect::<Vec<_>>()
                    .join("\n")
            ),
        )?;

        write_duplicated_rollout(&source, &target, "target", DEFAULT_PROVIDER, "source")?;

        let values = read_rollout_lines(&target)?
            .into_iter()
            .map(|line| serde_json::from_str::<Value>(&line))
            .collect::<Result<Vec<_>, _>>()?;
        let canonical = &values[0];
        assert_eq!(canonical["payload"]["id"], "target");
        assert_eq!(canonical["payload"]["session_id"], "target");
        assert_eq!(canonical["payload"]["forked_from_id"], "source");
        assert_eq!(canonical["payload"]["source"], DEFAULT_THREAD_SOURCE);
        assert_eq!(canonical["payload"]["thread_source"], "user");
        assert_eq!(canonical["payload"]["history_mode"], "legacy");
        assert_eq!(canonical["payload"]["dynamic_tools"], dynamic_tools);
        for removed in [
            "parent_thread_id",
            "agent_nickname",
            "agent_role",
            "agent_path",
        ] {
            assert!(canonical["payload"].get(removed).is_none(), "{removed}");
        }

        let copied_meta = values
            .iter()
            .skip(1)
            .filter(|value| value["type"] == "session_meta")
            .collect::<Vec<_>>();
        assert_eq!(copied_meta.len(), 2);
        assert_eq!(copied_meta[0]["payload"]["id"], "ancestor");
        assert_eq!(
            copied_meta[0]["payload"]["model_provider"],
            "ancestor-provider"
        );
        assert_eq!(copied_meta[1]["payload"]["id"], "source");

        let marker = &values[values.len() - 2];
        assert_eq!(marker["type"], "response_item");
        assert_eq!(marker["payload"]["type"], "message");
        assert_eq!(marker["payload"]["role"], "user");
        assert!(marker["payload"]["content"][0]["text"]
            .as_str()
            .is_some_and(|text| text.contains("<turn_aborted>")));
        let aborted = &values[values.len() - 1];
        assert_eq!(aborted["type"], "event_msg");
        assert_eq!(aborted["payload"]["type"], "turn_aborted");
        assert_eq!(aborted["payload"]["turn_id"], "active-turn");
        assert_eq!(aborted["payload"]["reason"], "interrupted");

        fs::remove_dir_all(codex).ok();
        Ok(())
    }

    #[test]
    fn duplicated_rollout_interrupts_legacy_history_without_lifecycle_events() -> AppResult<()> {
        let codex = temp_codex_dir("cc-session-manager-legacy-duplicate-boundary-test");
        let source = codex.join("sessions/source.jsonl");
        let target = codex.join("sessions/target.jsonl");
        fs::create_dir_all(source.parent().expect("source parent"))?;
        let lines = [
            serde_json::json!({
                "timestamp": "2026-04-24T00:00:00Z",
                "type": "session_meta",
                "payload": {
                    "id": "source",
                    "session_id": "source",
                    "model_provider": DEFAULT_PROVIDER,
                    "cwd": "F:\\project\\example",
                    "source": DEFAULT_THREAD_SOURCE,
                    "history_mode": "legacy"
                }
            }),
            serde_json::json!({
                "timestamp": "2026-04-24T00:00:01Z",
                "type": "response_item",
                "payload": {
                    "type": "message",
                    "role": "user",
                    "content": [{"type": "input_text", "text": "continue"}]
                }
            }),
            serde_json::json!({
                "timestamp": "2026-04-24T00:00:02Z",
                "type": "response_item",
                "payload": {
                    "type": "message",
                    "role": "assistant",
                    "content": [{"type": "output_text", "text": "partial"}]
                }
            }),
        ];
        fs::write(
            &source,
            format!(
                "{}\n",
                lines
                    .iter()
                    .map(Value::to_string)
                    .collect::<Vec<_>>()
                    .join("\n")
            ),
        )?;

        write_duplicated_rollout(&source, &target, "target", DEFAULT_PROVIDER, "source")?;

        let values = read_rollout_lines(&target)?
            .into_iter()
            .map(|line| serde_json::from_str::<Value>(&line))
            .collect::<Result<Vec<_>, _>>()?;
        assert!(values[values.len() - 2]["payload"]["content"][0]["text"]
            .as_str()
            .is_some_and(|text| text.contains("<turn_aborted>")));
        assert_eq!(values[values.len() - 1]["payload"]["type"], "turn_aborted");
        assert!(values[values.len() - 1]["payload"]["turn_id"].is_null());

        fs::remove_dir_all(codex).ok();
        Ok(())
    }

    #[test]
    fn duplicated_rollout_rejects_paginated_history() -> AppResult<()> {
        let codex = temp_codex_dir("cc-session-manager-paginated-duplicate-test");
        let source = codex.join("sessions/source.jsonl");
        let target = codex.join("sessions/target.jsonl");
        fs::create_dir_all(source.parent().expect("source parent"))?;
        fs::write(
            &source,
            format!(
                "{}\n",
                serde_json::json!({
                    "timestamp": "2026-04-24T00:00:00Z",
                    "type": "session_meta",
                    "payload": {
                        "id": "source",
                        "session_id": "source",
                        "model_provider": DEFAULT_PROVIDER,
                        "cwd": "F:\\project\\example",
                        "source": DEFAULT_THREAD_SOURCE,
                        "history_mode": "paginated"
                    }
                })
            ),
        )?;

        let error =
            write_duplicated_rollout(&source, &target, "target", DEFAULT_PROVIDER, "source")
                .expect_err("paginated history must not be copied as a standalone JSONL");

        assert!(error.to_string().contains("paginated"), "{error}");
        assert!(error.to_string().contains("Codex 官方"), "{error}");
        assert!(!target.exists());
        fs::remove_dir_all(codex).ok();
        Ok(())
    }

    #[test]
    fn provider_clone_rejects_paginated_history() -> AppResult<()> {
        let codex = temp_codex_dir("cc-session-manager-paginated-provider-clone-test");
        let source = codex.join("sessions/source.jsonl");
        let target = codex.join("sessions/target.jsonl");
        fs::create_dir_all(source.parent().expect("source parent"))?;
        fs::write(
            &source,
            format!(
                "{}\n",
                serde_json::json!({
                    "timestamp": "2026-04-24T00:00:00Z",
                    "type": "session_meta",
                    "payload": {
                        "id": "source",
                        "session_id": "source",
                        "model_provider": DEFAULT_PROVIDER,
                        "cwd": "F:\\project\\example",
                        "source": DEFAULT_THREAD_SOURCE,
                        "history_mode": "paginated"
                    }
                })
            ),
        )?;

        let error = write_cloned_rollout(&source, &target, "target", "custom", "source")
            .expect_err("paginated provider clone must use the official thread store");

        assert!(error.to_string().contains("paginated"), "{error}");
        assert!(!target.exists());
        fs::remove_dir_all(codex).ok();
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn official_provider_rejects_linux_cwd_in_a_local_windows_home_before_start() -> AppResult<()> {
        let codex = temp_codex_dir("native-local-home-linux-cwd");
        let state = create_full_state(&codex)?;
        state.execute(
            "INSERT INTO threads (id, cwd) VALUES ('wsl-thread', '/home/alice/project')",
            [],
        )?;
        drop(state);
        let before = fs::read(codex.join("state_5.sqlite"))?;
        let mut native = OfficialProviderThreadForker::new(codex.clone());
        let error = native
            .read_provider_thread("wsl-thread")
            .unwrap_err()
            .to_string();
        assert!(error.contains("原 WSL 发行版"), "{error}");
        assert!(native.app_server.is_none());
        assert_eq!(fs::read(codex.join("state_5.sqlite"))?, before);
        fs::remove_dir_all(codex)?;
        Ok(())
    }

    #[test]
    fn provider_migration_uses_latest_owned_settings() -> AppResult<()> {
        let codex = temp_codex_dir("provider-migration-effective-settings");
        let source = prepare_paginated_provider_switch_fixture(&codex, "same-id")?;
        let mut file = fs::OpenOptions::new().append(true).open(&source)?;
        for (owner, provider) in [("same-id", "openai"), ("other-thread", "foreign")] {
            writeln!(
                file,
                "{}",
                serde_json::json!({
                    "type": "event_msg", "payload": {
                        "type": "thread_settings_applied", "thread_id": owner,
                        "thread_settings": {"model_provider_id": provider}
                    }
                })
            )?;
        }
        let brief = read_rollout_brief(&codex, &source)?.unwrap();
        assert_eq!(brief.model_provider.as_deref(), Some("openai"));
        fs::remove_dir_all(codex)?;
        Ok(())
    }

    #[test]
    fn provider_migration_preview_keeps_original_id() -> AppResult<()> {
        let codex = temp_codex_dir("provider-migration-preview");
        let source = prepare_paginated_provider_switch_fixture(&codex, "same-id")?;
        let before = fs::read(&source)?;
        let mut native = FakeProviderThreadForker::new(codex.clone());
        let report = clone_session_for_provider_locked_with_hint(
            codex.to_string_lossy().into_owned(),
            "same-id".into(),
            Some("openai".into()),
            SwitchStrategy::Follow,
            true,
            Some(&source),
            &mut native,
        )?;
        assert!(report.ok);
        assert_eq!(report.new_id.as_deref(), Some("same-id"));
        assert_eq!(native.fork_count, 0);
        assert_eq!(fs::read(source)?, before);
        assert!(!paths::family_store_path(&codex).exists());
        fs::remove_dir_all(codex)?;
        Ok(())
    }

    #[test]
    fn provider_migration_167_compatibility_is_locked_and_persisted() -> AppResult<()> {
        for (outcome, paginated, locked, expected_ok, expected_calls) in [
            ("mismatch_ok", true, false, true, 2),
            ("mismatch_then_fail", true, false, false, 2),
            ("mismatch_future", true, false, true, 2),
            ("mismatch_ok", false, false, false, 1),
            ("mismatch_ok", true, true, false, 1),
        ] {
            let codex = temp_codex_dir("provider-migration-167-compatibility");
            let id = "01a1362e-9b85-7672-ab8f-d17e68b2cc0e";
            let path = if paginated {
                prepare_paginated_provider_switch_fixture(&codex, id)?
            } else {
                prepare_provider_switch_fixture(&codex, id)?
            };
            let state = state_db::open(&codex)?;
            state.execute_batch(
                "ALTER TABLE threads ADD COLUMN history_mode TEXT NOT NULL DEFAULT 'legacy'",
            )?;
            state.execute(
                "UPDATE threads SET history_mode=?1 WHERE id=?2",
                rusqlite::params![if paginated { "paginated" } else { "legacy" }, id],
            )?;
            drop(state);
            let bytes_before = fs::read(&path)?;
            let locks = codex.join("thread-writer-locks");
            fs::create_dir_all(&locks)?;
            let held = if locked {
                let file = fs::OpenOptions::new()
                    .create(true)
                    .truncate(false)
                    .read(true)
                    .write(true)
                    .open(locks.join(format!("{id}.lock")))?;
                file.try_lock()
                    .map_err(|e| AppError::Other(e.to_string()))?;
                Some(file)
            } else {
                None
            };
            let mut native = FakeProviderThreadForker::new(codex.clone());
            native.resume_outcome = outcome;
            let report = clone_session_for_provider_locked_with_hint(
                codex.to_string_lossy().into_owned(),
                id.into(),
                Some("openai".into()),
                SwitchStrategy::Follow,
                false,
                Some(&path),
                &mut native,
            )?;
            assert_eq!(
                report.ok, expected_ok,
                "{outcome}/{paginated}/{locked}: {:?}",
                report.error
            );
            assert_eq!(native.resume_count, expected_calls);
            assert_eq!(native.fork_count, 0);
            let expected_provider = if expected_ok { "openai" } else { "custom" };
            assert_eq!(
                read_thread_states_for_ids(&codex, [id])?[id]
                    .model_provider
                    .as_deref(),
                Some(expected_provider)
            );
            assert_eq!(
                read_rollout_brief(&codex, &path)?
                    .unwrap()
                    .model_provider
                    .as_deref(),
                Some(expected_provider)
            );
            assert!(fs::read(&path)?.starts_with(&bytes_before));
            let backup = PathBuf::from(report.backup_path.unwrap());
            let receipt: Value =
                serde_json::from_slice(&fs::read(backup.join("provider-migration.json"))?)?;
            assert_eq!(
                receipt["status"],
                if expected_ok {
                    "completed"
                } else {
                    "failed_unchanged"
                }
            );
            assert_eq!(
                fs::read(backup.join(path.strip_prefix(&codex).unwrap()))?,
                bytes_before
            );
            drop(held);
            fs::remove_dir_all(codex)?;
        }
        Ok(())
    }

    #[test]
    fn provider_migration_round_trip_preserves_history_and_identity() -> AppResult<()> {
        for (paginated, cli_version, nested_sqlite) in [
            (false, "0.155.0-alpha.16", false),
            (true, "0.162.0-alpha.17.2", false),
            (true, "future-client", false),
            (false, "0.155.0-alpha.16", true),
            (true, "0.162.0-alpha.17.2", true),
        ] {
            let codex = temp_codex_dir("provider-migration-roundtrip");
            let id = "01a1362e-9b85-7672-ab8f-d17e68b2cc0e";
            let source = if paginated {
                prepare_paginated_provider_switch_fixture(&codex, id)?
            } else {
                prepare_provider_switch_fixture(&codex, id)?
            };
            if nested_sqlite {
                fs::create_dir_all(codex.join("sqlite"))?;
                fs::rename(
                    codex.join("state_5.sqlite"),
                    codex.join("sqlite/state_5.sqlite"),
                )?;
            }
            let mut meta: Value =
                serde_json::from_str(fs::read_to_string(&source)?.lines().next().unwrap())?;
            meta["payload"]["cli_version"] = Value::String(cli_version.into());
            fs::write(&source, format!("{meta}\n"))?;
            let mut file = fs::OpenOptions::new().append(true).open(&source)?;
            writeln!(
                file,
                "{}",
                serde_json::json!({"type": "response_item", "payload": {
                    "type": "message", "role": "user", "content": [
                        {"type": "input_text", "text": "KEEP-A"},
                        {"type": "input_image", "image_url": "data:image/png;base64,fixture"},
                        {"type": "input_text", "text": "KEEP-C"}
                    ]
                }})
            )?;
            drop(file);
            let initial = fs::read(&source)?;
            let index_before = fs::read(paths::session_index_path(&codex))?;
            let desktop_before = fs::read(paths::codex_global_state_json_path(&codex))?;
            let mut native = FakeProviderThreadForker::new(codex.clone());
            if !paginated {
                native.resume_outcome = "legacy_creation_provider";
            }
            for provider in ["openai", "custom", "openai"] {
                let report = clone_session_for_provider_locked_with_hint(
                    codex.to_string_lossy().into_owned(),
                    id.into(),
                    Some(provider.into()),
                    SwitchStrategy::Follow,
                    false,
                    Some(&source),
                    &mut native,
                )?;
                assert!(report.ok, "{:?}", report.error);
                assert_eq!(report.new_id.as_deref(), Some(id));
                assert_eq!(
                    read_rollout_brief(&codex, &source)?
                        .unwrap()
                        .model_provider
                        .as_deref(),
                    Some(provider)
                );
                let backup = PathBuf::from(report.backup_path.unwrap());
                assert!(backup.join("manifest.json").is_file());
                assert_eq!(
                    serde_json::from_slice::<Value>(&fs::read(
                        backup.join("provider-migration.json")
                    )?)?["status"],
                    "completed"
                );
                assert!(list_mismatched_session_ids(&codex, provider)?.is_empty());
                assert!(fs::read(&source)?.starts_with(&initial));
            }
            let no_op = clone_session_for_provider_locked_with_hint(
                codex.to_string_lossy().into_owned(),
                id.into(),
                Some("openai".into()),
                SwitchStrategy::Follow,
                false,
                Some(&source),
                &mut native,
            )?;
            assert!(no_op.ok, "{:?}", no_op.error);
            assert!(no_op.backup_path.is_none());
            assert_eq!(native.resume_count, 3);
            assert_eq!(native.fork_count, 0);
            assert_eq!(native.delete_count, 0);
            assert_eq!(family::scan_rollouts(&codex)?, vec![source]);
            assert!(!paths::family_store_path(&codex).exists());
            assert_eq!(fs::read(paths::session_index_path(&codex))?, index_before);
            assert_eq!(
                fs::read(paths::codex_global_state_json_path(&codex))?,
                desktop_before
            );
            assert_eq!(read_thread_state_map(&codex)?.len(), 1);
            fs::remove_dir_all(codex)?;
        }
        Ok(())
    }

    #[test]
    fn provider_migration_does_not_trust_database_only_target() -> AppResult<()> {
        for outcome in ["ok", "before_write", "database_only"] {
            let codex = temp_codex_dir("provider-migration-db-only-target");
            let id = "same-id";
            let source = prepare_paginated_provider_switch_fixture(&codex, id)?;
            state_db::open(&codex)?.execute(
                "UPDATE threads SET model_provider='openai' WHERE id=?1",
                [id],
            )?;
            let mut native = FakeProviderThreadForker::new(codex.clone());
            native.resume_outcome = outcome;
            let report = clone_session_for_provider_locked_with_hint(
                codex.to_string_lossy().into_owned(),
                id.into(),
                Some("openai".into()),
                SwitchStrategy::Follow,
                false,
                Some(&source),
                &mut native,
            )?;
            assert_eq!(
                native.resume_count, 1,
                "{outcome} must not take the no-op shortcut"
            );
            assert_eq!(report.ok, outcome == "ok", "{outcome}: {:?}", report.error);
            assert!(report.backup_path.is_some());
            assert_eq!(
                read_rollout_brief(&codex, &source)?
                    .unwrap()
                    .model_provider
                    .as_deref(),
                Some(if outcome == "ok" { "openai" } else { "custom" })
            );
            fs::remove_dir_all(codex)?;
        }
        Ok(())
    }

    #[test]
    fn provider_migration_rejects_metadata_changes_and_keeps_recovery_pending() -> AppResult<()> {
        for outcome in [
            "change_db_cwd",
            "change_db_sandbox_policy",
            "change_db_approval_mode",
            "change_db_source",
            "change_header_source",
            "change_header_instructions",
            "change_settings_permissions",
        ] {
            let codex = temp_codex_dir("provider-migration-metadata-change");
            let id = "same-id";
            let source = prepare_paginated_provider_switch_fixture(&codex, id)?;
            let mut native = FakeProviderThreadForker::new(codex.clone());
            native.resume_outcome = outcome;
            let report = clone_session_for_provider_locked_with_hint(
                codex.to_string_lossy().into_owned(),
                id.into(),
                Some("openai".into()),
                SwitchStrategy::Follow,
                false,
                Some(&source),
                &mut native,
            )?;
            assert!(!report.ok, "{outcome}");
            let receipt: Value = serde_json::from_slice(&fs::read(
                PathBuf::from(report.backup_path.unwrap()).join("provider-migration.json"),
            )?)?;
            assert_eq!(receipt["status"], "needs_recovery", "{outcome}");
            native.resume_outcome = "ok";
            let retry = clone_session_for_provider_locked_with_hint(
                codex.to_string_lossy().into_owned(),
                id.into(),
                Some("openai".into()),
                SwitchStrategy::Follow,
                false,
                Some(&source),
                &mut native,
            );
            assert!(
                retry.is_err(),
                "{outcome} must not clear unresolved metadata changes"
            );
            assert_eq!(native.resume_count, 1);
            fs::remove_dir_all(codex)?;
        }
        Ok(())
    }

    #[test]
    fn provider_migration_verifies_interrupted_and_failed_native_writes() -> AppResult<()> {
        for (outcome, ok, status) in [
            ("before_write", false, "failed_unchanged"),
            ("lost_reply", true, "completed"),
            ("foreign_settings_permissions", true, "completed"),
            ("wrong_id", false, "needs_recovery"),
            ("database_only", false, "needs_recovery"),
            ("concurrent_history", false, "needs_recovery"),
        ] {
            let codex = temp_codex_dir("provider-migration-failure");
            let id = "01a1362e-9b85-7672-ab8f-d17e68b2cc0e";
            let source = prepare_paginated_provider_switch_fixture(&codex, id)?;
            let before = fs::read(&source)?;
            let mut native = FakeProviderThreadForker::new(codex.clone());
            native.resume_outcome = outcome;
            let report = clone_session_for_provider_locked_with_hint(
                codex.to_string_lossy().into_owned(),
                id.into(),
                Some("openai".into()),
                SwitchStrategy::Follow,
                false,
                Some(&source),
                &mut native,
            )?;
            assert_eq!(report.ok, ok, "{outcome}: {:?}", report.error);
            let backup = PathBuf::from(report.backup_path.unwrap());
            assert_eq!(
                serde_json::from_slice::<Value>(&fs::read(
                    backup.join("provider-migration.json")
                )?)?["status"],
                status
            );
            if outcome == "database_only" {
                // Simulate a crash after compatibility CAS, before Core persisted settings.
                let receipt_path = backup.join("provider-migration.json");
                let mut record: Value = serde_json::from_slice(&fs::read(&receipt_path)?)?;
                record["status"] = Value::String("prepared".into());
                fs::write(&receipt_path, serde_json::to_vec(&record)?)?;
                let receipt_before = fs::read(&receipt_path)?;
                let source_before = fs::read(&source)?;
                native.resume_outcome = "ok";
                let error = clone_session_for_provider_locked_with_hint(
                    codex.to_string_lossy().into_owned(),
                    id.into(),
                    Some("openai".into()),
                    SwitchStrategy::Follow,
                    false,
                    Some(&source),
                    &mut native,
                )
                .expect_err("staged DB target is not a completed migration");
                assert!(error.to_string().contains("needs_recovery"));
                assert_eq!(native.resume_count, 1);
                assert_eq!(fs::read(&source)?, source_before);
                assert_eq!(fs::read(&receipt_path)?, receipt_before);
                assert_eq!(
                    read_thread_state_map(&codex)?[id].model_provider.as_deref(),
                    Some("openai")
                );
            }
            assert_eq!(
                fs::read(backup.join(source.strip_prefix(&codex).unwrap()))?,
                before
            );
            assert!(fs::read(&source)?.starts_with(&before));
            assert_eq!(native.fork_count, 0);
            assert_eq!(native.delete_count, 0);
            fs::remove_dir_all(codex)?;
        }
        Ok(())
    }

    #[test]
    fn provider_migration_backup_failure_and_external_append_prevent_writes() -> AppResult<()> {
        for append in [false, true] {
            let codex = temp_codex_dir("provider-migration-preflight");
            let id = "01a1362e-9b85-7672-ab8f-d17e68b2cc0e";
            let source = prepare_paginated_provider_switch_fixture(&codex, id)?;
            if append {
                let path = source.clone();
                crate::codex_activity::during_observation(move || {
                    let mut file = fs::OpenOptions::new().append(true).open(path).unwrap();
                    writeln!(file, "{{\"type\":\"event_msg\",\"payload\":{{\"type\":\"user_message\",\"message\":\"new\"}}}}").unwrap();
                });
            } else {
                fs::write(codex.join("backups"), b"blocked")?;
            }
            let mut native = FakeProviderThreadForker::new(codex.clone());
            assert!(clone_session_for_provider_locked_with_hint(
                codex.to_string_lossy().into_owned(),
                id.into(),
                Some("openai".into()),
                SwitchStrategy::Follow,
                false,
                Some(&source),
                &mut native,
            )
            .is_err());
            assert_eq!(native.resume_count, 0);
            assert_eq!(
                read_thread_state_map(&codex)?[id].model_provider.as_deref(),
                Some("custom")
            );
            fs::remove_dir_all(codex)?;
        }
        Ok(())
    }

    #[test]
    fn provider_migration_repairs_selected_missing_index_without_repeating_prompt() -> AppResult<()>
    {
        let codex = temp_codex_dir("provider-migration-index");
        let id = "01a1362e-9b85-7672-ab8f-d17e68b2cc0e";
        let source = prepare_paginated_provider_switch_fixture(&codex, id)?;
        fs::remove_file(paths::session_index_path(&codex))?;
        let mut native = FakeProviderThreadForker::new(codex.clone());
        let report = clone_session_for_provider_locked_with_hint(
            codex.to_string_lossy().into_owned(),
            id.into(),
            Some("openai".into()),
            SwitchStrategy::Follow,
            false,
            Some(&source),
            &mut native,
        )?;
        assert!(report.ok, "{:?}", report.error);
        assert!(list_mismatched_session_ids(&codex, "openai")?.is_empty());
        assert!(read_session_index_ids(&codex)?.contains(id));
        fs::remove_dir_all(codex)?;
        Ok(())
    }

    #[test]
    fn provider_migration_reconciles_process_interruption_without_losing_later_turns(
    ) -> AppResult<()> {
        for damage in [false, true] {
            let codex = temp_codex_dir("provider-migration-interruption");
            let id = "01a1362e-9b85-7672-ab8f-d17e68b2cc0e";
            let source = prepare_paginated_provider_switch_fixture(&codex, id)?;
            let mut file = fs::OpenOptions::new().append(true).open(&source)?;
            writeln!(
                file,
                "{}",
                serde_json::json!({"type": "event_msg", "payload": {"type":"user_message", "message":"original-body"}})
            )?;
            drop(file);
            let mut native = FakeProviderThreadForker::new(codex.clone());
            let report = clone_session_for_provider_locked_with_hint(
                codex.to_string_lossy().into_owned(),
                id.into(),
                Some("openai".into()),
                SwitchStrategy::Follow,
                false,
                Some(&source),
                &mut native,
            )?;
            assert!(report.ok);
            let receipt =
                PathBuf::from(report.backup_path.unwrap()).join("provider-migration.json");
            let mut value: Value = serde_json::from_slice(&fs::read(&receipt)?)?;
            value["status"] = Value::String("prepared".into());
            fs::write(&receipt, serde_json::to_vec(&value)?)?;
            if damage {
                fs::write(
                    &source,
                    fs::read_to_string(&source)?.replace("original-body", "damaged-body"),
                )?;
            } else {
                let mut file = fs::OpenOptions::new().append(true).open(&source)?;
                writeln!(
                    file,
                    "{}",
                    serde_json::json!({"type":"event_msg", "payload":{"type":"user_message", "message":"later-turn"}})
                )?;
            }
            let before_retry = fs::read(&source)?;
            let retried = clone_session_for_provider_locked_with_hint(
                codex.to_string_lossy().into_owned(),
                id.into(),
                Some("openai".into()),
                SwitchStrategy::Follow,
                false,
                Some(&source),
                &mut native,
            );
            if damage {
                assert!(retried.unwrap_err().to_string().contains("needs_recovery"));
            } else {
                assert!(retried?.ok);
                assert_eq!(
                    serde_json::from_slice::<Value>(&fs::read(&receipt)?)?["status"],
                    "completed"
                );
            }
            assert_eq!(native.resume_count, 1);
            assert_eq!(fs::read(&source)?, before_retry);
            fs::remove_dir_all(codex)?;
        }
        Ok(())
    }

    #[test]
    fn provider_migration_keeps_existing_branches_and_uses_original_id() -> AppResult<()> {
        let codex = temp_codex_dir("provider-migration-existing-branches");
        let id = "019ff1a2-b3c4-7d5e-8f60-112233445500";
        let other_id = "019ff1a2-b3c4-7d5e-8f60-112233445566";
        let (source, _, other) = prepare_paginated_target_family(&codex, id, other_id)?;
        let other_before = fs::read(&other)?;
        let mut native = FakeProviderThreadForker::new(codex.clone());
        let report = clone_session_for_provider_locked_with_hint(
            codex.to_string_lossy().into_owned(),
            id.into(),
            Some("openai".into()),
            SwitchStrategy::Follow,
            false,
            Some(&source),
            &mut native,
        )?;
        assert!(report.ok, "{:?}", report.error);
        assert_eq!(report.new_id.as_deref(), Some(id));
        let store = family::load(&codex)?;
        assert_eq!(store.families[id].chain.len(), 2);
        assert_eq!(store.families[id].active_id, id);
        assert_eq!(fs::read(other)?, other_before);
        assert!(list_mismatched_session_ids(&codex, "openai")?.is_empty());
        assert_eq!(native.fork_count, 0);
        fs::remove_dir_all(codex)?;
        Ok(())
    }

    #[test]
    fn paginated_in_place_sync_reports_supported_strategy_before_writes() -> AppResult<()> {
        for (dry_run, strategy) in [
            (true, SwitchStrategy::Continuous),
            (false, SwitchStrategy::Continuous),
        ] {
            let codex = temp_codex_dir("cc-session-manager-paginated-continuous-preflight");
            let source_id = "paginated-continuous-source";
            let source = prepare_paginated_provider_switch_fixture(&codex, source_id)?;
            let source_before = fs::read(&source)?;
            let index_path = paths::session_index_path(&codex);
            let index_before = fs::read(&index_path)?;
            let global_path = paths::codex_global_state_json_path(&codex);
            let global_before = fs::read(&global_path)?;
            let _desktop = crate::codex_projects::DesktopTestProbeGuard::running();
            let mut forker = FakeProviderThreadForker::new(codex.clone());

            let error = clone_session_for_provider_locked_with_hint(
                codex.to_string_lossy().into_owned(),
                source_id.to_string(),
                Some(DEFAULT_PROVIDER.to_string()),
                strategy,
                dry_run,
                Some(&source),
                &mut forker,
            )
            .expect_err("unsupported paginated strategy must also fail during preview");

            assert!(error.to_string().contains("散点模式"), "{error}");
            assert_eq!(forker.fork_count, 0);
            assert_eq!(fs::read(&source)?, source_before);
            assert_eq!(fs::read(&index_path)?, index_before);
            assert_eq!(fs::read(&global_path)?, global_before);
            assert_eq!(family::scan_rollouts(&codex)?.len(), 1);
            assert_eq!(read_thread_state_map(&codex)?.len(), 1);
            assert!(!paths::family_store_path(&codex).exists());
            fs::remove_dir_all(codex).ok();
        }
        Ok(())
    }

    #[test]
    fn provider_scatter_sync_supports_paginated_history() -> AppResult<()> {
        let codex = temp_codex_dir("cc-session-manager-paginated-provider-sync-test");
        let source_id = "paginated-provider-source";
        let source = prepare_paginated_provider_switch_fixture(&codex, source_id)?;
        let global_path = paths::codex_global_state_json_path(&codex);
        let global_before = fs::read(&global_path)?;
        let _desktop = crate::codex_projects::DesktopTestProbeGuard::running();

        let mut provider_forker = FakeProviderThreadForker::new(codex.clone());
        let report = clone_session_for_provider_locked_with_hint(
            codex.to_string_lossy().into_owned(),
            source_id.to_string(),
            Some(DEFAULT_PROVIDER.to_string()),
            SwitchStrategy::Scatter,
            false,
            Some(&source),
            &mut provider_forker,
        )?;

        assert!(report.ok, "{:?}", report.error);
        assert!(report.desktop_restart_required);
        assert_eq!(provider_forker.fork_count, 1);
        assert_eq!(provider_forker.delete_count, 0);
        assert_eq!(fs::read(&global_path)?, global_before);
        let new_id = report.new_id.expect("paginated provider target id");
        let new_path = PathBuf::from(
            report
                .new_rollout_path
                .expect("paginated provider target path"),
        );
        let new_meta: Value = serde_json::from_str(
            fs::read_to_string(new_path)?
                .lines()
                .next()
                .expect("forked session meta"),
        )?;
        assert_eq!(new_meta["payload"]["id"], new_id);
        assert_eq!(new_meta["payload"]["model_provider"], DEFAULT_PROVIDER);
        assert_eq!(new_meta["payload"]["history_mode"], "paginated");

        fs::remove_dir_all(codex).ok();
        Ok(())
    }

    #[test]
    fn duplicate_session_supports_paginated_history_via_official_fork() -> AppResult<()> {
        let codex = temp_codex_dir("cc-session-manager-paginated-duplicate-official-test");
        let source_id = "paginated-duplicate-source";
        let source = prepare_paginated_provider_switch_fixture(&codex, source_id)?;
        let source_lines = fs::read_to_string(&source)?.lines().count() as u64;
        let global_path = paths::codex_global_state_json_path(&codex);
        let global_before = fs::read(&global_path)?;
        let _desktop = crate::codex_projects::DesktopTestProbeGuard::running();
        let mut provider_forker = FakeProviderThreadForker::new(codex.clone());

        let report = duplicate_session_locked_with_forker(
            codex.to_string_lossy().into_owned(),
            source_id.to_string(),
            source.to_string_lossy().into_owned(),
            &mut provider_forker,
        )?;

        assert!(report.desktop_restart_required);
        assert_eq!(report.total_lines, source_lines);
        assert_eq!(provider_forker.fork_count, 1);
        assert_eq!(provider_forker.delete_count, 0);
        assert_eq!(fs::read(&global_path)?, global_before);
        assert!(!report.new_rollout_path.starts_with(r"\\?\"));
        let new_meta: Value = serde_json::from_str(
            fs::read_to_string(&report.new_rollout_path)?
                .lines()
                .next()
                .expect("forked session meta"),
        )?;
        assert_eq!(new_meta["payload"]["id"], report.new_id);
        assert_eq!(new_meta["payload"]["history_mode"], "paginated");
        assert!(read_session_index_ids(&codex)?.contains(&report.new_id));
        let states = read_thread_state_map(&codex)?;
        assert!(states.contains_key(&report.new_id));

        fs::remove_dir_all(codex).ok();
        Ok(())
    }

    #[test]
    fn paginated_duplicate_deletes_official_fork_after_manager_failure() -> AppResult<()> {
        let codex = temp_codex_dir("cc-session-manager-paginated-duplicate-compensation-test");
        let source_id = "paginated-duplicate-compensation-source";
        let source = prepare_paginated_provider_switch_fixture(&codex, source_id)?;
        let index_path = paths::session_index_path(&codex);
        let index_before = fs::read(&index_path)?;
        let _desktop = crate::codex_projects::DesktopTestProbeGuard::running();
        let _fault = RepairTestFaultGuard::error("paginated_duplicate_after_index");
        let mut provider_forker = FakeProviderThreadForker::new(codex.clone());

        let error = duplicate_session_locked_with_forker(
            codex.to_string_lossy().into_owned(),
            source_id.to_string(),
            source.to_string_lossy().into_owned(),
            &mut provider_forker,
        )
        .expect_err("manager failure must delete the official paginated fork");

        assert!(error.to_string().contains("测试故障注入"), "{error}");
        assert_eq!(provider_forker.fork_count, 1);
        assert_eq!(provider_forker.delete_count, 1);
        assert_eq!(fs::read(&index_path)?, index_before);
        assert_eq!(family::scan_rollouts(&codex)?.len(), 1);
        let states = read_thread_state_map(&codex)?;
        assert_eq!(states.len(), 1);

        fs::remove_dir_all(codex).ok();
        Ok(())
    }

    #[test]
    fn paginated_provider_sync_deletes_official_fork_after_manager_failure() -> AppResult<()> {
        let codex = temp_codex_dir("cc-session-manager-paginated-provider-compensation-test");
        let source_id = "paginated-provider-compensation-source";
        let source = prepare_paginated_provider_switch_fixture(&codex, source_id)?;
        let index_path = paths::session_index_path(&codex);
        let global_path = paths::codex_global_state_json_path(&codex);
        let index_before = fs::read(&index_path)?;
        let global_before = fs::read(&global_path)?;
        let _desktop = crate::codex_projects::DesktopTestProbeGuard::running();
        let _fault = RepairTestFaultGuard::error("paginated_clone_after_family_save");
        let mut provider_forker = FakeProviderThreadForker::new(codex.clone());

        let error = clone_session_for_provider_locked_with_hint(
            codex.to_string_lossy().into_owned(),
            source_id.to_string(),
            Some(DEFAULT_PROVIDER.to_string()),
            SwitchStrategy::Scatter,
            false,
            Some(&source),
            &mut provider_forker,
        )
        .expect_err("manager failure must delete the official paginated fork");

        assert!(error.to_string().contains("测试故障注入"), "{error}");
        assert_eq!(provider_forker.fork_count, 1);
        assert_eq!(provider_forker.delete_count, 1);
        assert_eq!(fs::read(&index_path)?, index_before);
        assert_eq!(fs::read(&global_path)?, global_before);
        assert!(!paths::family_store_path(&codex).exists());
        let states = read_thread_state_map(&codex)?;
        assert_eq!(states.len(), 1);
        assert!(states.contains_key(source_id));
        let rollouts = family::scan_rollouts(&codex)?;
        assert_eq!(rollouts.len(), 1);
        assert_eq!(
            read_rollout_identity(&rollouts[0])?
                .expect("source identity")
                .id,
            source_id
        );

        fs::remove_dir_all(codex).ok();
        Ok(())
    }

    #[test]
    fn cloned_rollout_requires_session_meta_and_leaves_no_destination() -> AppResult<()> {
        let codex = temp_codex_dir("cc-session-manager-clone-invalid-source-test");
        let source = codex.join("sessions/source.jsonl");
        let target = codex.join("sessions/target.jsonl");
        fs::create_dir_all(source.parent().expect("source parent"))?;
        fs::write(
            &source,
            "{\"type\":\"response_item\",\"payload\":{\"role\":\"user\"}}\n",
        )?;

        let error = write_cloned_rollout(&source, &target, "target", "custom", "source")
            .expect_err("a clone without session_meta must be rejected");

        assert!(error.to_string().contains("session_meta"));
        assert!(!target.exists());
        fs::remove_dir_all(codex).ok();
        Ok(())
    }

    #[test]
    fn provider_switch_strategies_compensate_after_family_save_failure() -> AppResult<()> {
        let cases = [
            (
                SwitchStrategy::Scatter,
                "clone_after_family_save",
                "scatter",
            ),
            (
                SwitchStrategy::Continuous,
                "clone_after_family_save",
                "continuous",
            ),
        ];

        for (strategy, fault_stage, label) in cases {
            let codex = temp_codex_dir(&format!(
                "cc-session-manager-provider-compensation-{label}-test"
            ));
            let session_id = format!("provider-compensation-{label}");
            let source = prepare_provider_switch_fixture(&codex, &session_id)?;
            let source_before = fs::read(&source)?;
            let index_before = fs::read(paths::session_index_path(&codex))?;
            let global_before = fs::read(paths::codex_global_state_json_path(&codex))?;
            assert!(!paths::family_store_path(&codex).exists());

            let _fault = RepairTestFaultGuard::error(fault_stage);
            let error = clone_session_for_provider_locked(
                codex.to_string_lossy().into_owned(),
                session_id.clone(),
                Some(DEFAULT_PROVIDER.to_string()),
                strategy,
                false,
            )
            .expect_err("fault after family save must abort provider switch");
            assert!(
                error.to_string().contains("测试故障注入"),
                "{label}: {error}"
            );

            assert_eq!(fs::read(&source)?, source_before, "{label}");
            assert_eq!(
                fs::read(paths::session_index_path(&codex))?,
                index_before,
                "{label}"
            );
            assert!(
                !paths::family_store_path(&codex).exists(),
                "{label}: family store must return to its originally absent state"
            );
            assert_eq!(family::scan_rollouts(&codex)?.len(), 1, "{label}");
            let state = state_db::open_ro(&codex)?;
            let (count, provider, archived): (i64, String, i64) = state.query_row(
                "SELECT COUNT(*), MIN(model_provider), MIN(CAST(archived AS INTEGER)) FROM threads",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )?;
            assert_eq!(count, 1, "{label}");
            assert_eq!(provider, "custom", "{label}");
            assert_eq!(archived, 0, "{label}");
            assert_eq!(
                fs::read(paths::codex_global_state_json_path(&codex))?,
                global_before,
                "{label}"
            );

            fs::remove_dir_all(&codex).ok();
        }
        Ok(())
    }

    #[test]
    fn provider_visibility_repair_compensates_all_state_after_project_sync() -> AppResult<()> {
        let codex = temp_codex_dir("cc-session-manager-provider-visibility-compensation-test");
        let session_id = "provider-visibility-compensation";
        let source = prepare_provider_switch_fixture(&codex, session_id)?;
        {
            let state = state_db::open(&codex)?;
            state.execute(
                "UPDATE threads SET rollout_path = 'stale', model_provider = 'stale', \
                 source = 'subagent', archived = 1 WHERE id = ?",
                [session_id],
            )?;
        }
        let source_before = fs::read(&source)?;
        let index_before = fs::read(paths::session_index_path(&codex))?;
        let global_before = fs::read(paths::codex_global_state_json_path(&codex))?;
        let thread_before = read_thread_state_map(&codex)?
            .remove(session_id)
            .expect("fixture thread state");
        assert!(!paths::family_store_path(&codex).exists());

        let _fault = RepairTestFaultGuard::error("provider_visibility_after_family_save");
        let error = clone_session_for_provider_locked(
            codex.to_string_lossy().into_owned(),
            session_id.to_string(),
            Some("custom".to_string()),
            SwitchStrategy::Continuous,
            false,
        )
        .expect_err("fault after project and family sync must roll back visibility repair");

        assert!(error.to_string().contains("测试故障注入"), "{error}");
        assert_eq!(fs::read(&source)?, source_before);
        assert_eq!(fs::read(paths::session_index_path(&codex))?, index_before);
        assert_eq!(
            fs::read(paths::codex_global_state_json_path(&codex))?,
            global_before
        );
        assert!(!paths::family_store_path(&codex).exists());
        let thread_after = read_thread_state_map(&codex)?
            .remove(session_id)
            .expect("restored fixture thread state");
        assert_eq!(thread_after.rollout_path, thread_before.rollout_path);
        assert_eq!(thread_after.model_provider, thread_before.model_provider);
        assert_eq!(thread_after.source, thread_before.source);
        assert_eq!(thread_after.archived, thread_before.archived);

        fs::remove_dir_all(codex).ok();
        Ok(())
    }

    #[test]
    fn provider_visibility_repair_preserves_paginated_thread_rollout_path() -> AppResult<()> {
        let codex = temp_codex_dir("cc-session-manager-paginated-visibility-test");
        let session_id = "paginated-visibility";
        // paginated 会话的 rollout 是 history_base 链上的存根；threads 表由 Codex App
        // 维护并指向带完整历史的延续文件。构造 threads 表指向延续文件、磁盘扫描
        // 只能看到存根的 state_drift 场景。
        let source = prepare_paginated_provider_switch_fixture(&codex, session_id)?;
        let continuation_rel =
            format!("sessions/2026/04/24/rollout-{session_id}_continuation.jsonl");
        let continuation_path = codex.join(&continuation_rel);
        write_sync_rollout(&continuation_path, session_id, DEFAULT_PROVIDER, &[])?;
        {
            let state = state_db::open(&codex)?;
            state.execute(
                "UPDATE threads SET rollout_path = ? WHERE id = ?",
                rusqlite::params![continuation_rel, session_id],
            )?;
        }
        let index_before = fs::read(paths::session_index_path(&codex))?;
        let source_before = fs::read(&source)?;
        let continuation_before = fs::read(&continuation_path)?;
        let mut forker = FakeProviderThreadForker::new(codex.clone());

        for dry_run in [true, false] {
            let report = clone_session_for_provider_locked_with_hint(
                codex.to_string_lossy().into_owned(),
                session_id.to_string(),
                Some("custom".to_string()),
                SwitchStrategy::Continuous,
                dry_run,
                Some(&source),
                &mut forker,
            )?;

            assert!(report.ok);
            assert!(report
                .skipped_reason
                .is_some_and(|reason| reason.contains("paginated")));
            assert_eq!(forker.fork_count, 0);
            assert_eq!(forker.delete_count, 0);
            let thread_after = read_thread_state_map(&codex)?
                .remove(session_id)
                .expect("paginated fixture thread state");
            assert_eq!(
                thread_after.rollout_path.as_deref(),
                Some(continuation_rel.as_str()),
                "visibility repair must not rewrite paginated rollout_path back to the stub"
            );
        }

        assert_eq!(fs::read(&source)?, source_before);
        assert_eq!(fs::read(&continuation_path)?, continuation_before);
        assert_eq!(fs::read(paths::session_index_path(&codex))?, index_before);
        fs::remove_dir_all(codex).ok();
        Ok(())
    }

    #[test]
    fn provider_sync_while_desktop_running_updates_core_without_global_state() -> AppResult<()> {
        let codex = temp_codex_dir("cc-session-manager-provider-running-desktop-test");
        let source_id = "provider-running-desktop";
        prepare_provider_switch_fixture(&codex, source_id)?;
        let global_path = paths::codex_global_state_json_path(&codex);
        let global_before = fs::read(&global_path)?;
        let _desktop = crate::codex_projects::DesktopTestProbeGuard::running();

        let report = clone_session_for_provider_locked(
            codex.to_string_lossy().into_owned(),
            source_id.to_string(),
            Some(DEFAULT_PROVIDER.to_string()),
            SwitchStrategy::Scatter,
            false,
        )?;

        assert!(report.ok, "{:?}", report.error);
        let new_id = report.new_id.expect("provider sync target id");
        let states = read_thread_state_map(&codex)?;
        assert_eq!(
            states
                .get(&new_id)
                .and_then(|state| state.model_provider.as_deref()),
            Some(DEFAULT_PROVIDER)
        );
        assert_eq!(fs::read(&global_path)?, global_before);

        fs::remove_dir_all(codex).ok();
        Ok(())
    }

    #[test]
    fn provider_source_mutating_strategies_work_while_desktop_runs() -> AppResult<()> {
        for (strategy, label) in [(SwitchStrategy::Continuous, "continuous")] {
            let codex = temp_codex_dir(&format!(
                "cc-session-manager-provider-running-{label}-guard-test"
            ));
            let source_id = format!("provider-running-{label}-guard");
            let _source = prepare_provider_switch_fixture(&codex, &source_id)?;
            let global_path = paths::codex_global_state_json_path(&codex);
            let global_before = fs::read(&global_path)?;
            let _desktop = crate::codex_projects::DesktopTestProbeGuard::running();

            let report = clone_session_for_provider_locked(
                codex.to_string_lossy().into_owned(),
                source_id,
                Some(DEFAULT_PROVIDER.to_string()),
                strategy,
                false,
            )?;

            assert!(report.ok && report.desktop_restart_required);
            let target = paths::host_path_from_codex_record(
                &codex,
                report.new_rollout_path.as_deref().unwrap(),
            );
            let brief = read_rollout_brief(&codex, &target)?.unwrap();
            assert_eq!(brief.model_provider.as_deref(), Some(DEFAULT_PROVIDER));
            let state = state_db::open_ro(&codex)?;
            let provider: String = state.query_row(
                "SELECT model_provider FROM threads WHERE id=?1",
                [report.new_id.as_deref().unwrap()],
                |r| r.get(0),
            )?;
            assert_eq!(provider, DEFAULT_PROVIDER);
            drop(state);
            assert_eq!(fs::read(&global_path)?, global_before, "{label}");
            fs::remove_dir_all(codex).ok();
        }
        Ok(())
    }

    #[test]
    fn provider_switch_strategies_commit_consistent_state_and_rollback() -> AppResult<()> {
        for (strategy, label) in [
            (SwitchStrategy::Scatter, "scatter"),
            (SwitchStrategy::Continuous, "continuous"),
        ] {
            let codex = temp_codex_dir(&format!("cc-session-manager-provider-commit-{label}-test"));
            let source_id = format!("provider-commit-{label}");
            let source = prepare_provider_switch_fixture(&codex, &source_id)?;

            let report = clone_session_for_provider_locked(
                codex.to_string_lossy().into_owned(),
                source_id.clone(),
                Some(DEFAULT_PROVIDER.to_string()),
                strategy,
                false,
            )?;
            assert!(report.ok, "{label}: {:?}", report.error);
            let active_id = report
                .new_id
                .clone()
                .expect("successful provider target id");
            assert_thread_project_cwd(&codex, &active_id, r"F:\project\example")?;
            let store = family::load(&codex)?;
            let family_id = store.index.get(&source_id).expect("source family id");
            let family = store.families.get(family_id).expect("source family");
            assert_eq!(family.active_id, active_id, "{label}");
            let index_ids = read_session_index_ids(&codex)?;

            match label {
                "follow" => {
                    assert_eq!(active_id, source_id);
                    assert_eq!(family.chain.len(), 1);
                    assert_eq!(
                        read_rollout_brief(&codex, &source)?.and_then(|brief| brief.model_provider),
                        Some(DEFAULT_PROVIDER.to_string())
                    );
                    assert_eq!(read_thread_location(&codex, &source_id)?.1, 0);
                    assert!(index_ids.contains(&source_id));
                }
                "scatter" => {
                    assert_ne!(active_id, source_id);
                    assert_eq!(family.chain.len(), 2);
                    assert!(source.is_file());
                    assert!(PathBuf::from(report.new_rollout_path.as_deref().unwrap()).is_file());
                    assert_eq!(read_thread_location(&codex, &source_id)?.1, 0);
                    assert_eq!(read_thread_location(&codex, &active_id)?.1, 0);
                    assert!(index_ids.contains(&source_id));
                    assert!(index_ids.contains(&active_id));
                    let scatter_archived_branch = family
                        .chain
                        .iter()
                        .find(|branch| branch.id == source_id)
                        .expect("scatter archived source branch");
                    assert_eq!(
                        scatter_archived_branch.archive_origin,
                        Some(ArchiveOrigin::ProviderSync)
                    );
                }
                "continuous" => {
                    assert_ne!(active_id, source_id);
                    assert_eq!(family.chain.len(), 2);
                    let archived_source = paths::archived_sessions_dir(&codex)
                        .join(source.file_name().expect("source filename"));
                    assert!(!source.exists());
                    assert!(archived_source.is_file());
                    assert!(PathBuf::from(report.new_rollout_path.as_deref().unwrap()).is_file());
                    assert_eq!(read_thread_location(&codex, &source_id)?.1, 1);
                    assert_eq!(read_thread_location(&codex, &active_id)?.1, 0);
                    assert!(!index_ids.contains(&source_id));
                    assert!(index_ids.contains(&active_id));
                    let archived_branch = family
                        .chain
                        .iter()
                        .find(|branch| branch.id == source_id)
                        .expect("continuous archived source branch");
                    assert_eq!(
                        archived_branch.archive_origin,
                        Some(ArchiveOrigin::ProviderSync)
                    );
                    // 归档来源账本：Continuous 切换归档的旧分支应记录 ProviderSync
                    let ledger_after_clone = crate::archive_ledger::load(&codex)?;
                    let ledger_entry = ledger_after_clone
                        .entries
                        .get(&source_id)
                        .expect("continuous archived source should be in ledger");
                    assert_eq!(ledger_entry.origin, ArchiveOrigin::ProviderSync);
                    assert!(
                        ledger_entry
                            .source_path
                            .as_deref()
                            .unwrap_or_default()
                            .contains("archived_sessions"),
                        "ledger 应指向归档后的路径"
                    );

                    rollback_family_active_locked(
                        codex.to_string_lossy().into_owned(),
                        family_id.clone(),
                        source_id.clone(),
                    )?;
                    let restored_store = family::load(&codex)?;
                    let restored_family = restored_store
                        .families
                        .get(family_id)
                        .expect("restored family");
                    assert_eq!(restored_family.active_id, source_id);
                    assert_eq!(
                        restored_family
                            .chain
                            .iter()
                            .find(|branch| branch.id == source_id)
                            .and_then(|branch| branch.archive_origin.as_ref()),
                        None
                    );
                    assert!(source.is_file());
                    let archived_new = paths::archived_sessions_dir(&codex).join(
                        PathBuf::from(report.new_rollout_path.as_deref().unwrap())
                            .file_name()
                            .expect("new rollout filename"),
                    );
                    assert!(archived_new.is_file());
                    assert_eq!(read_thread_location(&codex, &source_id)?.1, 0);
                    assert_eq!(read_thread_location(&codex, &active_id)?.1, 1);
                    let restored_index = read_session_index_ids(&codex)?;
                    assert!(restored_index.contains(&source_id));
                    assert!(!restored_index.contains(&active_id));
                    // 归档来源账本：rollback 后源分支恢复活跃（记录移除），
                    // 被归档的旧 active 分支记录 Manual
                    let ledger_after_rollback = crate::archive_ledger::load(&codex)?;
                    assert!(
                        !ledger_after_rollback.entries.contains_key(&source_id),
                        "恢复活跃的分支不应留在账本中"
                    );
                    let rollback_entry = ledger_after_rollback
                        .entries
                        .get(&active_id)
                        .expect("rollback 归档的旧 active 应记录 Manual");
                    assert_eq!(rollback_entry.origin, ArchiveOrigin::Manual);
                    assert_thread_project_cwd(&codex, &source_id, r"F:\project\example")?;
                }
                _ => unreachable!(),
            }

            fs::remove_dir_all(&codex).ok();
        }
        Ok(())
    }

    #[test]
    fn continuous_switch_rechecks_source_snapshot_before_archive() -> AppResult<()> {
        let codex = temp_codex_dir("cc-session-manager-provider-source-race-test");
        let session_id = "provider-source-race";
        let source = prepare_provider_switch_fixture(&codex, session_id)?;
        let index_before = fs::read(paths::session_index_path(&codex))?;

        let _fault = RepairTestFaultGuard::append("clone_after_new_rollout", source.clone());
        let error = clone_session_for_provider_locked(
            codex.to_string_lossy().into_owned(),
            session_id.to_string(),
            Some(DEFAULT_PROVIDER.to_string()),
            SwitchStrategy::Continuous,
            false,
        )
        .expect_err("a changed source snapshot must abort before archive");

        assert!(error.to_string().contains("发生变化"), "{error}");
        assert!(source.is_file());
        assert!(fs::read_to_string(&source)?.contains("test_append"));
        assert_eq!(family::scan_rollouts(&codex)?.len(), 1);
        assert_eq!(fs::read(paths::session_index_path(&codex))?, index_before);
        assert!(!paths::family_store_path(&codex).exists());
        let state = state_db::open_ro(&codex)?;
        let count: i64 = state.query_row("SELECT COUNT(*) FROM threads", [], |row| row.get(0))?;
        assert_eq!(count, 1);

        fs::remove_dir_all(&codex).ok();
        Ok(())
    }

    fn write_paginated_branch(
        path: &Path,
        id: &str,
        base: Option<(&Path, &str)>,
        body: &[Value],
    ) -> AppResult<()> {
        let mut meta = serde_json::json!({
            "type": "session_meta",
            "payload": {"id": id, "model_provider": "openai", "history_mode": "paginated"}
        });
        if let Some((base_path, base_id)) = base {
            let base_lines = read_rollout_lines(base_path)?;
            let base_meta: Value = serde_json::from_str(&base_lines[0])?;
            let start = base_meta["payload"]["history_base"]["end_ordinal_exclusive"]
                .as_u64()
                .unwrap_or(0);
            meta["payload"]["history_base"] = serde_json::json!({
                "thread_id": base_id,
                "end_ordinal_exclusive": start + base_lines.len() as u64,
                "end_byte_offset": fs::metadata(base_path)?.len()
            });
        }
        fs::create_dir_all(path.parent().unwrap())?;
        let mut lines = vec![meta.to_string()];
        lines.extend(body.iter().map(Value::to_string));
        fs::write(path, format!("{}\n", lines.join("\n")))?;
        Ok(())
    }

    fn branch_message(id: &str) -> Value {
        serde_json::json!({"type":"event_msg","payload":{
            "type":"item_completed","thread_id":"parent","turn_id":id,
            "item":{"type":"UserMessage","id":id,"content":[{"type":"text","text":id}]}
        }})
    }

    #[test]
    fn paginated_branch_comparison_reads_inherited_content_and_detects_real_forks() -> AppResult<()>
    {
        let codex = temp_codex_dir("paginated-branch-comparison");
        let source_rel = "sessions/2026/10/14/rollout-parent.jsonl";
        let child_rel = "sessions/2026/10/14/rollout-child.jsonl";
        let source = codex.join(source_rel);
        let child = codex.join(child_rel);
        write_paginated_branch(&source, "parent", None, &[branch_message("shared")])?;
        let settings = serde_json::json!({"type":"event_msg","payload":{
            "type":"thread_settings_applied","thread_id":"child",
            "thread_settings":{"model_provider_id":"openai","model":"different-model"}
        }});
        write_paginated_branch(&child, "child", Some((&source, "parent")), &[settings])?;
        save_two_branch_family(
            &codex, "parent", "custom", source_rel, "child", "openai", child_rel,
        )?;
        let source_before = fs::read(&source)?;
        let child_before = fs::read(&child)?;
        let states =
            get_family_branch_sync_states_locked(codex.to_string_lossy().into(), "parent".into())?;
        assert_eq!(
            states[1].relation, "same",
            "native fork settings do not fork conversation history"
        );
        assert_eq!(serde_json::to_value(&states[0])?["provider"], "openai");
        assert_eq!(fs::read(&source)?, source_before);
        assert_eq!(fs::read(&child)?, child_before);

        writeln!(
            fs::OpenOptions::new().append(true).open(&source)?,
            "{}",
            branch_message("parent-next")
        )?;
        let states =
            get_family_branch_sync_states_locked(codex.to_string_lossy().into(), "parent".into())?;
        assert_eq!(states[1].relation, "active_ahead");
        assert_eq!(
            states[1].appendable_lines_to_branch, 0,
            "logical inheritance is not physical append permission"
        );
        writeln!(
            fs::OpenOptions::new().append(true).open(&child)?,
            "{}",
            branch_message("child-next")
        )?;
        let states =
            get_family_branch_sync_states_locked(codex.to_string_lossy().into(), "parent".into())?;
        assert_eq!(states[1].relation, "diverged");
        assert!(states[1]
            .error
            .as_deref()
            .unwrap()
            .contains("共同历史 1 条"));
        fs::remove_dir_all(&codex).ok();
        Ok(())
    }

    #[test]
    fn paginated_branch_comparison_uses_current_rollout_and_reports_unreadable_base(
    ) -> AppResult<()> {
        let codex = temp_codex_dir("paginated-branch-current-rollout");
        let old_rel = "sessions/2026/10/14/rollout-parent.jsonl";
        let current = codex.join("sessions/2026/10/14/rollout-parent_continuation.jsonl");
        let child_rel = "sessions/2026/10/14/rollout-child.jsonl";
        let old = codex.join(old_rel);
        let child = codex.join(child_rel);
        write_paginated_branch(&old, "parent", None, &[branch_message("shared")])?;
        write_paginated_branch(
            &current,
            "parent",
            Some((&old, "parent")),
            &[branch_message("after-revert")],
        )?;
        write_paginated_branch(&child, "child", Some((&current, "continuation")), &[])?;
        save_two_branch_family(
            &codex, "parent", "custom", old_rel, "child", "openai", child_rel,
        )?;
        let state = create_minimal_state(&codex)?;
        state.execute(
            "INSERT INTO threads (id, rollout_path) VALUES (?1,?2)",
            rusqlite::params!["parent", current.to_string_lossy()],
        )?;
        let states =
            get_family_branch_sync_states_locked(codex.to_string_lossy().into(), "parent".into())?;
        assert_eq!(
            states[1].relation, "same",
            "the registered original is not the current logical history"
        );
        fs::remove_file(&old)?;
        let states =
            get_family_branch_sync_states_locked(codex.to_string_lossy().into(), "parent".into())?;
        assert_eq!(states[1].relation, "unavailable");
        assert!(states[1].error.as_deref().unwrap().contains("继承源缺失"));
        drop(state);
        fs::remove_dir_all(&codex).ok();
        Ok(())
    }

    #[test]
    fn paginated_branch_sync_never_appends_physical_lines() {
        let meta =
            serde_json::json!({"type":"session_meta","payload":{"history_mode":"paginated"}})
                .to_string();
        let target = vec![meta.clone(), branch_message("shared").to_string()];
        let source = vec![
            meta,
            branch_message("shared").to_string(),
            branch_message("extra").to_string(),
        ];
        let error = validate_source_has_target_prefix(&source, &target)
            .expect_err("paginated records need their native lineage and projection");
        assert!(error.to_string().contains("分页"));
    }

    #[test]
    fn paginated_branch_switch_preserves_current_continuation_in_both_directions() -> AppResult<()>
    {
        let codex = temp_codex_dir("paginated-branch-switch-continuation");
        let source_rel = "sessions/2026/10/14/rollout-parent.jsonl";
        let current_rel = "sessions/2026/10/14/rollout-parent_continuation.jsonl";
        let child_rel = "sessions/2026/10/14/rollout-child.jsonl";
        let source = codex.join(source_rel);
        let current = codex.join(current_rel);
        let child = codex.join(child_rel);
        write_paginated_branch(&source, "parent", None, &[branch_message("shared")])?;
        write_paginated_branch(
            &current,
            "parent",
            Some((&source, "parent")),
            &[branch_message("continued")],
        )?;
        write_paginated_branch(&child, "child", Some((&current, "continuation")), &[])?;
        save_two_branch_family(
            &codex, "parent", "custom", source_rel, "child", "openai", child_rel,
        )?;
        let state = create_full_state(&codex)?;
        sync_thread_from_rollout(&codex, &state, &current)?;
        sync_thread_from_rollout(&codex, &state, &child)?;
        drop(state);
        let source_before = fs::read(&source)?;
        let current_before = fs::read(&current)?;
        let child_before = fs::read(&child)?;
        rollback_family_active_locked(
            codex.to_string_lossy().into(),
            "parent".into(),
            "child".into(),
        )?;
        assert!(
            source.is_file(),
            "the inherited original must not be archived in place of the current continuation"
        );
        assert!(!current.exists());
        let archived_current =
            paths::archived_sessions_dir(&codex).join(current.file_name().unwrap());
        assert_eq!(fs::read(&archived_current)?, current_before);
        assert_eq!(
            read_thread_location(&codex, "parent")?.0,
            archived_current.to_string_lossy()
        );
        rollback_family_active_locked(
            codex.to_string_lossy().into(),
            "parent".into(),
            "parent".into(),
        )?;
        assert_eq!(
            PathBuf::from(read_thread_location(&codex, "parent")?.0),
            current
        );
        assert_eq!(fs::read(&source)?, source_before);
        assert_eq!(fs::read(&current)?, current_before);
        let archived_child = paths::archived_sessions_dir(&codex).join(child.file_name().unwrap());
        assert_eq!(fs::read(&archived_child)?, child_before);
        let states =
            get_family_branch_sync_states_locked(codex.to_string_lossy().into(), "parent".into())?;
        assert_eq!(states[1].relation, "same");
        fs::remove_dir_all(&codex).ok();
        Ok(())
    }

    #[test]
    fn model_switch_on_one_side_is_ahead_not_diverged() {
        let active = vec![
            "active-meta".to_string(),
            "shared-message".to_string(),
            serde_json::json!({
                "type": "event_msg",
                "payload": {
                    "type": "thread_settings_applied",
                    "thread_settings": {"model": "gpt-next"}
                }
            })
            .to_string(),
            "new-turn".to_string(),
        ];
        let history = vec!["history-meta".to_string(), "shared-message".to_string()];

        assert_eq!(
            compare_rollout_lines(&active, &history),
            ("active_ahead".to_string(), 0, 2)
        );
    }

    #[test]
    fn different_turns_after_model_switch_remain_diverged() {
        let active = vec![
            "active-meta".to_string(),
            "shared-message".to_string(),
            serde_json::json!({
                "type": "event_msg",
                "payload": {
                    "type": "thread_settings_applied",
                    "thread_settings": {"model": "gpt-next"}
                }
            })
            .to_string(),
            "active-user-turn".to_string(),
        ];
        let history = vec![
            "history-meta".to_string(),
            "shared-message".to_string(),
            "history-user-turn".to_string(),
        ];

        assert_eq!(
            compare_rollout_lines(&active, &history),
            ("diverged".to_string(), 0, 0)
        );
        assert!(describe_rollout_divergence(
            &comparable_body(&active),
            &comparable_body(&history),
            false
        )
        .contains("共同前缀 1 行"));
    }

    #[test]
    fn sync_updates_non_active_main_target_and_reports_written_lines() -> AppResult<()> {
        sync_main_target_scenario(false)
    }

    #[test]
    fn sync_automatically_materializes_compressed_target_and_updates_paths() -> AppResult<()> {
        sync_main_target_scenario(true)
    }

    fn sync_main_target_scenario(compressed_target: bool) -> AppResult<()> {
        let codex = temp_codex_dir("cc-session-manager-sync-main-target-test");
        let source_id = "sync-main-source";
        let target_id = "sync-main-target";
        let source_rel = "sessions/2026/04/24/rollout-sync-main-source.jsonl";
        let target_rel = "sessions/2026/04/24/rollout-sync-main-target.jsonl";
        let source_path = codex.join(source_rel);
        let target_path = codex.join(target_rel);
        let clone_trace = serde_json::json!({
            "type": "event_msg",
            "payload": {"type": "session_cloned"}
        })
        .to_string();
        let common = serde_json::json!({
            "timestamp": "2026-04-24T00:00:01Z",
            "type": "event_msg",
            "payload": {"type": "user_message", "message": "hello"}
        })
        .to_string();
        let repeated_source_meta = serde_json::json!({
            "timestamp": "2026-04-24T00:00:01.500Z",
            "type": "session_meta",
            "payload": {
                "id": source_id,
                "model_provider": "custom",
                "cwd": "F:\\project\\example",
                "source": DEFAULT_THREAD_SOURCE
            }
        })
        .to_string();
        let extra = serde_json::json!({
            "timestamp": "2026-04-24T00:00:02Z",
            "type": "event_msg",
            "payload": {
                "type": "token_count",
                "info": {"total_token_usage": {"total_tokens": 77}}
            }
        })
        .to_string();
        write_sync_rollout(
            &source_path,
            source_id,
            "custom",
            &[clone_trace, common.clone(), repeated_source_meta, extra],
        )?;
        write_sync_rollout(&target_path, target_id, DEFAULT_PROVIDER, &[common])?;
        create_full_state(&codex)?;
        {
            let state = state_db::open(&codex)?;
            sync_thread_from_rollout(&codex, &state, &source_path)?;
            sync_thread_from_rollout(&codex, &state, &target_path)?;
        }
        save_two_branch_family(
            &codex,
            source_id,
            "custom",
            source_rel,
            target_id,
            DEFAULT_PROVIDER,
            target_rel,
        )?;
        write_global_state(&codex, serde_json::json!({"local-projects": {}}))?;

        if compressed_target {
            let packed = target_path.with_extension("jsonl.zst");
            fs::write(
                &packed,
                zstd::stream::encode_all(fs::read(&target_path)?.as_slice(), 3)?,
            )?;
            fs::remove_file(&target_path)?;
            state_db::open(&codex)?.execute(
                "UPDATE threads SET rollout_path=?1 WHERE id=?2",
                rusqlite::params![packed.to_string_lossy(), target_id],
            )?;
            let mut store = family::load(&codex)?;
            for record in store.families.values_mut() {
                for branch in &mut record.chain {
                    if branch.id == target_id {
                        branch.rollout_relpath = format!("{target_rel}.zst");
                    }
                }
            }
            family::save(&codex, &store)?;
        }
        let report = append_branch_extras_locked(
            codex.to_string_lossy().into_owned(),
            source_id.to_string(),
            source_id.to_string(),
            target_id.to_string(),
        )?;

        assert_eq!(report.appended_lines, 2);
        assert_eq!(report.total_lines, 4);
        let target_lines = read_rollout_lines(&target_path)?;
        assert_eq!(target_lines.len(), 4);
        let appended_meta: Value = serde_json::from_str(&target_lines[2])?;
        assert_eq!(appended_meta["payload"]["id"], target_id);
        assert_eq!(appended_meta["payload"]["model_provider"], DEFAULT_PROVIDER);
        let state = state_db::open_ro(&codex)?;
        let (tokens, archived): (i64, i64) = state.query_row(
            "SELECT CAST(tokens_used AS INTEGER), CAST(archived AS INTEGER) FROM threads WHERE id = ?",
            [target_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        assert_eq!(tokens, 77);
        assert_eq!(archived, 0);
        let index = fs::read_to_string(paths::session_index_path(&codex))?;
        assert!(index.contains(target_id));
        assert_thread_project_cwd(&codex, target_id, r"F:\project\example")?;

        if compressed_target {
            assert!(!target_path.with_extension("jsonl.zst").exists());
            let store = family::load(&codex)?;
            let branch = store
                .families
                .values()
                .flat_map(|f| &f.chain)
                .find(|b| b.id == target_id)
                .unwrap();
            assert_eq!(branch.rollout_relpath, target_rel);
        }
        fs::remove_dir_all(&codex).ok();
        Ok(())
    }

    #[test]
    fn branch_sync_compensates_rollout_sqlite_index_project_and_family() -> AppResult<()> {
        let codex = temp_codex_dir("cc-session-manager-branch-sync-compensation-test");
        let source_id = "sync-compensation-source";
        let target_id = "sync-compensation-target";
        let source_rel = "sessions/2026/04/24/rollout-sync-compensation-source.jsonl";
        let target_rel = "sessions/2026/04/24/rollout-sync-compensation-target.jsonl";
        let source_path = codex.join(source_rel);
        let target_path = codex.join(target_rel);
        let common = serde_json::json!({
            "timestamp": "2026-04-24T00:00:01Z",
            "type": "event_msg",
            "payload": {"type": "user_message", "message": "hello"}
        })
        .to_string();
        let extra = serde_json::json!({
            "timestamp": "2026-04-24T00:00:02Z",
            "type": "event_msg",
            "payload": {
                "type": "token_count",
                "info": {"total_token_usage": {"total_tokens": 99}}
            }
        })
        .to_string();
        write_sync_rollout(&source_path, source_id, "custom", &[common.clone(), extra])?;
        write_sync_rollout(&target_path, target_id, DEFAULT_PROVIDER, &[common])?;
        create_full_state(&codex)?;
        {
            let state = state_db::open(&codex)?;
            sync_thread_from_rollout(&codex, &state, &source_path)?;
            sync_thread_from_rollout(&codex, &state, &target_path)?;
        }
        write_index_line(&codex, source_id)?;
        save_two_branch_family(
            &codex,
            source_id,
            "custom",
            source_rel,
            target_id,
            DEFAULT_PROVIDER,
            target_rel,
        )?;
        write_global_state(&codex, serde_json::json!({"local-projects": {}}))?;

        let target_before = fs::read(&target_path)?;
        let index_before = fs::read(paths::session_index_path(&codex))?;
        let family_before = fs::read(paths::family_store_path(&codex))?;
        let global_before = fs::read(paths::codex_global_state_json_path(&codex))?;
        let thread_before = read_thread_state_map(&codex)?
            .remove(target_id)
            .expect("fixture target thread state");

        let _fault = RepairTestFaultGuard::error("branch_sync_after_family_save");
        let error = append_branch_extras_locked(
            codex.to_string_lossy().into_owned(),
            source_id.to_string(),
            source_id.to_string(),
            target_id.to_string(),
        )
        .expect_err("fault after every branch-sync mutation must compensate all stores");

        assert!(error.to_string().contains("测试故障注入"), "{error}");
        assert_eq!(fs::read(&target_path)?, target_before);
        assert_eq!(fs::read(paths::session_index_path(&codex))?, index_before);
        assert_eq!(fs::read(paths::family_store_path(&codex))?, family_before);
        assert_eq!(
            fs::read(paths::codex_global_state_json_path(&codex))?,
            global_before
        );
        let thread_after = read_thread_state_map(&codex)?
            .remove(target_id)
            .expect("restored target thread state");
        assert_eq!(thread_after.rollout_path, thread_before.rollout_path);
        assert_eq!(thread_after.model_provider, thread_before.model_provider);
        assert_eq!(thread_after.source, thread_before.source);
        assert_eq!(thread_after.archived, thread_before.archived);

        fs::remove_dir_all(codex).ok();
        Ok(())
    }

    #[test]
    fn sync_updates_archived_target_without_adding_index_entry() -> AppResult<()> {
        let codex = temp_codex_dir("cc-session-manager-sync-archived-target-test");
        let source_id = "sync-archived-source";
        let target_id = "sync-archived-target";
        let source_rel = "sessions/2026/04/24/rollout-sync-archived-source.jsonl";
        let target_rel = "sessions/2026/04/24/rollout-sync-archived-target.jsonl";
        let source_path = codex.join(source_rel);
        let target_path =
            paths::archived_sessions_dir(&codex).join("rollout-sync-archived-target.jsonl");
        let common = serde_json::json!({
            "timestamp": "2026-04-24T00:00:01Z",
            "type": "event_msg",
            "payload": {"type": "user_message", "message": "hello"}
        })
        .to_string();
        let extra = serde_json::json!({
            "timestamp": "2026-04-24T00:00:02Z",
            "type": "event_msg",
            "payload": {
                "type": "token_count",
                "info": {"total_token_usage": {"total_tokens": 88}}
            }
        })
        .to_string();
        write_sync_rollout(&source_path, source_id, "custom", &[common.clone(), extra])?;
        write_sync_rollout(&target_path, target_id, DEFAULT_PROVIDER, &[common])?;
        create_full_state(&codex)?;
        {
            let state = state_db::open(&codex)?;
            sync_thread_from_rollout(&codex, &state, &source_path)?;
            assert!(upsert_thread_from_rollout(
                &codex,
                &state,
                &target_path,
                true
            )?);
        }
        save_two_branch_family(
            &codex,
            source_id,
            "custom",
            source_rel,
            target_id,
            DEFAULT_PROVIDER,
            target_rel,
        )?;

        let report = append_branch_extras_locked(
            codex.to_string_lossy().into_owned(),
            source_id.to_string(),
            source_id.to_string(),
            target_id.to_string(),
        )?;

        assert_eq!(report.total_lines, 3);
        let state = state_db::open_ro(&codex)?;
        let (tokens, archived): (i64, i64) = state.query_row(
            "SELECT CAST(tokens_used AS INTEGER), CAST(archived AS INTEGER) FROM threads WHERE id = ?",
            [target_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        assert_eq!(tokens, 88);
        assert_eq!(archived, 1);
        assert!(!paths::session_index_path(&codex).exists());

        fs::remove_dir_all(&codex).ok();
        Ok(())
    }

    #[test]
    fn rollback_missing_target_has_no_side_effects() -> AppResult<()> {
        let codex = temp_codex_dir("cc-session-manager-rollback-preflight-test");
        let source_id = "rollback-source";
        let target_id = "rollback-missing-target";
        let source_rel = "sessions/2026/04/24/rollout-rollback-source.jsonl";
        let target_rel = "sessions/2026/04/24/rollout-rollback-missing-target.jsonl";
        let source_path = codex.join(source_rel);
        write_sync_rollout(&source_path, source_id, "custom", &[])?;
        create_full_state(&codex)?;
        {
            let state = state_db::open(&codex)?;
            sync_thread_from_rollout(&codex, &state, &source_path)?;
        }
        write_index_line(&codex, source_id)?;
        save_two_branch_family(
            &codex,
            source_id,
            "custom",
            source_rel,
            target_id,
            DEFAULT_PROVIDER,
            target_rel,
        )?;
        let store_before = fs::read(paths::family_store_path(&codex))?;
        let index_before = fs::read(paths::session_index_path(&codex))?;

        let error = rollback_family_active_locked(
            codex.to_string_lossy().into_owned(),
            source_id.to_string(),
            target_id.to_string(),
        )
        .expect_err("missing target must fail during preflight");

        assert!(error.to_string().contains("目标分支 rollout 丢失"));
        assert!(source_path.is_file());
        assert!(!paths::archived_sessions_dir(&codex)
            .join(source_path.file_name().unwrap())
            .exists());
        let state = state_db::open_ro(&codex)?;
        let archived: i64 = state.query_row(
            "SELECT CAST(archived AS INTEGER) FROM threads WHERE id = ?",
            [source_id],
            |row| row.get(0),
        )?;
        assert_eq!(archived, 0);
        assert_eq!(fs::read(paths::family_store_path(&codex))?, store_before);
        assert_eq!(fs::read(paths::session_index_path(&codex))?, index_before);

        fs::remove_dir_all(&codex).ok();
        Ok(())
    }

    #[test]
    fn rollback_rejects_target_that_is_behind_active_without_side_effects() -> AppResult<()> {
        let codex = temp_codex_dir("cc-session-manager-rollback-behind-test");
        let fixture = prepare_rollback_fixture(&codex, "behind")?;
        let extra = serde_json::json!({
            "timestamp": "2026-04-24T00:00:01Z",
            "type": "event_msg",
            "payload": {"type": "user_message", "message": "new active turn"}
        });
        let mut source = fs::OpenOptions::new()
            .append(true)
            .open(&fixture.source_path)?;
        writeln!(source, "{}", serde_json::to_string(&extra)?)?;
        drop(source);
        let family_before = fs::read(paths::family_store_path(&codex))?;
        let index_before = fs::read(paths::session_index_path(&codex))?;
        let target_before = fs::read(&fixture.target_archived_path)?;

        let error = rollback_family_active_locked(
            codex.to_string_lossy().into_owned(),
            fixture.source_id.clone(),
            fixture.target_id.clone(),
        )
        .expect_err("a behind target must be synchronized before switching");

        assert!(error.to_string().contains("目标分支落后当前 active"));
        assert!(fixture.source_path.is_file());
        assert!(!fixture.source_archived_path.exists());
        assert!(!fixture.target_active_path.exists());
        assert_eq!(fs::read(&fixture.target_archived_path)?, target_before);
        assert_eq!(fs::read(paths::family_store_path(&codex))?, family_before);
        assert_eq!(fs::read(paths::session_index_path(&codex))?, index_before);

        fs::remove_dir_all(&codex).ok();
        Ok(())
    }

    #[test]
    fn rollback_compensates_files_threads_index_and_family_after_late_failure() -> AppResult<()> {
        let codex = temp_codex_dir("cc-session-manager-rollback-compensation-test");
        let fixture = prepare_rollback_fixture(&codex, "compensation")?;
        let family_before = fs::read(paths::family_store_path(&codex))?;
        let index_before = fs::read(paths::session_index_path(&codex))?;
        let source_before = fs::read(&fixture.source_path)?;
        let target_before = fs::read(&fixture.target_archived_path)?;
        let source_thread_before = read_thread_location(&codex, &fixture.source_id)?;
        let target_thread_before = read_thread_location(&codex, &fixture.target_id)?;
        let global_before = fs::read(paths::codex_global_state_json_path(&codex))?;

        let _fault = RepairTestFaultGuard::error("rollback_after_family_save");
        let error = rollback_family_active_locked(
            codex.to_string_lossy().into_owned(),
            fixture.source_id.clone(),
            fixture.target_id.clone(),
        )
        .expect_err("late rollback failure must trigger compensation");
        assert!(error.to_string().contains("测试故障注入"), "{error}");
        assert!(!error.to_string().contains("补偿失败"));

        assert_eq!(fs::read(&fixture.source_path)?, source_before);
        assert_eq!(fs::read(&fixture.target_archived_path)?, target_before);
        assert!(!fixture.source_archived_path.exists());
        assert!(!fixture.target_active_path.exists());
        assert_eq!(fs::read(paths::family_store_path(&codex))?, family_before);
        assert_eq!(fs::read(paths::session_index_path(&codex))?, index_before);
        assert_eq!(
            read_thread_location(&codex, &fixture.source_id)?,
            source_thread_before
        );
        assert_eq!(
            read_thread_location(&codex, &fixture.target_id)?,
            target_thread_before
        );
        assert_eq!(
            fs::read(paths::codex_global_state_json_path(&codex))?,
            global_before
        );

        fs::remove_dir_all(&codex).ok();
        Ok(())
    }

    #[test]
    fn rollback_reports_compensation_failures_without_hiding_primary_error() -> AppResult<()> {
        let codex = temp_codex_dir("cc-session-manager-rollback-compensation-error-test");
        let fixture = prepare_rollback_fixture(&codex, "compensation-error")?;

        let _fault = RepairTestFaultGuard::create_and_error(
            "rollback_after_family_save",
            fixture.source_path.clone(),
        );
        let error = rollback_family_active_locked(
            codex.to_string_lossy().into_owned(),
            fixture.source_id.clone(),
            fixture.target_id.clone(),
        )
        .expect_err("an occupied original path must be reported as a compensation failure");
        let message = error.to_string();
        assert!(message.contains("测试故障注入"), "{message}");
        assert!(message.contains("补偿失败"), "{message}");
        assert!(message.contains("移动目标已存在"), "{message}");
        assert!(message.contains("拒绝覆盖"), "{message}");

        fs::remove_dir_all(&codex).ok();
        Ok(())
    }

    #[test]
    fn thread_rebuild_values_include_rollout_token_count() -> AppResult<()> {
        let codex = temp_codex_dir("cc-session-manager-repair-token-test");
        let rollout = write_token_rollout(&codex, "token-session")?;

        let cols: Vec<&str> = THREADS_COLS
            .iter()
            .chain(THREADS_OPTIONAL_COLS.iter())
            .copied()
            .collect();
        let values =
            thread_values_from_rollout(&codex, &rollout, false, &cols)?.expect("thread values");
        fs::remove_dir_all(&codex).ok();

        let token_index = cols
            .iter()
            .position(|name| *name == "tokens_used")
            .expect("tokens_used column");
        assert_eq!(values.values[token_index], Value::from(2_468_000i64));
        Ok(())
    }

    #[test]
    fn repair_index_and_threads_rebuild_do_not_modify_desktop_project_state() -> AppResult<()> {
        for operation in ["index", "threads"] {
            let codex = temp_codex_dir(&format!(
                "cc-session-manager-{operation}-project-state-boundary-test"
            ));
            write_rollout(&codex, "repair-projectless", DEFAULT_PROVIDER)?;
            write_rollout(&codex, "repair-unassigned", DEFAULT_PROVIDER)?;
            create_full_state(&codex)?;
            write_global_state(
                &codex,
                serde_json::json!({
                    "local-projects": {
                        "keep-project": {
                            "id": "keep-project",
                            "rootPaths": [r"F:\keep"]
                        }
                    },
                    "project-order": ["keep-project"],
                    "projectless-thread-ids": ["repair-projectless"],
                    "future-desktop-field": {"keep": true}
                }),
            )?;
            let global_path = paths::codex_global_state_json_path(&codex);
            let global_before = fs::read(&global_path)?;
            let _desktop = crate::codex_projects::DesktopTestProbeGuard::running();

            if operation == "index" {
                let report = repair_session_index(codex.to_string_lossy().into_owned(), false)?;
                assert_eq!(report.written, 2);
            } else {
                let report = rebuild_threads_table(codex.to_string_lossy().into_owned(), false)?;
                assert_eq!(report.upserted, 2);
            }

            assert_eq!(fs::read(&global_path)?, global_before);
            fs::remove_dir_all(&codex).ok();
        }
        Ok(())
    }

    #[test]
    fn repair_index_ignores_malformed_desktop_project_state() -> AppResult<()> {
        let codex = temp_codex_dir("cc-session-manager-index-project-preflight-test");
        write_rollout(&codex, "repair-index-preflight", DEFAULT_PROVIDER)?;
        fs::create_dir_all(&codex)?;
        let index_path = paths::session_index_path(&codex);
        fs::write(&index_path, b"sentinel-index-bytes\n")?;
        write_global_state(&codex, serde_json::json!({"local-projects": []}))?;
        let global_path = paths::codex_global_state_json_path(&codex);
        let global_before = fs::read(&global_path)?;

        let report = repair_session_index(codex.to_string_lossy().into_owned(), false)?;

        assert_eq!(report.written, 1);
        assert_ne!(fs::read(&index_path)?, b"sentinel-index-bytes\n");
        assert_eq!(fs::read(&global_path)?, global_before);
        fs::remove_dir_all(&codex).ok();
        Ok(())
    }

    #[test]
    fn continuation_detection_rejects_noncanonical_rollout_names() {
        let id = "019ff1a2-b3c4-7d5e-8f60-112233445566";
        let next = "019ff1a2-b3c4-7d5e-8f60-667788990011";
        for (name, expected) in [
            (
                format!("rollout-2026-09-09T10-42-10-{id}_{next}.jsonl"),
                true,
            ),
            (format!("rollout-2026-09-09T10-42-10-{id}.jsonl"), false),
            (
                format!("rollout-2026-09-09T10-42-10-{id}_backup.jsonl"),
                false,
            ),
            (format!("rollout-invalid-{id}_{next}.jsonl"), false),
        ] {
            assert_eq!(
                rollout_filename_is_paginated_continuation(Path::new(&name)),
                expected,
                "{name}"
            );
        }
    }

    #[test]
    fn continuation_selection_is_stable_when_timestamps_match() {
        let id = "019ff1a2-b3c4-7d5e-8f60-112233445566";
        let older = PathBuf::from(format!(
            "rollout-2026-09-09T10-42-10-{id}_019ff1a2-b3c4-7d5e-8f60-667788990011.jsonl"
        ));
        let newer = PathBuf::from(format!(
            "rollout-2026-09-09T10-42-10-{id}_019ff1a2-b3c4-7d5e-8f60-667788990012.jsonl"
        ));
        for paths in [[&older, &newer], [&newer, &older]] {
            let mut chosen = BTreeMap::new();
            for path in paths {
                prefer_continuation_entry(&mut chosen, id, (path.clone(), true), 1_000, path);
            }
            assert_eq!(chosen[id].0 .0, newer);
        }
    }

    #[test]
    fn repair_index_prefers_paginated_continuation_over_stub() -> AppResult<()> {
        let codex = temp_codex_dir("cc-session-manager-index-paginated-dedup-test");
        let rollout_dir = codex.join("sessions").join("2026").join("09").join("09");
        fs::create_dir_all(&rollout_dir)?;
        let id = "019ff1a2-b3c4-7d5e-8f60-112233445566";
        let continuation_id = "019ff1a2-b3c4-7d5e-8f60-667788990011";
        let stub = rollout_dir.join(format!("rollout-2026-09-09T10-42-10-{id}.jsonl"));
        let cont = rollout_dir.join(format!(
            "rollout-2026-09-09T10-43-17-{id}_{continuation_id}.jsonl"
        ));
        let meta_line = |ts: &str| {
            serde_json::json!({
                "timestamp": ts,
                "type": "session_meta",
                "payload": {
                    "id": id,
                    "model_provider": DEFAULT_PROVIDER,
                    "history_mode": "paginated",
                    "cwd": r"F:\project\example"
                }
            })
        };
        let stub_body = serde_json::to_string(&meta_line("2026-09-09T02:42:10Z"))?;
        let cont_body = serde_json::to_string(&meta_line("2026-09-09T02:43:17Z"))?;
        fs::write(&stub, format!("{stub_body}\n"))?;
        fs::write(&cont, format!("{cont_body}\n"))?;

        let report = repair_session_index(codex.to_string_lossy().into_owned(), false)?;

        assert_eq!(report.scanned, 2);
        assert_eq!(report.written + report.salvaged, 1, "同 id 必须去重");
        let index_path = paths::session_index_path(&codex);
        let content = fs::read_to_string(&index_path)?;
        let lines: Vec<&str> = content.lines().collect();
        assert_eq!(lines.len(), 1, "索引只能有一行: {content}");
        let entry: Value = serde_json::from_str(lines[0])?;
        assert_eq!(entry["rollout_path"].as_str(), Some(cont.to_str().unwrap()));
        fs::remove_dir_all(&codex).ok();
        Ok(())
    }

    #[test]
    fn rebuild_threads_prefers_paginated_continuation_over_stub() -> AppResult<()> {
        let codex = temp_codex_dir("cc-session-manager-threads-paginated-dedup-test");
        let rollout_dir = codex.join("sessions").join("2026").join("09").join("09");
        fs::create_dir_all(&rollout_dir)?;
        let id = "019ff1a2-b3c4-7d5e-8f60-112233445566";
        let continuation_id = "019ff1a2-b3c4-7d5e-8f60-667788990011";
        let stub = rollout_dir.join(format!("rollout-2026-09-09T10-42-10-{id}.jsonl"));
        let cont = rollout_dir.join(format!(
            "rollout-2026-09-09T10-43-17-{id}_{continuation_id}.jsonl"
        ));
        let meta_line = |ts: &str| {
            serde_json::json!({
                "timestamp": ts,
                "type": "session_meta",
                "payload": {
                    "id": id,
                    "model_provider": DEFAULT_PROVIDER,
                    "history_mode": "paginated",
                    "cwd": r"F:\project\example"
                }
            })
        };
        let stub_body = serde_json::to_string(&meta_line("2026-09-09T02:42:10Z"))?;
        let cont_body = serde_json::to_string(&meta_line("2026-09-09T02:43:17Z"))?;
        fs::write(&stub, format!("{stub_body}\n"))?;
        fs::write(&cont, format!("{cont_body}\n"))?;
        let state = create_full_state(&codex)?;
        drop(state);

        let report = rebuild_threads_table(codex.to_string_lossy().into_owned(), false)?;

        assert_eq!(report.scanned, 2);
        assert_eq!(report.upserted, 1, "同 id 只 upsert 一条");
        let state = state_db::open_ro(&codex)?;
        let rollout_path: String = state.query_row(
            "SELECT rollout_path FROM threads WHERE id = ?1",
            [id],
            |row| row.get(0),
        )?;
        assert_eq!(rollout_path, cont.to_string_lossy());
        fs::remove_dir_all(&codex).ok();
        Ok(())
    }

    #[test]
    fn rebuild_threads_ignores_malformed_desktop_project_state() -> AppResult<()> {
        let codex = temp_codex_dir("cc-session-manager-threads-project-preflight-test");
        write_rollout(&codex, "repair-threads-preflight", DEFAULT_PROVIDER)?;
        let state = create_full_state(&codex)?;
        state.execute(
            "INSERT INTO threads (id, rollout_path, archived) VALUES (?1, ?2, 0)",
            rusqlite::params!["sentinel-thread", "sentinel-rollout"],
        )?;
        drop(state);
        write_global_state(&codex, serde_json::json!({"local-projects": []}))?;
        let global_path = paths::codex_global_state_json_path(&codex);
        let global_before = fs::read(&global_path)?;

        let report = rebuild_threads_table(codex.to_string_lossy().into_owned(), false)?;

        assert_eq!(report.upserted, 1);
        let state = state_db::open_ro(&codex)?;
        let rebuilt: u32 = state.query_row(
            "SELECT COUNT(*) FROM threads WHERE id = 'repair-threads-preflight'",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(rebuilt, 1);
        drop(state);
        assert_eq!(fs::read(&global_path)?, global_before);
        fs::remove_dir_all(&codex).ok();
        Ok(())
    }

    #[test]
    fn upsert_thread_fills_current_optional_columns_when_they_exist() -> AppResult<()> {
        let codex = temp_codex_dir("cc-session-manager-preview-cols-test");
        let rollout = write_conversation_rollout(&codex, "preview-session")?;
        {
            let conn = create_full_state(&codex)?;
            conn.execute(
                "ALTER TABLE threads ADD COLUMN preview TEXT NOT NULL DEFAULT ''",
                [],
            )?;
            conn.execute("ALTER TABLE threads ADD COLUMN thread_source TEXT", [])?;
            conn.execute(
                "ALTER TABLE threads ADD COLUMN recency_at INTEGER NOT NULL DEFAULT 0",
                [],
            )?;
            conn.execute(
                "ALTER TABLE threads ADD COLUMN recency_at_ms INTEGER NOT NULL DEFAULT 0",
                [],
            )?;
            conn.execute(
                "ALTER TABLE threads ADD COLUMN history_mode TEXT NOT NULL DEFAULT 'legacy'",
                [],
            )?;
            conn.execute("ALTER TABLE threads ADD COLUMN name TEXT", [])?;
        }

        let state = state_db::open(&codex)?;
        assert!(upsert_thread_from_rollout(&codex, &state, &rollout, false)?);
        let (preview, thread_source, updated_at, updated_at_ms, recency_at, recency_at_ms, history_mode, name): (
            String,
            String,
            i64,
            i64,
            i64,
            i64,
            String,
            Option<String>,
        ) = state.query_row(
            "SELECT preview, thread_source, CAST(updated_at AS INTEGER), CAST(updated_at_ms AS INTEGER),
                    recency_at, recency_at_ms, history_mode, name
             FROM threads WHERE id = ?",
            ["preview-session"],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                    row.get(7)?,
                ))
            },
        )?;
        assert_eq!(preview, "First request");
        assert_eq!(thread_source, "user");
        assert_eq!(recency_at, updated_at);
        assert_eq!(recency_at_ms, updated_at_ms);
        assert_eq!(history_mode, "legacy");
        assert!(name.is_none());

        state.execute(
            "UPDATE threads
             SET recency_at = 1999999999,
                 recency_at_ms = 1999999999123,
                 preview = 'Pinned preview'
             WHERE id = 'preview-session'",
            [],
        )?;
        let canonical_line = fs::read_to_string(&rollout)?
            .lines()
            .next()
            .expect("canonical session meta")
            .to_string();
        fs::write(&rollout, format!("{canonical_line}\n"))?;
        assert!(upsert_thread_from_rollout(&codex, &state, &rollout, false)?);
        let (preserved_recency, preserved_recency_ms, preserved_preview): (i64, i64, String) =
            state.query_row(
                "SELECT recency_at, recency_at_ms, preview FROM threads WHERE id = ?",
                ["preview-session"],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )?;
        assert_eq!(preserved_recency, 1_999_999_999);
        assert_eq!(preserved_recency_ms, 1_999_999_999_123);
        assert_eq!(preserved_preview, "Pinned preview");

        drop(state);
        fs::remove_dir_all(&codex).ok();
        Ok(())
    }

    #[test]
    fn upsert_thread_maps_nested_git_metadata() -> AppResult<()> {
        let codex = temp_codex_dir("cc-session-manager-nested-git-test");
        let rollout_dir = codex.join("sessions").join("2026").join("04").join("23");
        fs::create_dir_all(&rollout_dir)?;
        let rollout = rollout_dir.join("rollout-git-session.jsonl");
        let lines = [
            serde_json::json!({
                "timestamp": "2026-04-23T00:00:00Z",
                "type": "session_meta",
                "payload": {
                    "id": "git-session",
                    "session_id": "git-session",
                    "model_provider": DEFAULT_PROVIDER,
                    "cwd": "F:\\project\\example",
                    "source": DEFAULT_THREAD_SOURCE,
                    "git": {
                        "commit_hash": "0123456789abcdef",
                        "branch": "feature/nested-git",
                        "repository_url": "https://example.invalid/repo.git"
                    }
                }
            })
            .to_string(),
            serde_json::json!({
                "timestamp": "2026-04-23T00:00:01Z",
                "type": "event_msg",
                "payload": {"type": "user_message", "message": "Git request"}
            })
            .to_string(),
        ];
        fs::write(&rollout, format!("{}\n", lines.join("\n")))?;
        create_full_state(&codex)?;

        let state = state_db::open(&codex)?;
        assert!(upsert_thread_from_rollout(&codex, &state, &rollout, false)?);
        let git: (String, String, String) = state.query_row(
            "SELECT git_sha, git_branch, git_origin_url FROM threads WHERE id = ?",
            ["git-session"],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        assert_eq!(git.0, "0123456789abcdef");
        assert_eq!(git.1, "feature/nested-git");
        assert_eq!(git.2, "https://example.invalid/repo.git");

        state.execute(
            "UPDATE threads
             SET git_sha = 'database-sha',
                 git_branch = 'database-branch',
                 git_origin_url = 'https://example.invalid/database.git'
             WHERE id = 'git-session'",
            [],
        )?;
        assert!(upsert_thread_from_rollout(&codex, &state, &rollout, false)?);
        let preserved_git: (String, String, String) = state.query_row(
            "SELECT git_sha, git_branch, git_origin_url FROM threads WHERE id = ?",
            ["git-session"],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        assert_eq!(preserved_git.0, "database-sha");
        assert_eq!(preserved_git.1, "database-branch");
        assert_eq!(preserved_git.2, "https://example.invalid/database.git");

        drop(state);
        fs::remove_dir_all(&codex).ok();
        Ok(())
    }

    #[test]
    fn upsert_thread_marks_subagent_thread_source() -> AppResult<()> {
        let codex = temp_codex_dir("cc-session-manager-subagent-source-test");
        let rollout_dir = codex.join("sessions").join("2026").join("04").join("23");
        fs::create_dir_all(&rollout_dir)?;
        let rollout = rollout_dir.join("rollout-subagent-session.jsonl");
        let lines = vec![
            serde_json::json!({
                "timestamp": "2026-04-23T00:00:00Z",
                "type": "session_meta",
                "payload": {
                    "id": "subagent-session",
                    "model_provider": DEFAULT_PROVIDER,
                    "cwd": "F:\\project\\example",
                    "source": {"subagent": {"other": "guardian"}}
                }
            })
            .to_string(),
            serde_json::json!({
                "timestamp": "2026-04-23T00:00:01Z",
                "type": "event_msg",
                "payload": {
                    "type": "user_message",
                    "message": "Subagent request"
                }
            })
            .to_string(),
        ];
        fs::write(&rollout, format!("{}\n", lines.join("\n")))?;
        {
            let conn = create_full_state(&codex)?;
            conn.execute(
                "ALTER TABLE threads ADD COLUMN preview TEXT NOT NULL DEFAULT ''",
                [],
            )?;
            conn.execute("ALTER TABLE threads ADD COLUMN thread_source TEXT", [])?;
        }

        let state = state_db::open(&codex)?;
        assert!(upsert_thread_from_rollout(&codex, &state, &rollout, false)?);
        let thread_source: String = state.query_row(
            "SELECT thread_source FROM threads WHERE id = ?",
            ["subagent-session"],
            |row| row.get(0),
        )?;
        assert_eq!(thread_source, "subagent");

        drop(state);
        fs::remove_dir_all(&codex).ok();
        Ok(())
    }

    #[test]
    fn upsert_thread_skips_optional_columns_on_legacy_schema() -> AppResult<()> {
        let codex = temp_codex_dir("cc-session-manager-legacy-schema-test");
        let rollout = write_conversation_rollout(&codex, "legacy-session")?;
        create_full_state(&codex)?;

        let state = state_db::open(&codex)?;
        assert!(upsert_thread_from_rollout(&codex, &state, &rollout, false)?);
        let title: String = state.query_row(
            "SELECT title FROM threads WHERE id = ?",
            ["legacy-session"],
            |row| row.get(0),
        )?;
        assert_eq!(title, "First request");

        drop(state);
        fs::remove_dir_all(&codex).ok();
        Ok(())
    }

    #[test]
    fn upsert_thread_preserves_existing_custom_title() -> AppResult<()> {
        let codex = temp_codex_dir("cc-session-manager-preserve-title-test");
        let rollout = write_conversation_rollout(&codex, "renamed-session")?;
        create_full_state(&codex)?;

        let state = state_db::open(&codex)?;
        assert!(upsert_thread_from_rollout(&codex, &state, &rollout, false)?);
        state.execute(
            "UPDATE threads SET title = '自定义标题' WHERE id = 'renamed-session'",
            [],
        )?;

        // 再次同步（模拟 provider follow / 分支内容同步 / 重建 threads 表）
        assert!(upsert_thread_from_rollout(&codex, &state, &rollout, false)?);
        let title: String = state.query_row(
            "SELECT title FROM threads WHERE id = ?",
            ["renamed-session"],
            |row| row.get(0),
        )?;
        assert_eq!(
            title, "自定义标题",
            "非空自定义标题不得被 rollout 派生标题覆盖"
        );

        // 空标题仍应被派生标题补齐
        state.execute(
            "UPDATE threads SET title = '   ' WHERE id = 'renamed-session'",
            [],
        )?;
        assert!(upsert_thread_from_rollout(&codex, &state, &rollout, false)?);
        let title: String = state.query_row(
            "SELECT title FROM threads WHERE id = ?",
            ["renamed-session"],
            |row| row.get(0),
        )?;
        assert_eq!(title, "First request");

        drop(state);
        fs::remove_dir_all(&codex).ok();
        Ok(())
    }

    #[test]
    fn carry_thread_title_copies_only_non_empty_source_title() -> AppResult<()> {
        let codex = temp_codex_dir("cc-session-manager-carry-title-test");
        let conn = create_full_state(&codex)?;
        conn.execute(
            "INSERT INTO threads (id, rollout_path, title) VALUES
             ('src-named', 'a.jsonl', '自定义标题'),
             ('src-unnamed', 'b.jsonl', ''),
             ('new-1', 'c.jsonl', 'First request'),
             ('new-2', 'd.jsonl', 'First request')",
            [],
        )?;

        carry_thread_title(&conn, "src-named", "new-1")?;
        carry_thread_title(&conn, "src-unnamed", "new-2")?;

        let title1: String =
            conn.query_row("SELECT title FROM threads WHERE id = 'new-1'", [], |r| {
                r.get(0)
            })?;
        let title2: String =
            conn.query_row("SELECT title FROM threads WHERE id = 'new-2'", [], |r| {
                r.get(0)
            })?;
        assert_eq!(title1, "自定义标题");
        assert_eq!(title2, "First request", "源标题为空时不覆盖新行标题");

        drop(conn);
        fs::remove_dir_all(&codex).ok();
        Ok(())
    }

    #[test]
    fn fork_session_at_event_copies_only_stable_prefix_and_archives_source() -> AppResult<()> {
        let codex = temp_codex_dir("cc-session-manager-fork-test");
        let source_id = "source-session";
        let rollout = write_conversation_rollout(&codex, source_id)?;
        create_full_state(&codex)?;
        {
            let state = state_db::open(&codex)?;
            sync_thread_from_rollout(&codex, &state, &rollout)?;
        }
        write_index_line(&codex, source_id)?;
        write_global_state(&codex, serde_json::json!({"local-projects": {}}))?;

        let report = fork_session_at_event_locked(
            codex.to_string_lossy().into_owned(),
            source_id.to_string(),
            rollout.to_string_lossy().into_owned(),
            2,
        )?;

        assert_eq!(report.source_id, source_id);
        assert_eq!(report.event_index, 2);
        assert_eq!(report.included_lines, 3);
        assert_eq!(report.cut_role, "assistant");

        let new_path = PathBuf::from(&report.new_rollout_path);
        assert!(new_path.is_file());
        let new_lines = read_rollout_lines(&new_path)?;
        assert_eq!(new_lines.len(), 3);
        assert!(new_lines
            .iter()
            .all(|line| !line.contains("decode_image") && !line.contains("not valid json")));
        let first: Value = serde_json::from_str(&new_lines[0])?;
        assert_eq!(
            first
                .get("payload")
                .and_then(|p| p.get("id"))
                .and_then(|x| x.as_str()),
            Some(report.new_id.as_str())
        );
        assert_eq!(first["payload"]["session_id"], report.new_id);
        assert_eq!(first["payload"]["forked_from_id"], source_id);
        assert_eq!(first["payload"]["thread_source"], "user");
        assert_eq!(first["payload"]["history_mode"], "legacy");

        assert!(!rollout.exists());
        assert!(paths::archived_sessions_dir(&codex)
            .join(rollout.file_name().unwrap())
            .is_file());
        let store = family::load(&codex)?;
        let family_id = store.index.get(source_id).expect("source family");
        let family = store.families.get(family_id).expect("family");
        assert_eq!(family.active_id, report.new_id);
        assert_eq!(family.chain.len(), 2);
        assert!(family
            .chain
            .iter()
            .any(|b| b.id == source_id && matches!(b.status, BranchStatus::Archived)));
        assert!(family.chain.iter().any(|b| {
            b.id == report.new_id
                && matches!(b.status, BranchStatus::Active)
                && b.note.as_deref() == Some("forked_from:source-session@line:2")
        }));
        // 归档来源账本：fork 源分支应记录 Fork，且与归档文件校验和一致
        let ledger = crate::archive_ledger::load(&codex)?;
        let entry = ledger
            .entries
            .get(source_id)
            .expect("fork 源分支应记录 ArchiveOrigin::Fork");
        assert_eq!(entry.origin, ArchiveOrigin::Fork);
        assert!(
            entry
                .source_path
                .as_deref()
                .unwrap_or_default()
                .contains("archived_sessions"),
            "fork 记录应指向归档后的路径"
        );
        let source_branch = family
            .chain
            .iter()
            .find(|b| b.id == source_id)
            .expect("source branch in family");
        assert_eq!(
            entry.sha256.as_deref(),
            source_branch.sha256.as_deref(),
            "ledger sha256 应与 family store 归档后的校验一致"
        );

        let state = state_db::open_ro(&codex)?;
        let old_archived: i64 = state.query_row(
            "SELECT archived FROM threads WHERE id = ?",
            [source_id],
            |row| row.get(0),
        )?;
        let new_archived: i64 = state.query_row(
            "SELECT archived FROM threads WHERE id = ?",
            [report.new_id.as_str()],
            |row| row.get(0),
        )?;
        assert_eq!(old_archived, 1);
        assert_eq!(new_archived, 0);
        assert_thread_project_cwd(&codex, &report.new_id, r"F:\project\example")?;

        fs::remove_dir_all(&codex).ok();
        Ok(())
    }

    #[test]
    fn fork_session_at_event_rejects_unstable_or_damaged_prefix() -> AppResult<()> {
        let codex = temp_codex_dir("cc-session-manager-fork-reject-test");
        let source_id = "source-session";
        let rollout = write_conversation_rollout(&codex, source_id)?;
        create_full_state(&codex)?;
        {
            let state = state_db::open(&codex)?;
            sync_thread_from_rollout(&codex, &state, &rollout)?;
        }

        let err = fork_session_at_event_locked(
            codex.to_string_lossy().into_owned(),
            source_id.to_string(),
            rollout.to_string_lossy().into_owned(),
            3,
        )
        .expect_err("tool call is not a stable cut point");
        assert!(err.to_string().contains("稳定对话节点"));

        let err = fork_session_at_event_locked(
            codex.to_string_lossy().into_owned(),
            source_id.to_string(),
            rollout.to_string_lossy().into_owned(),
            4,
        )
        .expect_err("damaged target line must be rejected");
        assert!(err.to_string().contains("不是有效 JSONL"));
        assert!(rollout.exists());

        fs::remove_dir_all(&codex).ok();
        Ok(())
    }

    #[test]
    fn mismatched_scan_includes_unregistered_rollouts_but_skips_missing_family_heads(
    ) -> AppResult<()> {
        let codex = temp_codex_dir("cc-session-manager-repair-test");
        fs::create_dir_all(&codex)?;

        let mut families = BTreeMap::new();
        families.insert(
            "managed-source".to_string(),
            Family {
                family_id: "managed-source".to_string(),
                root_id: "managed-source".to_string(),
                title: "managed".to_string(),
                active_id: "managed-source".to_string(),
                updated_at: "2026-04-22T00:00:00Z".to_string(),
                chain: vec![
                    FamilyBranch {
                        id: "managed-source".to_string(),
                        provider: "anthropic".to_string(),
                        created_at: "2026-04-22T00:00:00Z".to_string(),
                        status: BranchStatus::Active,
                        rollout_relpath: "sessions/2026/04/22/rollout-managed-source.jsonl"
                            .to_string(),
                        sha256: None,
                        line_count: None,
                        note: None,
                        archive_origin: None,
                    },
                    FamilyBranch {
                        id: "managed-target".to_string(),
                        provider: "openai".to_string(),
                        created_at: "2026-04-22T00:00:00Z".to_string(),
                        status: BranchStatus::Archived,
                        rollout_relpath: "sessions/2026/04/22/rollout-managed-target.jsonl"
                            .to_string(),
                        sha256: None,
                        line_count: None,
                        note: None,
                        archive_origin: None,
                    },
                ],
            },
        );

        let mut index = BTreeMap::new();
        index.insert("managed-source".to_string(), "managed-source".to_string());
        index.insert("managed-target".to_string(), "managed-source".to_string());
        family::save(
            &codex,
            &FamilyStore {
                version: 1,
                families,
                index,
            },
        )?;

        write_rollout(&codex, "legacy-session", "anthropic")?;

        let targets = list_mismatched_session_ids(&codex, "openai")?;
        let plan = get_provider_sync_plan_with_lock(
            codex.to_string_lossy().into_owned(),
            &family::FamilyLock::default(),
        )?;
        fs::remove_dir_all(&codex).ok();

        assert_eq!(targets, plan, "对外同步计划必须与内部可执行目标完全一致");
        assert_eq!(
            plan,
            vec!["legacy-session".to_string()],
            "family 元数据不能把已经没有 active rollout 的孤儿记录变成不可执行的同步任务"
        );
        Ok(())
    }

    #[test]
    fn rollout_identity_stops_before_large_corrupt_tail() -> AppResult<()> {
        let codex = temp_codex_dir("cc-session-manager-rollout-identity-tail-test");
        let rollout_dir = codex.join("sessions/2026/04/22");
        fs::create_dir_all(&rollout_dir)?;
        let id = "lightweight-identity-session";
        let provider = "anthropic";
        let rollout = rollout_dir.join(format!("rollout-{id}.jsonl"));
        let meta = serde_json::json!({
            "timestamp": "2026-04-22T00:00:00Z",
            "type": "session_meta",
            "payload": {
                "id": id,
                "model_provider": provider,
                "source": DEFAULT_THREAD_SOURCE
            }
        });
        let mut bytes = format!("not-json\n{}\n", serde_json::to_string(&meta)?).into_bytes();
        bytes.extend(vec![b'x'; 4 * 1024 * 1024]);
        bytes.push(0xff);
        fs::write(&rollout, bytes)?;

        let identity = read_rollout_identity(&rollout)?.expect("valid session_meta identity");
        assert_eq!(
            identity,
            RolloutIdentity {
                id: id.to_string(),
                model_provider: provider.to_string(),
                source: Some(DEFAULT_THREAD_SOURCE.to_string()),
                forked_from_id: None,
                is_paginated: false,
            }
        );
        assert!(rollout_record_is_usable_provider(
            &codex,
            id,
            provider,
            &rollout,
            Some(rollout.to_string_lossy().as_ref()),
            Some(provider),
            Some(DEFAULT_THREAD_SOURCE),
            false,
            true,
        )?);
        assert_eq!(
            list_mismatched_session_ids(&codex, DEFAULT_PROVIDER)?,
            vec![id.to_string()]
        );

        fs::remove_dir_all(&codex).ok();
        Ok(())
    }

    #[test]
    fn provider_sync_plan_includes_unregistered_rollouts() -> AppResult<()> {
        let codex = temp_codex_dir("cc-session-manager-provider-sync-plan-test");
        fs::create_dir_all(&codex)?;
        fs::write(
            paths::config_toml_path(&codex),
            "model_provider = \"openai\"\n",
        )?;
        write_rollout(&codex, "unregistered-provider-session", "anthropic")?;

        let lock = family::FamilyLock::default();
        let plan = get_provider_sync_plan_with_lock(codex.to_string_lossy().into_owned(), &lock)?;
        fs::remove_dir_all(&codex).ok();

        assert_eq!(plan, vec!["unregistered-provider-session".to_string()]);
        Ok(())
    }

    #[test]
    fn provider_sync_plan_preserves_current_paginated_rollout_in_any_scan_order() -> AppResult<()> {
        for registered in [false, true] {
            let codex = temp_codex_dir("cc-session-manager-paginated-sync-selection-test");
            let id = "019ff1a2-b3c4-7d5e-8f60-112233445566";
            let stub = prepare_paginated_provider_switch_fixture(&codex, id)?;
            let current = stub.parent().unwrap().join(format!(
                "rollout-2026-09-09T10-42-10-{id}_019ff1a2-b3c4-7d5e-8f60-667788990011.jsonl"
            ));
            let newest = stub.parent().unwrap().join(format!(
                "rollout-2026-09-09T10-43-10-{id}_019ff1a2-b3c4-7d5e-8f60-667788990012.jsonl"
            ));
            fs::copy(&stub, &current)?;
            fs::copy(&stub, &newest)?;
            let state = state_db::open(&codex)?;
            sync_thread_from_rollout(&codex, &state, &current)?;
            if registered {
                let mut store = family::load(&codex)?;
                family::ensure_family_for(
                    &mut store,
                    id,
                    "custom",
                    &stub.strip_prefix(&codex).unwrap().to_string_lossy(),
                    "source",
                );
                family::save(&codex, &store)?;
            }

            for has_recorded_path in [true, false] {
                if !has_recorded_path {
                    state.execute("DELETE FROM threads WHERE id = ?", [id])?;
                }
                for paths in [[&stub, &current, &newest], [&newest, &current, &stub]] {
                    let rollouts = paths
                        .into_iter()
                        .map(|path| {
                            Ok((
                                path.clone(),
                                read_rollout_identity(path)?.expect("rollout identity"),
                            ))
                        })
                        .collect::<AppResult<Vec<_>>>()?;
                    if has_recorded_path {
                        assert!(list_mismatched_sessions_from_rollouts(&codex, "custom", rollouts.clone())?.is_empty(), "an existing current rollout must not be reported as state drift (registered={registered})");
                    }
                    let targets =
                        list_mismatched_sessions_from_rollouts(&codex, DEFAULT_PROVIDER, rollouts)?;
                    assert_eq!(
                        targets,
                        vec![ProviderSyncTarget {
                            session_id: id.to_string(),
                            rollout_path: if has_recorded_path {
                                current.clone()
                            } else {
                                newest.clone()
                            },
                            is_paginated: true,
                        }]
                    );
                }
            }
            drop(state);
            fs::remove_dir_all(codex).ok();
        }
        Ok(())
    }

    #[test]
    fn provider_sync_plan_ignores_newer_paginated_continuation_drift() -> AppResult<()> {
        for registered in [false, true] {
            let codex = temp_codex_dir("cc-session-manager-paginated-drift-false-positive");
            let id = "019ff1a2-b3c4-7d5e-8f60-112233445566";
            let stub = prepare_paginated_provider_switch_fixture(&codex, id)?;
            let dir = stub.parent().unwrap().to_path_buf();
            let registered_cont = dir.join(format!(
                "rollout-2026-09-09T10-42-10-{id}_019ff1a2-b3c4-7d5e-8f60-667788990011.jsonl"
            ));
            fs::copy(&stub, &registered_cont)?;
            let current = dir.join(format!(
                "rollout-2026-09-11T14-01-00-{id}_019ff1a2-b3c4-7d5e-8f60-667788990012.jsonl"
            ));
            fs::copy(&registered_cont, &current)?;
            let state = state_db::open(&codex)?;
            sync_thread_from_rollout(&codex, &state, &current)?;
            drop(state);
            if registered {
                let mut store = family::load(&codex)?;
                let rel = registered_cont
                    .strip_prefix(&codex)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                family::ensure_family_for(&mut store, id, "custom", &rel, "source");
                family::save(&codex, &store)?;
            }

            let rollouts = [registered_cont.clone(), current.clone()]
                .into_iter()
                .map(|path| {
                    Ok((
                        path.clone(),
                        read_rollout_identity(&path)?.expect("rollout identity"),
                    ))
                })
                .collect::<AppResult<Vec<_>>>()?;
            assert!(
                list_mismatched_sessions_from_rollouts(&codex, "custom", rollouts)?.is_empty(),
                "threads 指向更新延续文件而 family 停留在旧文件时不构成状态漂移 (registered={registered})"
            );
            fs::remove_dir_all(&codex).ok();
        }
        Ok(())
    }

    fn prepare_paginated_target_family(
        codex: &Path,
        source_id: &str,
        target_id: &str,
    ) -> AppResult<(PathBuf, PathBuf, PathBuf)> {
        let source = prepare_paginated_provider_switch_fixture(codex, source_id)?;
        let older = codex.join(format!(
            "sessions/2026/09/09/rollout-2026-09-09T10-42-10-{target_id}_019ff1a2-b3c4-7d5e-8f60-667788990011.jsonl"
        ));
        let current = codex.join(format!(
            "sessions/2026/09/11/rollout-2026-09-11T14-01-00-{target_id}_019ff1a2-b3c4-7d5e-8f60-667788990012.jsonl"
        ));
        let raw = fs::read_to_string(&source)?;
        let mut lines = raw.lines();
        let mut meta: Value = serde_json::from_str(lines.next().expect("session meta"))?;
        meta["payload"]["id"] = Value::String(target_id.to_string());
        meta["payload"]["model_provider"] = Value::String(DEFAULT_PROVIDER.to_string());
        let mut target_lines = vec![serde_json::to_string(&meta)?];
        target_lines.extend(lines.map(str::to_string));
        for path in [&older, &current] {
            fs::create_dir_all(path.parent().unwrap())?;
            fs::write(path, format!("{}\n", target_lines.join("\n")))?;
        }
        let state = state_db::open(codex)?;
        sync_thread_from_rollout(codex, &state, &current)?;
        drop(state);
        append_index_line(codex, target_id, "target", &current)?;
        fs::write(
            paths::config_toml_path(codex),
            "model_provider = \"openai\"\n",
        )?;
        let relative = |path: &Path| {
            path.strip_prefix(codex)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/")
        };
        save_two_branch_family(
            codex,
            source_id,
            "custom",
            &relative(&source),
            target_id,
            DEFAULT_PROVIDER,
            &relative(&older),
        )?;
        Ok((source, older, current))
    }

    #[test]
    fn paginated_existing_provider_branch_uses_current_rollout() -> AppResult<()> {
        let codex = temp_codex_dir("cc-session-manager-current-provider-branch");
        let source_id = "019ff1a2-b3c4-7d5e-8f60-112233445500";
        let target_id = "019ff1a2-b3c4-7d5e-8f60-112233445566";
        let (source, older, current) =
            prepare_paginated_target_family(&codex, source_id, target_id)?;
        let family_before = fs::read(paths::family_store_path(&codex))?;
        let index_before = fs::read(paths::session_index_path(&codex))?;
        let current_before = fs::read(&current)?;
        let mut forker = FakeProviderThreadForker::new(codex.clone());
        let _desktop = crate::codex_projects::DesktopTestProbeGuard::running();

        // A requested old file must still fail strict record validation. Family callers
        // resolve the actual current file instead of weakening this invariant.
        assert!(!rollout_record_is_usable_provider(
            &codex,
            target_id,
            DEFAULT_PROVIDER,
            &older,
            Some(current.to_string_lossy().as_ref()),
            Some(DEFAULT_PROVIDER),
            Some(DEFAULT_THREAD_SOURCE),
            false,
            true,
        )?);
        for old_file_exists in [true, false] {
            if !old_file_exists {
                fs::remove_file(&older)?;
            }
            assert_eq!(
                list_mismatched_session_ids(&codex, DEFAULT_PROVIDER)?,
                vec![source_id.to_string()]
            );
            let overlay = family::get_session_family_overlay_with_lock(
                codex.to_string_lossy().into_owned(),
                &family::FamilyLock::default(),
            )?;
            assert_eq!(
                overlay
                    .iter()
                    .find(|item| item.session_id == source_id)
                    .unwrap()
                    .clone_state,
                "clonable",
                "family path exists: {old_file_exists}"
            );
            assert_eq!(
                overlay
                    .iter()
                    .find(|item| item.session_id == target_id)
                    .unwrap()
                    .clone_state,
                "matches"
            );
            for dry_run in [true, false] {
                let report = clone_session_for_provider_locked_with_hint(
                    codex.to_string_lossy().into_owned(),
                    source_id.to_string(),
                    Some(DEFAULT_PROVIDER.to_string()),
                    SwitchStrategy::Scatter,
                    dry_run,
                    Some(&source),
                    &mut forker,
                )?;
                assert!(report.ok);
                assert_eq!(report.new_id.as_deref(), Some(target_id));
                assert_eq!(
                    report.skipped_reason.as_deref(),
                    Some("目标 provider 已有可用分支")
                );
            }
        }
        assert_eq!(forker.fork_count, 0);
        assert_eq!(forker.delete_count, 0);
        assert_eq!(fs::read(paths::family_store_path(&codex))?, family_before);
        assert_eq!(fs::read(paths::session_index_path(&codex))?, index_before);
        assert_eq!(fs::read(&current)?, current_before);
        let states = read_thread_state_map(&codex)?;
        assert_eq!(states[target_id].rollout_path.as_deref(), current.to_str());
        fs::remove_dir_all(&codex).ok();
        Ok(())
    }

    #[test]
    fn paginated_existing_provider_branch_rejects_unusable_current_record() -> AppResult<()> {
        for failure in [
            "file_id",
            "recorded_provider",
            "missing_file",
            "missing_thread",
            "missing_index",
            "archived",
            "hidden_source",
            "outside_sessions",
        ] {
            let codex = temp_codex_dir("cc-session-manager-invalid-current-provider-branch");
            let source_id = "019ff1a2-b3c4-7d5e-8f60-112233445500";
            let target_id = "019ff1a2-b3c4-7d5e-8f60-112233445566";
            let (_, _, current) = prepare_paginated_target_family(&codex, source_id, target_id)?;
            let state = state_db::open(&codex)?;
            match failure {
                "file_id" => write_sync_rollout(&current, "another-thread", DEFAULT_PROVIDER, &[])?,
                "recorded_provider" => {
                    state.execute(
                        "UPDATE threads SET model_provider = 'wrong-provider' WHERE id = ?",
                        [target_id],
                    )?;
                }
                "missing_file" => fs::remove_file(&current)?,
                "missing_thread" => {
                    state.execute("DELETE FROM threads WHERE id = ?", [target_id])?;
                }
                "missing_index" => write_index_line(&codex, source_id)?,
                "archived" => {
                    state.execute("UPDATE threads SET archived = 1 WHERE id = ?", [target_id])?;
                }
                "hidden_source" => {
                    state.execute(
                        "UPDATE threads SET source = 'cc-session-manager' WHERE id = ?",
                        [target_id],
                    )?;
                }
                "outside_sessions" => {
                    let archived = codex
                        .join("archived_sessions")
                        .join(current.file_name().unwrap());
                    fs::create_dir_all(archived.parent().unwrap())?;
                    fs::copy(&current, &archived)?;
                    state.execute(
                        "UPDATE threads SET rollout_path = ? WHERE id = ?",
                        (archived.to_string_lossy(), target_id),
                    )?;
                }
                _ => unreachable!(),
            }
            drop(state);
            let store = family::load(&codex)?;
            let branch = store.families[source_id]
                .chain
                .iter()
                .find(|branch| branch.id == target_id)
                .unwrap();
            assert!(
                usable_family_branch_rollout(
                    &codex,
                    &read_thread_state_map(&codex)?,
                    &read_session_index_ids(&codex)?,
                    branch,
                    DEFAULT_PROVIDER,
                )?
                .is_none(),
                "{failure}"
            );
            let overlay = family::get_session_family_overlay_with_lock(
                codex.to_string_lossy().into_owned(),
                &family::FamilyLock::default(),
            )?;
            assert_eq!(
                overlay
                    .iter()
                    .find(|item| item.session_id == source_id)
                    .unwrap()
                    .clone_state,
                "clonable",
                "{failure}"
            );
            fs::remove_dir_all(&codex).ok();
        }
        Ok(())
    }

    #[test]
    fn review_provider_batch_shares_window_without_holding_lock() -> AppResult<()> {
        let codex = temp_codex_dir("provider-batch-observation");
        let state = create_full_state(&codex)?;
        fs::write(
            paths::config_toml_path(&codex),
            "model_provider = \"openai\"\n",
        )?;
        for id in ["batch-a", "batch-b", "batch-c"] {
            write_rollout(&codex, id, DEFAULT_PROVIDER)?;
        }
        let lock = std::sync::Arc::new(family::FamilyLock::default());
        let observed_lock = family::test_mutex(&codex);
        let changed = codex.join("sessions/2026/04/22/rollout-batch-b.jsonl");
        crate::codex_activity::during_observation(move || {
            assert!(
                observed_lock.try_lock().is_ok(),
                "quiet window must not hold the family lock"
            );
            writeln!(
                fs::OpenOptions::new().append(true).open(&changed).unwrap(),
                "{{\"type\":\"external-append\"}}"
            )
            .unwrap();
        });
        let (reports, counters) = crate::operation_metrics::measured(|| {
            batch_clone_for_current_provider_with_lock(
                codex.to_string_lossy().into_owned(),
                SwitchStrategy::Scatter,
                false,
                &lock,
            )
        });
        let reports = reports?;
        assert_eq!(counters.observation_windows, 1);
        assert_eq!(reports.len(), 3);
        assert!(reports[0].ok, "{:?}", reports[0]);
        assert!(reports[1]
            .error
            .as_deref()
            .is_some_and(|error| error.contains("SESSION_BUSY")));
        assert!(
            reports[2].ok,
            "an earlier batch write must not invalidate another target: {:?}",
            reports[2]
        );
        assert_eq!(
            read_session_index_ids(&codex)?,
            BTreeSet::from(["batch-a".into(), "batch-c".into()])
        );
        drop(state);
        fs::remove_dir_all(codex)?;
        Ok(())
    }

    #[test]
    fn review_paginated_batch_has_no_local_observation_window() -> AppResult<()> {
        let codex = temp_codex_dir("provider-batch-paginated-window");
        fs::create_dir_all(&codex)?;
        fs::write(
            paths::config_toml_path(&codex),
            "model_provider = \"openai\"\n",
        )?;
        write_rollout_with_events(&codex, "paginated-window", &[])?;
        let (reports, counters) = crate::operation_metrics::measured(|| {
            batch_clone_for_current_provider_with_lock(
                codex.to_string_lossy().into_owned(),
                SwitchStrategy::Scatter,
                false,
                &family::FamilyLock::default(),
            )
        });
        assert!(reports?.iter().all(|report| report.ok));
        assert_eq!(counters.observation_windows, 0);
        fs::remove_dir_all(codex)?;
        Ok(())
    }

    #[test]
    fn provider_sync_targets_keep_the_planned_rollout_path() -> AppResult<()> {
        let codex = temp_codex_dir("cc-session-manager-provider-sync-target-test");
        fs::create_dir_all(&codex)?;
        let id = "planned-provider-session";
        write_rollout(&codex, id, "anthropic")?;

        let targets = list_mismatched_sessions(&codex, DEFAULT_PROVIDER)?;
        let expected = codex
            .join("sessions")
            .join("2026")
            .join("04")
            .join("22")
            .join(format!("rollout-{id}.jsonl"));
        fs::remove_dir_all(&codex).ok();

        assert_eq!(
            targets,
            vec![ProviderSyncTarget {
                session_id: id.to_string(),
                rollout_path: expected,
                is_paginated: false,
            }]
        );
        Ok(())
    }

    #[test]
    fn mismatched_scan_migrates_original_even_with_usable_target_branch() -> AppResult<()> {
        let codex = temp_codex_dir("cc-session-manager-usable-provider-clone-test");
        fs::create_dir_all(&codex)?;
        let source_rollout = codex.join("sessions/2026/04/24/rollout-provider-source.jsonl");
        let target_rollout = codex.join("sessions/2026/04/24/rollout-provider-target.jsonl");
        write_sync_rollout(&source_rollout, "provider-source", "custom", &[])?;
        write_sync_rollout(&target_rollout, "provider-target", DEFAULT_PROVIDER, &[])?;
        fs::write(
            paths::session_index_path(&codex),
            "{\"id\":\"provider-source\"}\n{\"id\":\"provider-target\"}\n",
        )?;
        save_two_branch_family(
            &codex,
            "provider-source",
            "custom",
            "sessions/2026/04/24/rollout-provider-source.jsonl",
            "provider-target",
            DEFAULT_PROVIDER,
            "sessions/2026/04/24/rollout-provider-target.jsonl",
        )?;
        let conn = create_minimal_state(&codex)?;
        conn.execute(
            "INSERT INTO threads (id, rollout_path, model_provider, source, archived)
             VALUES (?1, ?2, ?3, ?4, 0)",
            (
                "provider-source",
                source_rollout.to_string_lossy(),
                "custom",
                DEFAULT_THREAD_SOURCE,
            ),
        )?;
        conn.execute(
            "INSERT INTO threads (id, rollout_path, model_provider, source, archived)
             VALUES (?1, ?2, ?3, ?4, 0)",
            (
                "provider-target",
                target_rollout.to_string_lossy(),
                DEFAULT_PROVIDER,
                DEFAULT_THREAD_SOURCE,
            ),
        )?;

        assert_eq!(
            list_mismatched_session_ids(&codex, DEFAULT_PROVIDER)?,
            vec!["provider-source".to_string()],
            "原地迁移应保留所选原会话，而不是因已有目标服务商副本就跳过"
        );

        conn.execute(
            "UPDATE threads SET archived = 1 WHERE id = ?",
            ["provider-target"],
        )?;
        assert_eq!(
            list_mismatched_session_ids(&codex, DEFAULT_PROVIDER)?,
            vec!["provider-source".to_string()]
        );

        conn.execute(
            "UPDATE threads SET archived = 0, source = 'cc-session-manager' WHERE id = ?",
            ["provider-target"],
        )?;
        assert_eq!(
            list_mismatched_session_ids(&codex, DEFAULT_PROVIDER)?,
            vec!["provider-source".to_string()]
        );

        conn.execute(
            "UPDATE threads SET archived = 1 WHERE id = ?",
            ["provider-source"],
        )?;
        assert!(
            list_mismatched_session_ids(&codex, DEFAULT_PROVIDER)?.is_empty(),
            "手工归档的 active 分支不应被 provider 批量同步重新激活"
        );
        conn.execute(
            "UPDATE threads SET archived = 0 WHERE id = ?",
            ["provider-source"],
        )?;

        let mut store = family::load(&codex)?;
        let managed = store
            .families
            .get_mut("provider-source")
            .expect("provider family");
        let active_id = managed.active_id.clone();
        managed
            .chain
            .iter_mut()
            .find(|branch| branch.id == active_id)
            .expect("active branch")
            .status = BranchStatus::Archived;
        family::save(&codex, &store)?;
        assert!(list_mismatched_session_ids(&codex, DEFAULT_PROVIDER)?.is_empty());

        fs::remove_dir_all(&codex).ok();
        Ok(())
    }

    #[test]
    fn mismatched_scan_includes_hidden_source_rows_for_resync() -> AppResult<()> {
        let codex = temp_codex_dir("cc-session-manager-hidden-source-test");
        write_rollout(&codex, "hidden-source-session", DEFAULT_PROVIDER)?;
        let conn = create_minimal_state(&codex)?;
        conn.execute(
            "INSERT INTO threads (id, model_provider, source, archived) VALUES (?1, ?2, ?3, 0)",
            (
                "hidden-source-session",
                DEFAULT_PROVIDER,
                "cc-session-manager",
            ),
        )?;

        let targets = list_mismatched_session_ids(&codex, DEFAULT_PROVIDER)?;
        fs::remove_dir_all(&codex).ok();

        assert_eq!(targets, vec!["hidden-source-session".to_string()]);
        Ok(())
    }

    #[test]
    fn diagnostics_read_only_headers_while_desktop_and_wal_writer_are_running() -> AppResult<()> {
        let codex = temp_codex_dir("cc-session-manager-live-diagnostic-headers-test");
        write_rollout(&codex, "live-session", "custom")?;
        write_rollout_in(&codex, "archived_sessions", "archived-session", "custom")?;
        for path in family::scan_rollouts(&codex)?
            .into_iter()
            .chain(family::scan_archived_rollouts(&codex)?)
        {
            append_unfinished_rollout_body(&path)?;
        }
        write_index_line(&codex, "live-session")?;
        write_global_state(&codex, serde_json::json!({"local-projects": {}}))?;
        let global_path = paths::codex_global_state_json_path(&codex);
        let global_before = fs::read(&global_path)?;
        let index_before = fs::read(paths::session_index_path(&codex))?;
        let state = create_minimal_state(&codex)?;
        state.pragma_update(None, "journal_mode", "WAL")?;
        for (id, archived) in [("live-session", 0), ("archived-session", 1)] {
            state.execute(
                "INSERT INTO threads (id, model_provider, source, archived) VALUES (?1, 'custom', 'cli', ?2)",
                (id, archived),
            )?;
        }
        state.execute_batch("BEGIN IMMEDIATE; UPDATE threads SET model_provider = 'pending';")?;
        let _desktop = crate::codex_projects::DesktopTestProbeGuard::running();

        let report = diagnose_codex_state(codex.to_string_lossy().into_owned())?;

        assert_eq!(report.rollout_ids, vec!["live-session"]);
        assert_eq!(report.archived_rollout_count, 1);
        assert_eq!(report.threads_active_count, 1);
        assert_eq!(report.threads_archived_count, 1);
        assert_eq!(report.provider_mismatched_families, 1);
        assert!(report.missing_in_index.is_empty());
        assert!(report.orphan_in_index.is_empty());
        assert!(report.orphan_in_threads.is_empty());
        assert_eq!(fs::read(&global_path)?, global_before);
        assert_eq!(fs::read(paths::session_index_path(&codex))?, index_before);
        state.execute_batch("ROLLBACK")?;
        assert_eq!(
            state.query_row(
                "SELECT COUNT(*) FROM threads WHERE model_provider = 'custom'",
                [],
                |r| r.get::<_, u32>(0)
            )?,
            2
        );
        drop(state);
        fs::remove_dir_all(&codex).ok();
        Ok(())
    }

    fn append_unfinished_rollout_body(path: &Path) -> AppResult<()> {
        let mut file = fs::OpenOptions::new().append(true).open(path)?;
        file.write_all(&vec![b'x'; 256 * 1024])?;
        // 模拟 Codex 正在追加正文时尚未写完的 UTF-8 字符；身份诊断不应读到这里。
        file.write_all(&[0xe4])?;
        Ok(())
    }

    #[test]
    fn prune_preview_reads_only_headers_of_active_and_archived_rollouts() -> AppResult<()> {
        let codex = temp_codex_dir("cc-session-manager-prune-header-preview-test");
        write_rollout(&codex, "live-session", DEFAULT_PROVIDER)?;
        write_rollout_in(
            &codex,
            "archived_sessions",
            "archived-session",
            DEFAULT_PROVIDER,
        )?;
        for path in family::scan_rollouts(&codex)?
            .into_iter()
            .chain(family::scan_archived_rollouts(&codex)?)
        {
            append_unfinished_rollout_body(&path)?;
        }
        write_index_line(&codex, "live-session")?;
        let state = create_minimal_state(&codex)?;
        state.execute_batch(
            "INSERT INTO threads (id) VALUES ('live-session'), ('archived-session');",
        )?;
        let report = prune_orphan_entries(
            codex.to_string_lossy().into_owned(),
            true,
            true,
            true,
            true,
            true,
        )?;
        assert_eq!(report.index_removed, 0);
        assert_eq!(report.threads_removed, 0);
        drop(state);
        fs::remove_dir_all(&codex).ok();
        Ok(())
    }

    #[test]
    fn backfill_preview_reads_only_archived_rollout_headers() -> AppResult<()> {
        let codex = temp_codex_dir("cc-session-manager-backfill-header-preview-test");
        write_rollout_in(
            &codex,
            "archived_sessions",
            "archived-session",
            DEFAULT_PROVIDER,
        )?;
        for path in family::scan_archived_rollouts(&codex)? {
            append_unfinished_rollout_body(&path)?;
        }
        let report = backfill_archive_origins(codex.to_string_lossy().into_owned(), true)?;
        assert_eq!(report.scanned, 1);
        assert_eq!(report.unknown_marked, 1);
        assert!(crate::archive_ledger::load(&codex)?.entries.is_empty());
        fs::remove_dir_all(&codex).ok();
        Ok(())
    }

    #[test]
    fn diagnostics_do_not_treat_archived_rollouts_as_orphan_threads() -> AppResult<()> {
        let codex = temp_codex_dir("cc-session-manager-archived-test");
        write_rollout_in(
            &codex,
            "archived_sessions",
            "archived-session",
            DEFAULT_PROVIDER,
        )?;
        let conn = create_minimal_state(&codex)?;
        conn.execute(
            "INSERT INTO threads (id, model_provider, source, archived) VALUES (?1, ?2, ?3, 1)",
            ("archived-session", DEFAULT_PROVIDER, DEFAULT_THREAD_SOURCE),
        )?;

        let diag = diagnose_codex_state(codex.to_string_lossy().into_owned())?;
        let prune = prune_orphan_entries(
            codex.to_string_lossy().into_owned(),
            false,
            true,
            false,
            false,
            true,
        )?;
        fs::remove_dir_all(&codex).ok();

        assert_eq!(diag.archived_rollout_count, 1);
        assert_eq!(diag.threads_count, 1);
        assert_eq!(diag.threads_active_count, 0);
        assert_eq!(diag.threads_archived_count, 1);
        assert!(diag.orphan_in_threads.is_empty());
        assert_eq!(prune.threads_removed, 0);
        Ok(())
    }

    #[test]
    fn pruning_orphan_threads_clears_desktop_project_state() -> AppResult<()> {
        let codex = temp_codex_dir("cc-session-manager-prune-project-state-test");
        let conn = create_minimal_state(&codex)?;
        conn.execute(
            "INSERT INTO threads (id, model_provider, source, archived) VALUES (?1, ?2, ?3, 0)",
            ("ghost-thread", DEFAULT_PROVIDER, DEFAULT_THREAD_SOURCE),
        )?;
        drop(conn);
        write_global_state(
            &codex,
            serde_json::json!({
                "local-projects": {},
                "thread-project-assignments": {
                    "ghost-thread": {
                        "projectKind": "local",
                        "projectId": "ghost-project",
                        "cwd": r"F:\ghost",
                        "pendingCoreUpdate": false
                    }
                },
                "projectless-thread-ids": ["ghost-thread"],
                "thread-workspace-root-hints": {"ghost-thread": r"F:\ghost"},
                "thread-writable-roots": {"ghost-thread": [r"F:\ghost"]},
                "electron-persisted-atom-state": {
                    "thread-workspace-state-v1:ghost-thread": {"pending": {"cwd": r"F:\ghost"}}
                }
            }),
        )?;

        let report = prune_orphan_entries(
            codex.to_string_lossy().into_owned(),
            false,
            true,
            false,
            false,
            false,
        )?;

        assert_eq!(report.threads_removed, 1);
        assert!(thread_project_assignment(&codex, "ghost-thread")?.is_none());
        let global: Value =
            serde_json::from_slice(&fs::read(paths::codex_global_state_json_path(&codex))?)?;
        assert!(!global["projectless-thread-ids"]
            .as_array()
            .is_some_and(|ids| ids.iter().any(|id| id == "ghost-thread")));
        assert_eq!(
            global["thread-workspace-root-hints"]["ghost-thread"],
            r"F:\ghost"
        );
        assert_eq!(
            global["thread-writable-roots"]["ghost-thread"],
            serde_json::json!([r"F:\ghost"])
        );
        assert!(
            global["electron-persisted-atom-state"]["thread-workspace-state-v1:ghost-thread"]
                .is_object()
        );

        fs::remove_dir_all(&codex).ok();
        Ok(())
    }

    #[test]
    fn pruning_orphan_threads_while_desktop_runs_defers_project_cleanup() -> AppResult<()> {
        let codex = temp_codex_dir("cc-session-manager-prune-running-desktop-test");
        let orphan_id = "running-desktop-ghost-thread";
        let conn = create_minimal_state(&codex)?;
        conn.execute(
            "INSERT INTO threads (id, model_provider, source, archived) VALUES (?1, ?2, ?3, 0)",
            (orphan_id, DEFAULT_PROVIDER, DEFAULT_THREAD_SOURCE),
        )?;
        drop(conn);
        write_global_state(
            &codex,
            serde_json::json!({
                "local-projects": {},
                "thread-project-assignments": {
                    orphan_id: {
                        "projectKind": "local",
                        "projectId": "ghost-project",
                        "cwd": r"F:\ghost",
                        "pendingCoreUpdate": false
                    }
                },
                "projectless-thread-ids": []
            }),
        )?;
        let global_state_path = paths::codex_global_state_json_path(&codex);
        let global_state_before = fs::read(&global_state_path)?;
        let _desktop = crate::codex_projects::DesktopTestProbeGuard::running();

        let report = prune_orphan_entries(
            codex.to_string_lossy().into_owned(),
            false,
            true,
            false,
            false,
            false,
        )?;

        assert_eq!(report.threads_removed, 1);
        assert!(report.desktop_restart_required);
        assert_eq!(fs::read(&global_state_path)?, global_state_before);
        let state = state_db::open_ro(&codex)?;
        let remaining: i64 = state.query_row(
            "SELECT COUNT(*) FROM threads WHERE id = ?",
            [orphan_id],
            |row| row.get(0),
        )?;
        assert_eq!(remaining, 0);

        drop(state);
        fs::remove_dir_all(&codex).ok();
        Ok(())
    }

    #[test]
    fn diagnosing_counts_orphan_subagents_when_parent_chain_is_gone() -> AppResult<()> {
        let codex = temp_codex_dir("cc-session-manager-orphan-subagent-diag-test");
        let parent = "orphan-parent";
        let child = "orphan-child";
        let grandchild = "orphan-grandchild";
        let live_parent = "live-parent";
        let live_child = "live-child";
        write_rollout(&codex, child, DEFAULT_PROVIDER)?;
        write_rollout(&codex, grandchild, DEFAULT_PROVIDER)?;
        write_rollout(&codex, live_child, DEFAULT_PROVIDER)?;
        let conn = create_minimal_state(&codex)?;
        for id in [child, grandchild, live_parent, live_child] {
            conn.execute(
                "INSERT INTO threads (id, model_provider, source, archived) VALUES (?1, ?2, ?3, 0)",
                (id, DEFAULT_PROVIDER, DEFAULT_THREAD_SOURCE),
            )?;
        }
        conn.execute(
            "CREATE TABLE thread_spawn_edges (
                parent_thread_id TEXT NOT NULL,
                child_thread_id TEXT NOT NULL PRIMARY KEY,
                status TEXT NOT NULL
            )",
            [],
        )?;
        conn.execute(
            "INSERT INTO thread_spawn_edges (parent_thread_id, child_thread_id, status) VALUES (?1, ?2, 'open')",
            (parent, child),
        )?;
        conn.execute(
            "INSERT INTO thread_spawn_edges (parent_thread_id, child_thread_id, status) VALUES (?1, ?2, 'open')",
            (child, grandchild),
        )?;
        conn.execute(
            "INSERT INTO thread_spawn_edges (parent_thread_id, child_thread_id, status) VALUES (?1, ?2, 'open')",
            (live_parent, live_child),
        )?;
        drop(conn);

        let diag = diagnose_codex_state(codex.to_string_lossy().into_owned())?;
        fs::remove_dir_all(&codex).ok();

        // child/grandchild 的父链都触不到存活父 → 孤儿；live_child 有存活父 → 不是
        assert_eq!(diag.orphan_subagent_count, 2);
        assert_eq!(
            diag.orphan_subagent_ids,
            vec![child.to_string(), grandchild.to_string()]
        );
        Ok(())
    }

    #[test]
    fn diagnosing_preserves_subagents_when_the_parent_rollout_still_exists() -> AppResult<()> {
        let codex = temp_codex_dir("cc-session-manager-live-rollout-parent-diag-test");
        let parent = "rollout-only-parent";
        let child = "rollout-parent-child";
        let grandchild = "rollout-parent-grandchild";
        for id in [parent, child, grandchild] {
            write_rollout(&codex, id, DEFAULT_PROVIDER)?;
        }
        let conn = create_minimal_state(&codex)?;
        for id in [child, grandchild] {
            conn.execute(
                "INSERT INTO threads (id, model_provider, source, archived) VALUES (?1, ?2, ?3, 0)",
                (id, DEFAULT_PROVIDER, DEFAULT_THREAD_SOURCE),
            )?;
        }
        conn.execute(
            "CREATE TABLE thread_spawn_edges (
                parent_thread_id TEXT NOT NULL,
                child_thread_id TEXT NOT NULL PRIMARY KEY,
                status TEXT NOT NULL
            )",
            [],
        )?;
        conn.execute(
            "INSERT INTO thread_spawn_edges (parent_thread_id, child_thread_id, status) VALUES (?1, ?2, 'open')",
            (parent, child),
        )?;
        conn.execute(
            "INSERT INTO thread_spawn_edges (parent_thread_id, child_thread_id, status) VALUES (?1, ?2, 'open')",
            (child, grandchild),
        )?;
        drop(conn);

        let report = diagnose_codex_state(codex.to_string_lossy().into_owned())?;

        assert_eq!(report.orphan_subagent_count, 0);
        assert!(report.orphan_subagent_ids.is_empty());
        fs::remove_dir_all(&codex).ok();
        Ok(())
    }

    #[test]
    fn pruning_preserves_subagents_when_the_parent_rollout_still_exists() -> AppResult<()> {
        let codex = temp_codex_dir("cc-session-manager-live-rollout-parent-prune-test");
        let parent = "prune-rollout-only-parent";
        let child = "prune-rollout-parent-child";
        for id in [parent, child] {
            write_rollout(&codex, id, DEFAULT_PROVIDER)?;
        }
        let conn = create_minimal_state(&codex)?;
        conn.execute(
            "INSERT INTO threads (id, model_provider, source, archived) VALUES (?1, ?2, ?3, 0)",
            (child, DEFAULT_PROVIDER, DEFAULT_THREAD_SOURCE),
        )?;
        conn.execute(
            "CREATE TABLE thread_spawn_edges (
                parent_thread_id TEXT NOT NULL,
                child_thread_id TEXT NOT NULL PRIMARY KEY,
                status TEXT NOT NULL
            )",
            [],
        )?;
        conn.execute(
            "INSERT INTO thread_spawn_edges (parent_thread_id, child_thread_id, status) VALUES (?1, ?2, 'open')",
            (parent, child),
        )?;
        drop(conn);

        let report = prune_orphan_entries(
            codex.to_string_lossy().into_owned(),
            false,
            false,
            false,
            true,
            false,
        )?;

        assert_eq!(report.subagents_removed, 0);
        assert_eq!(family::scan_rollouts(&codex)?.len(), 2);
        let state = state_db::open_ro(&codex)?;
        let child_rows: i64 = state.query_row(
            "SELECT COUNT(*) FROM threads WHERE id = ?",
            [child],
            |row| row.get(0),
        )?;
        assert_eq!(child_rows, 1);
        drop(state);
        fs::remove_dir_all(&codex).ok();
        Ok(())
    }

    #[test]
    fn pruning_orphan_subagents_removes_threads_rollouts_and_edges() -> AppResult<()> {
        let codex = temp_codex_dir("cc-session-manager-prune-subagent-test");
        let parent = "prune-sub-parent";
        let child = "prune-sub-child";
        let grandchild = "prune-sub-grandchild";
        write_rollout(&codex, child, DEFAULT_PROVIDER)?;
        write_rollout(&codex, grandchild, DEFAULT_PROVIDER)?;
        let conn = create_minimal_state(&codex)?;
        for id in [child, grandchild] {
            conn.execute(
                "INSERT INTO threads (id, model_provider, source, archived) VALUES (?1, ?2, ?3, 0)",
                (id, DEFAULT_PROVIDER, DEFAULT_THREAD_SOURCE),
            )?;
        }
        conn.execute(
            "CREATE TABLE thread_spawn_edges (
                parent_thread_id TEXT NOT NULL,
                child_thread_id TEXT NOT NULL PRIMARY KEY,
                status TEXT NOT NULL
            )",
            [],
        )?;
        conn.execute(
            "INSERT INTO thread_spawn_edges (parent_thread_id, child_thread_id, status) VALUES (?1, ?2, 'open')",
            (parent, child),
        )?;
        conn.execute(
            "INSERT INTO thread_spawn_edges (parent_thread_id, child_thread_id, status) VALUES (?1, ?2, 'open')",
            (child, grandchild),
        )?;
        drop(conn);

        let report = prune_orphan_entries(
            codex.to_string_lossy().into_owned(),
            false,
            false,
            false,
            true,
            false,
        )?;
        assert_eq!(report.subagents_removed, 2);

        let state = state_db::open_ro(&codex)?;
        let remaining: Vec<String> = state
            .prepare("SELECT id FROM threads")?
            .query_map([], |row| row.get(0))?
            .collect::<Result<Vec<_>, _>>()?;
        assert!(remaining.is_empty(), "threads 行应全部删除: {remaining:?}");
        let edges: Vec<String> = state
            .prepare("SELECT child_thread_id FROM thread_spawn_edges")?
            .query_map([], |row| row.get(0))?
            .collect::<Result<Vec<_>, _>>()?;
        assert!(edges.is_empty(), "子代理关系边应全部删除: {edges:?}");
        drop(state);
        assert!(
            family::scan_rollouts(&codex)?.is_empty(),
            "孤儿 rollout 文件应被删除"
        );
        fs::remove_dir_all(&codex).ok();
        Ok(())
    }

    #[test]
    fn prune_rejects_broken_project_state_before_any_core_write() -> AppResult<()> {
        let codex = temp_codex_dir("cc-session-manager-prune-broken-project-state-test");
        let live_id = "live-thread";
        let orphan_id = "orphan-thread";
        write_rollout(&codex, live_id, DEFAULT_PROVIDER)?;
        let rollout = family::scan_rollouts(&codex)?
            .into_iter()
            .next()
            .expect("live rollout");
        let conn = create_minimal_state(&codex)?;
        conn.execute(
            "INSERT INTO threads (id, model_provider, source, archived) VALUES (?1, ?2, ?3, 0)",
            (live_id, DEFAULT_PROVIDER, DEFAULT_THREAD_SOURCE),
        )?;
        conn.execute(
            "INSERT INTO threads (id, model_provider, source, archived) VALUES (?1, ?2, ?3, 0)",
            (orphan_id, DEFAULT_PROVIDER, DEFAULT_THREAD_SOURCE),
        )?;
        drop(conn);
        fs::write(
            paths::session_index_path(&codex),
            format!("{{\"id\":\"{live_id}\"}}\n{{\"id\":\"{orphan_id}\"}}\n"),
        )?;
        let global_state_path = paths::codex_global_state_json_path(&codex);
        fs::write(&global_state_path, "{broken global state")?;

        let rollout_before = fs::read(&rollout)?;
        let state_path = paths::state_db_path(&codex)?;
        let state_before = fs::read(&state_path)?;
        let index_path = paths::session_index_path(&codex);
        let index_before = fs::read(&index_path)?;
        let global_before = fs::read(&global_state_path)?;

        let error = prune_orphan_entries(
            codex.to_string_lossy().into_owned(),
            true,
            true,
            false,
            false,
            false,
        )
        .expect_err("broken project state must abort before pruning Core data");

        assert!(error.to_string().contains("全局状态 JSON 损坏"), "{error}");
        assert_eq!(fs::read(&rollout)?, rollout_before);
        assert_eq!(fs::read(&state_path)?, state_before);
        assert_eq!(fs::read(&index_path)?, index_before);
        assert_eq!(fs::read(&global_state_path)?, global_before);
        let state = state_db::open_ro(&codex)?;
        let ids = state
            .prepare("SELECT id FROM threads ORDER BY id")?
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        assert_eq!(ids, vec![live_id.to_string(), orphan_id.to_string()]);
        drop(state);

        fs::remove_dir_all(&codex).ok();
        Ok(())
    }

    #[test]
    fn prune_compensates_family_index_threads_and_project_state_after_late_failure() -> AppResult<()>
    {
        let codex = temp_codex_dir("cc-session-manager-prune-compensation-test");
        let live_id = "prune-live";
        let orphan_id = "prune-orphan";
        write_rollout(&codex, live_id, DEFAULT_PROVIDER)?;
        save_two_branch_family(
            &codex,
            live_id,
            DEFAULT_PROVIDER,
            "sessions/2026/04/22/rollout-prune-live.jsonl",
            orphan_id,
            "custom",
            "archived_sessions/rollout-prune-orphan.jsonl",
        )?;
        let conn = create_minimal_state(&codex)?;
        for id in [live_id, orphan_id] {
            conn.execute(
                "INSERT INTO threads (id, model_provider, source, archived) VALUES (?1, ?2, ?3, 0)",
                (id, DEFAULT_PROVIDER, DEFAULT_THREAD_SOURCE),
            )?;
        }
        drop(conn);
        fs::write(
            paths::session_index_path(&codex),
            format!("{{\"id\":\"{live_id}\"}}\n{{\"id\":\"{orphan_id}\"}}\n"),
        )?;
        write_global_state(
            &codex,
            serde_json::json!({
                "thread-project-assignments": {
                    (orphan_id): {
                        "projectKind": "local",
                        "projectId": "prune-project",
                        "cwd": r"F:\prune",
                        "pendingCoreUpdate": false
                    }
                }
            }),
        )?;

        let family_path = paths::family_store_path(&codex);
        let index_path = paths::session_index_path(&codex);
        let global_path = paths::codex_global_state_json_path(&codex);
        let family_before = fs::read(&family_path)?;
        let index_before = fs::read(&index_path)?;
        let global_before = fs::read(&global_path)?;
        let _fault = RepairTestFaultGuard::error("prune_after_project_state");

        let error = prune_orphan_entries_with_lock(
            codex.to_string_lossy().into_owned(),
            true,
            true,
            true,
            false,
            false,
            &family::FamilyLock::default(),
        )
        .expect_err("late prune failure must compensate every store");

        assert!(error.to_string().contains("测试故障注入"), "{error}");
        assert_eq!(fs::read(&family_path)?, family_before);
        assert_eq!(fs::read(&index_path)?, index_before);
        assert_eq!(fs::read(&global_path)?, global_before);
        let state = state_db::open_ro(&codex)?;
        let ids = state
            .prepare("SELECT id FROM threads ORDER BY id")?
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        assert_eq!(ids, vec![live_id.to_string(), orphan_id.to_string()]);
        drop(state);

        fs::remove_dir_all(&codex).ok();
        Ok(())
    }

    #[test]
    fn backfill_archive_origins_classifies_mixed_legacy_archives() -> AppResult<()> {
        let codex = temp_codex_dir("cc-session-manager-backfill-origins-test");
        fs::create_dir_all(&codex)?;

        // 构造四类存量归档 + 一条已有 ledger 记录 + 一个子代理归档：
        // - orphan：无 family 分支记录 → 应推断 Unknown
        // - fork：family 分支 note 含 forked_from: 前缀 → 应推断 Fork
        // - sync：family 分支 archive_origin=ProviderSync → 应保留原值
        // - clone：family 分支 note 含 cloned_from: 前缀（旧版 provider_sync
        //   克隆，archive_origin 字段缺失）→ 应推断 ProviderSync
        // - known：ledger 已有 Manual 记录 → 应跳过（skipped_existing）
        // - subagent：source 为 subagent JSON → 静默跳过，不写 ledger
        let orphan_id = "backfill-orphan";
        let fork_id = "backfill-fork";
        let sync_id = "backfill-sync";
        let clone_id = "backfill-clone";
        let known_id = "backfill-known";
        let sub_id = "backfill-subagent";
        for id in [orphan_id, fork_id, sync_id, clone_id, known_id] {
            write_rollout_in(&codex, "archived_sessions", id, DEFAULT_PROVIDER)?;
        }
        write_rollout_with_source(
            &codex,
            "archived_sessions",
            sub_id,
            DEFAULT_PROVIDER,
            "{\"subagent\":{\"thread_spawn\":{\"parent_thread_id\":\"backfill-fork\",\"depth\":1,\"agent_path\":\"/orchestrator\"}}}",
        )?;

        let family = Family {
            family_id: "backfill-family".to_string(),
            root_id: fork_id.to_string(),
            title: "backfill family".to_string(),
            chain: vec![
                FamilyBranch {
                    id: fork_id.to_string(),
                    provider: DEFAULT_PROVIDER.to_string(),
                    created_at: "2026-04-22T00:00:00Z".to_string(),
                    status: BranchStatus::Archived,
                    rollout_relpath: format!(
                        "archived_sessions/2026/04/22/rollout-{fork_id}.jsonl"
                    ),
                    sha256: None,
                    line_count: None,
                    note: Some("forked_from:some-origin@line:0".to_string()),
                    archive_origin: None,
                },
                FamilyBranch {
                    id: sync_id.to_string(),
                    provider: "custom".to_string(),
                    created_at: "2026-04-22T00:00:00Z".to_string(),
                    status: BranchStatus::Archived,
                    rollout_relpath: format!(
                        "archived_sessions/2026/04/22/rollout-{sync_id}.jsonl"
                    ),
                    sha256: None,
                    line_count: None,
                    note: None,
                    archive_origin: Some(ArchiveOrigin::ProviderSync),
                },
                FamilyBranch {
                    id: clone_id.to_string(),
                    provider: "custom".to_string(),
                    created_at: "2026-04-22T00:00:00Z".to_string(),
                    status: BranchStatus::Archived,
                    rollout_relpath: format!(
                        "archived_sessions/2026/04/22/rollout-{clone_id}.jsonl"
                    ),
                    sha256: None,
                    line_count: None,
                    // 旧版 provider_sync 克隆：无 archive_origin 字段，只有 cloned_from note
                    note: Some("cloned_from:backfill-fork@line:0".to_string()),
                    archive_origin: None,
                },
            ],
            active_id: fork_id.to_string(),
            updated_at: "2026-04-22T00:00:00Z".to_string(),
        };
        let mut families = BTreeMap::new();
        families.insert("backfill-family".to_string(), family);
        let mut index = BTreeMap::new();
        index.insert(fork_id.to_string(), "backfill-family".to_string());
        index.insert(sync_id.to_string(), "backfill-family".to_string());
        index.insert(clone_id.to_string(), "backfill-family".to_string());
        family::save(
            &codex,
            &FamilyStore {
                version: 1,
                families,
                index,
            },
        )?;
        crate::archive_ledger::record(
            &codex,
            known_id,
            ArchiveOrigin::Manual,
            Some(1_700_000_000),
            Some(format!(
                "archived_sessions/2026/04/22/rollout-{known_id}.jsonl"
            )),
            None,
        )?;

        // dry_run：只统计不写盘，孤儿记录不得落入 ledger。
        let dry = backfill_archive_origins(codex.to_string_lossy().into_owned(), true)?;
        assert!(dry.dry_run);
        assert_eq!(dry.scanned, 6);
        assert_eq!(dry.skipped_existing, 1);
        assert_eq!(dry.fork_marked, 1);
        assert_eq!(dry.provider_sync_marked, 2);
        assert_eq!(dry.unknown_marked, 1);
        assert_eq!(
            crate::archive_ledger::origin_for(&codex, orphan_id),
            None,
            "dry_run 不得写盘"
        );

        // apply：写盘后 ledger 内容正确，已有记录不被覆盖。
        let applied = backfill_archive_origins(codex.to_string_lossy().into_owned(), false)?;
        assert!(!applied.dry_run);
        assert_eq!(applied.unknown_marked, 1);
        assert_eq!(
            crate::archive_ledger::origin_for(&codex, orphan_id),
            Some(ArchiveOrigin::Unknown)
        );
        assert_eq!(
            crate::archive_ledger::origin_for(&codex, fork_id),
            Some(ArchiveOrigin::Fork)
        );
        assert_eq!(
            crate::archive_ledger::origin_for(&codex, sync_id),
            Some(ArchiveOrigin::ProviderSync)
        );
        assert_eq!(
            crate::archive_ledger::origin_for(&codex, clone_id),
            Some(ArchiveOrigin::ProviderSync),
            "旧版 provider_sync 克隆（cloned_from note、无 archive_origin）应推断为 ProviderSync"
        );
        assert_eq!(
            crate::archive_ledger::origin_for(&codex, known_id),
            Some(ArchiveOrigin::Manual)
        );
        assert_eq!(
            crate::archive_ledger::origin_for(&codex, sub_id),
            None,
            "子代理归档不得写入 ledger"
        );

        fs::remove_dir_all(&codex).ok();
        Ok(())
    }

    #[test]
    fn backfill_prefers_an_explicit_origin_over_a_legacy_fork_note() {
        let session_id = "explicit-provider-sync";
        let family = Family {
            family_id: "explicit-origin-family".to_string(),
            root_id: session_id.to_string(),
            title: "explicit origin".to_string(),
            chain: vec![FamilyBranch {
                id: session_id.to_string(),
                provider: DEFAULT_PROVIDER.to_string(),
                created_at: "2026-04-22T00:00:00Z".to_string(),
                status: BranchStatus::Archived,
                rollout_relpath: format!("archived_sessions/rollout-{session_id}.jsonl"),
                sha256: None,
                line_count: None,
                note: Some("forked_from:legacy-source@line:1".to_string()),
                archive_origin: Some(ArchiveOrigin::ProviderSync),
            }],
            active_id: session_id.to_string(),
            updated_at: "2026-04-22T00:00:00Z".to_string(),
        };
        let store = FamilyStore {
            version: 1,
            families: BTreeMap::from([(family.family_id.clone(), family)]),
            index: BTreeMap::from([(session_id.to_string(), "explicit-origin-family".to_string())]),
        };

        assert_eq!(
            infer_backfill_origin(&store, session_id),
            ArchiveOrigin::ProviderSync
        );
    }

    #[test]
    fn backfill_recovers_a_corrupt_ledger_and_preserves_its_bytes() -> AppResult<()> {
        let codex = temp_codex_dir("cc-session-manager-corrupt-ledger-backfill-test");
        let session_id = "corrupt-ledger-archive";
        write_rollout_in(&codex, "archived_sessions", session_id, DEFAULT_PROVIDER)?;
        let ledger_path = paths::archive_ledger_path(&codex);
        let corrupt = b"{not-json";
        fs::write(&ledger_path, corrupt)?;

        let preview = backfill_archive_origins(codex.to_string_lossy().into_owned(), true)?;
        assert_eq!(preview.unknown_marked, 1);
        assert_eq!(fs::read(&ledger_path)?, corrupt);

        let report = backfill_archive_origins(codex.to_string_lossy().into_owned(), false)?;
        assert_eq!(report.unknown_marked, 1);
        assert_eq!(
            crate::archive_ledger::origin_for(&codex, session_id),
            Some(ArchiveOrigin::Unknown)
        );
        let preserved = fs::read_dir(&codex)?
            .filter_map(Result::ok)
            .find(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("archive_ledger.json.corrupt-")
            })
            .expect("corrupt ledger backup should be preserved");
        assert_eq!(fs::read(preserved.path())?, corrupt);
        fs::remove_dir_all(&codex).ok();
        Ok(())
    }

    #[test]
    fn prune_keeps_core_cleanup_when_desktop_starts_after_preflight() -> AppResult<()> {
        let codex = temp_codex_dir("cc-session-manager-prune-desktop-race-test");
        let live_id = "prune-race-live";
        let orphan_id = "prune-race-orphan";
        write_rollout(&codex, live_id, DEFAULT_PROVIDER)?;
        let conn = create_minimal_state(&codex)?;
        for id in [live_id, orphan_id] {
            conn.execute(
                "INSERT INTO threads (id, model_provider, source, archived) VALUES (?1, ?2, ?3, 0)",
                (id, DEFAULT_PROVIDER, DEFAULT_THREAD_SOURCE),
            )?;
        }
        drop(conn);
        fs::write(
            paths::session_index_path(&codex),
            format!("{{\"id\":\"{live_id}\"}}\n{{\"id\":\"{orphan_id}\"}}\n"),
        )?;
        write_global_state(
            &codex,
            serde_json::json!({
                "thread-project-assignments": {(orphan_id): {}},
                "projectless-thread-ids": []
            }),
        )?;
        let index_path = paths::session_index_path(&codex);
        let global_path = paths::codex_global_state_json_path(&codex);
        let index_before = fs::read(&index_path)?;
        let global_before = fs::read(&global_path)?;
        // First probe is the business preflight; the second is the guarded state mutation.
        let _desktop = crate::codex_projects::DesktopTestProbeGuard::running_after_not_running(1);

        let report = prune_orphan_entries_with_lock(
            codex.to_string_lossy().into_owned(),
            true,
            true,
            false,
            false,
            false,
            &family::FamilyLock::default(),
        )?;

        assert!(report.desktop_restart_required);
        assert_eq!(report.threads_removed, 1);
        assert_ne!(fs::read(&index_path)?, index_before);
        assert!(!fs::read_to_string(&index_path)?.contains(orphan_id));
        assert_eq!(fs::read(&global_path)?, global_before);
        let state = state_db::open_ro(&codex)?;
        let ids = state
            .prepare("SELECT id FROM threads ORDER BY id")?
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        assert_eq!(ids, vec![live_id.to_string()]);
        drop(state);

        fs::remove_dir_all(&codex).ok();
        Ok(())
    }

    #[test]
    fn prune_compensates_core_when_project_state_cas_retries_are_exhausted() -> AppResult<()> {
        let codex = temp_codex_dir("cc-session-manager-prune-cas-compensation-test");
        let live_id = "prune-cas-live";
        let orphan_id = "prune-cas-orphan";
        write_rollout(&codex, live_id, DEFAULT_PROVIDER)?;
        let conn = create_minimal_state(&codex)?;
        for id in [live_id, orphan_id] {
            conn.execute(
                "INSERT INTO threads (id, model_provider, source, archived) VALUES (?1, ?2, ?3, 0)",
                (id, DEFAULT_PROVIDER, DEFAULT_THREAD_SOURCE),
            )?;
        }
        drop(conn);
        let index_path = paths::session_index_path(&codex);
        fs::write(
            &index_path,
            format!("{{\"id\":\"{live_id}\"}}\n{{\"id\":\"{orphan_id}\"}}\n"),
        )?;
        write_global_state(
            &codex,
            serde_json::json!({"thread-project-assignments": {(orphan_id): {}}}),
        )?;
        let index_before = fs::read(&index_path)?;
        let _conflict = crate::codex_projects::StateWriteConflictTestGuard::all_attempts();

        let error = prune_orphan_entries_with_lock(
            codex.to_string_lossy().into_owned(),
            true,
            true,
            false,
            false,
            false,
            &family::FamilyLock::default(),
        )
        .expect_err("exhausted project-state CAS retries must compensate Core changes");

        assert!(error.to_string().contains("发生变化"), "{error}");
        assert_eq!(fs::read(&index_path)?, index_before);
        let state = state_db::open_ro(&codex)?;
        let ids = state
            .prepare("SELECT id FROM threads ORDER BY id")?
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        assert_eq!(ids, vec![live_id.to_string(), orphan_id.to_string()]);
        drop(state);
        let global: Value =
            serde_json::from_slice(&fs::read(paths::codex_global_state_json_path(&codex))?)?;
        assert_eq!(global["test-concurrent-write"], 3);
        assert!(global["thread-project-assignments"][orphan_id].is_object());

        fs::remove_dir_all(&codex).ok();
        Ok(())
    }

    #[test]
    fn prune_family_orphans_removes_fully_missing_families() -> AppResult<()> {
        let codex = temp_codex_dir("cc-session-manager-prune-missing-family-test");
        fs::create_dir_all(&codex)?;
        save_two_branch_family(
            &codex,
            "missing-active",
            DEFAULT_PROVIDER,
            "sessions/2026/04/24/rollout-missing-active.jsonl",
            "missing-history",
            "custom",
            "archived_sessions/rollout-missing-history.jsonl",
        )?;

        let report = prune_orphan_entries_with_lock(
            codex.to_string_lossy().into_owned(),
            false,
            false,
            true,
            false,
            false,
            &family::FamilyLock::default(),
        )?;
        let store = family::load(&codex)?;

        assert_eq!(report.families_removed, 1);
        assert_eq!(report.family_branches_removed, 0);
        assert!(report.families_skipped.is_empty());
        assert!(store.families.is_empty());
        assert!(store.index.is_empty());
        fs::remove_dir_all(&codex).ok();
        Ok(())
    }

    #[test]
    fn prune_family_orphans_removes_missing_non_active_branches_and_honors_dry_run() -> AppResult<()>
    {
        let codex = temp_codex_dir("cc-session-manager-prune-missing-branch-test");
        write_rollout(&codex, "active-branch", DEFAULT_PROVIDER)?;
        save_two_branch_family(
            &codex,
            "active-branch",
            DEFAULT_PROVIDER,
            "sessions/2026/04/22/rollout-active-branch.jsonl",
            "missing-history",
            "custom",
            "archived_sessions/rollout-missing-history.jsonl",
        )?;
        let mut store = family::load(&codex)?;
        let family = store
            .families
            .get_mut("active-branch")
            .expect("family fixture");
        family.root_id = "missing-history".to_string();
        family.chain.swap(0, 1);
        family::save(&codex, &store)?;
        let before = serde_json::to_value(&store)?;
        let lock = family::FamilyLock::default();

        let preview = prune_orphan_entries_with_lock(
            codex.to_string_lossy().into_owned(),
            false,
            false,
            true,
            false,
            true,
            &lock,
        )?;
        assert_eq!(preview.family_branches_removed, 1);
        assert_eq!(serde_json::to_value(family::load(&codex)?)?, before);

        let report = prune_orphan_entries_with_lock(
            codex.to_string_lossy().into_owned(),
            false,
            false,
            true,
            false,
            false,
            &lock,
        )?;
        let store = family::load(&codex)?;
        let family = store
            .families
            .get("active-branch")
            .expect("surviving family");
        assert_eq!(report.family_branches_removed, 1);
        assert_eq!(report.families_removed, 0);
        assert_eq!(family.root_id, "active-branch");
        assert_eq!(family.active_id, "active-branch");
        assert_eq!(family.chain.len(), 1);
        assert!(!store.index.contains_key("missing-history"));
        fs::remove_dir_all(&codex).ok();
        Ok(())
    }

    #[test]
    fn prune_family_orphans_skips_family_when_missing_branch_lacks_index_entry() -> AppResult<()> {
        let codex = temp_codex_dir("cc-session-manager-prune-branch-index-gap-test");
        write_rollout(&codex, "active-branch", DEFAULT_PROVIDER)?;
        save_two_branch_family(
            &codex,
            "active-branch",
            DEFAULT_PROVIDER,
            "sessions/2026/04/22/rollout-active-branch.jsonl",
            "missing-history",
            "custom",
            "archived_sessions/rollout-missing-history.jsonl",
        )?;
        let mut store = family::load(&codex)?;
        store.index.remove("missing-history");
        family::save(&codex, &store)?;
        let before = serde_json::to_value(&store)?;

        let report = prune_orphan_entries_with_lock(
            codex.to_string_lossy().into_owned(),
            false,
            false,
            true,
            false,
            false,
            &family::FamilyLock::default(),
        )?;

        assert_eq!(report.family_branches_removed, 0);
        assert_eq!(report.families_removed, 0);
        assert_eq!(report.families_skipped, vec!["active-branch".to_string()]);
        assert_eq!(serde_json::to_value(family::load(&codex)?)?, before);
        fs::remove_dir_all(&codex).ok();
        Ok(())
    }

    #[test]
    fn prune_family_orphans_skips_families_sharing_a_duplicated_branch() -> AppResult<()> {
        let codex = temp_codex_dir("cc-session-manager-prune-cross-family-dup-test");
        write_rollout(&codex, "active-a", DEFAULT_PROVIDER)?;
        write_rollout(&codex, "active-b", DEFAULT_PROVIDER)?;
        let dup_branch = FamilyBranch {
            id: "dup-branch".to_string(),
            provider: "custom".to_string(),
            created_at: "2026-04-24T00:00:00Z".to_string(),
            status: BranchStatus::Archived,
            rollout_relpath: "archived_sessions/rollout-dup-branch.jsonl".to_string(),
            sha256: None,
            line_count: None,
            note: None,
            archive_origin: None,
        };
        let make_family = |family_id: &str, active_id: &str| Family {
            family_id: family_id.to_string(),
            root_id: active_id.to_string(),
            title: "dup family".to_string(),
            chain: vec![
                FamilyBranch {
                    id: active_id.to_string(),
                    provider: DEFAULT_PROVIDER.to_string(),
                    created_at: "2026-04-24T00:00:00Z".to_string(),
                    status: BranchStatus::Active,
                    rollout_relpath: format!("sessions/2026/04/22/rollout-{active_id}.jsonl"),
                    sha256: None,
                    line_count: None,
                    note: None,
                    archive_origin: None,
                },
                dup_branch.clone(),
            ],
            active_id: active_id.to_string(),
            updated_at: "2026-04-24T00:00:00Z".to_string(),
        };
        let mut families = BTreeMap::new();
        families.insert("family-a".to_string(), make_family("family-a", "active-a"));
        families.insert("family-b".to_string(), make_family("family-b", "active-b"));
        let mut index = BTreeMap::new();
        index.insert("active-a".to_string(), "family-a".to_string());
        index.insert("active-b".to_string(), "family-b".to_string());
        index.insert("dup-branch".to_string(), "family-a".to_string());
        family::save(
            &codex,
            &FamilyStore {
                version: 1,
                families,
                index,
            },
        )?;
        let before = serde_json::to_value(family::load(&codex)?)?;

        let report = prune_orphan_entries_with_lock(
            codex.to_string_lossy().into_owned(),
            false,
            false,
            true,
            false,
            false,
            &family::FamilyLock::default(),
        )?;

        assert_eq!(report.family_branches_removed, 0);
        assert_eq!(report.families_removed, 0);
        assert_eq!(
            report.families_skipped,
            vec!["family-a".to_string(), "family-b".to_string()]
        );
        assert_eq!(serde_json::to_value(family::load(&codex)?)?, before);
        fs::remove_dir_all(&codex).ok();
        Ok(())
    }

    #[test]
    fn prune_family_orphans_preserves_archived_rollouts() -> AppResult<()> {
        let codex = temp_codex_dir("cc-session-manager-prune-archived-family-test");
        write_rollout(&codex, "active-branch", DEFAULT_PROVIDER)?;
        write_rollout_in(&codex, "archived_sessions", "archived-branch", "custom")?;
        save_two_branch_family(
            &codex,
            "active-branch",
            DEFAULT_PROVIDER,
            "sessions/2026/04/22/rollout-active-branch.jsonl",
            "archived-branch",
            "custom",
            "archived_sessions/rollout-archived-branch.jsonl",
        )?;

        let report = prune_orphan_entries_with_lock(
            codex.to_string_lossy().into_owned(),
            false,
            false,
            true,
            false,
            false,
            &family::FamilyLock::default(),
        )?;
        let store = family::load(&codex)?;

        assert_eq!(report.family_branches_removed, 0);
        assert_eq!(report.families_removed, 0);
        assert!(report.families_skipped.is_empty());
        assert_eq!(store.families["active-branch"].chain.len(), 2);
        fs::remove_dir_all(&codex).ok();
        Ok(())
    }

    #[test]
    fn prune_family_orphans_normalizes_duplicate_active_markers() -> AppResult<()> {
        let codex = temp_codex_dir("cc-session-manager-prune-normalize-active-test");
        write_rollout(&codex, "active-branch", DEFAULT_PROVIDER)?;
        write_rollout_in(&codex, "archived_sessions", "history-branch", "custom")?;
        save_two_branch_family(
            &codex,
            "active-branch",
            DEFAULT_PROVIDER,
            "sessions/2026/04/22/rollout-active-branch.jsonl",
            "history-branch",
            "custom",
            "archived_sessions/rollout-history-branch.jsonl",
        )?;
        let mut store = family::load(&codex)?;
        store
            .families
            .get_mut("active-branch")
            .expect("family fixture")
            .chain[1]
            .status = BranchStatus::Active;
        family::save(&codex, &store)?;
        let before = serde_json::to_value(&store)?;
        let lock = family::FamilyLock::default();

        let preview = prune_orphan_entries_with_lock(
            codex.to_string_lossy().into_owned(),
            false,
            false,
            true,
            false,
            true,
            &lock,
        )?;
        assert_eq!(preview.families_normalized, 1);
        assert_eq!(serde_json::to_value(family::load(&codex)?)?, before);

        let report = prune_orphan_entries_with_lock(
            codex.to_string_lossy().into_owned(),
            false,
            false,
            true,
            false,
            false,
            &lock,
        )?;
        let restored = family::load(&codex)?;
        let family_record = &restored.families["active-branch"];

        assert_eq!(report.families_normalized, 1);
        assert!(report.families_skipped.is_empty());
        assert!(matches!(
            family_record.chain[0].status,
            BranchStatus::Active
        ));
        assert!(matches!(
            family_record.chain[1].status,
            BranchStatus::Archived
        ));
        fs::remove_dir_all(&codex).ok();
        Ok(())
    }

    #[test]
    fn prune_family_orphans_preserves_partial_family_when_active_rollout_is_missing(
    ) -> AppResult<()> {
        let codex = temp_codex_dir("cc-session-manager-prune-missing-active-test");
        write_rollout_in(&codex, "archived_sessions", "surviving-history", "custom")?;
        save_two_branch_family(
            &codex,
            "missing-active",
            DEFAULT_PROVIDER,
            "sessions/2026/04/22/rollout-missing-active.jsonl",
            "surviving-history",
            "custom",
            "archived_sessions/rollout-surviving-history.jsonl",
        )?;
        let before = serde_json::to_value(family::load(&codex)?)?;

        let report = prune_orphan_entries_with_lock(
            codex.to_string_lossy().into_owned(),
            false,
            false,
            true,
            false,
            false,
            &family::FamilyLock::default(),
        )?;

        assert_eq!(report.family_branches_removed, 0);
        assert_eq!(report.families_removed, 0);
        assert_eq!(report.families_skipped, vec!["missing-active".to_string()]);
        assert_eq!(serde_json::to_value(family::load(&codex)?)?, before);
        fs::remove_dir_all(&codex).ok();
        Ok(())
    }

    #[test]
    fn prune_family_orphans_recovers_unique_existing_active_branch() -> AppResult<()> {
        let codex = temp_codex_dir("cc-session-manager-prune-recover-stale-active-test");
        write_rollout(&codex, "surviving-active", DEFAULT_PROVIDER)?;
        save_two_branch_family(
            &codex,
            "surviving-active",
            DEFAULT_PROVIDER,
            "sessions/2026/04/22/rollout-surviving-active.jsonl",
            "missing-new-active",
            "custom",
            "sessions/2026/04/24/rollout-missing-new-active.jsonl",
        )?;
        let mut store = family::load(&codex)?;
        let family_record = store
            .families
            .get_mut("surviving-active")
            .expect("family fixture");
        family_record.active_id = "missing-new-active".to_string();
        family_record.chain[0].status = BranchStatus::Active;
        family_record.chain[1].status = BranchStatus::Active;
        family::save(&codex, &store)?;

        let preview = prune_orphan_entries_with_lock(
            codex.to_string_lossy().into_owned(),
            false,
            false,
            true,
            false,
            true,
            &family::FamilyLock::default(),
        )?;
        assert_eq!(preview.families_recovered, 1);
        assert_eq!(preview.family_branches_removed, 1);
        assert_eq!(
            family::load(&codex)?.families["surviving-active"]
                .chain
                .len(),
            2
        );

        let report = prune_orphan_entries_with_lock(
            codex.to_string_lossy().into_owned(),
            false,
            false,
            true,
            false,
            false,
            &family::FamilyLock::default(),
        )?;
        let restored = family::load(&codex)?;
        let family_record = &restored.families["surviving-active"];
        assert_eq!(report.families_recovered, 1);
        assert_eq!(report.family_branches_removed, 1);
        assert!(report.families_skipped.is_empty());
        assert_eq!(family_record.active_id, "surviving-active");
        assert_eq!(family_record.chain.len(), 1);
        assert!(matches!(
            family_record.chain[0].status,
            BranchStatus::Active
        ));
        assert!(!restored.index.contains_key("missing-new-active"));
        fs::remove_dir_all(&codex).ok();
        Ok(())
    }

    #[test]
    fn project_config_diagnosis_reads_latest_cwd_despite_unfinished_body() -> AppResult<()> {
        let codex = temp_codex_dir("cc-session-manager-project-cwd-live-test");
        let old_project = codex.join("old-project");
        let project = codex.join("current-project");
        fs::create_dir_all(project.join(".codex"))?;
        fs::write(
            project.join(".codex/config.toml"),
            "[features.multi_agent_v2]\nmin_wait_timeout_ms = 480000\n",
        )?;
        write_rollout_with_cwd(&codex, "project-cwd-live", &old_project)?;
        let rollout = family::scan_rollouts(&codex)?.remove(0);
        let mut file = fs::OpenOptions::new().append(true).open(&rollout)?;
        writeln!(
            file,
            "{}",
            serde_json::json!({"type":"event_msg", "payload":{"type":"agent_message", "message":"x".repeat(256 * 1024)}})
        )?;
        // 旧格式的顶层 cwd、转义的字段名和空 payload 都沿用 EffectiveCwdTracker 的语义。
        writeln!(
            file,
            "{}",
            serde_json::json!({"type":"turn_context", "cwd":old_project})
        )?;
        let latest = serde_json::json!({"type":"turn_context", "payload":{"cwd":project}})
            .to_string()
            .replace("turn_context", "turn\\u005fcontext")
            .replace("\"cwd\"", "\"c\\u0077d\"");
        writeln!(file, "{latest}")?;
        writeln!(
            file,
            "{}",
            serde_json::json!({"type":"turn_context", "payload":null, "cwd":old_project})
        )?;
        file.write_all(&[0xe4])?;
        drop(file);
        let before = fs::read(&rollout)?;
        let _desktop = crate::codex_projects::DesktopTestProbeGuard::running();

        let report = diagnose_project_configs(codex.to_string_lossy().into_owned())?;

        assert_eq!(report.scanned_projects, 1);
        assert_eq!(report.issue_count, 1);
        assert_eq!(report.issues[0].project_cwd, project.to_string_lossy());
        assert_eq!(report.issues[0].session_ids, vec!["project-cwd-live"]);
        assert_eq!(fs::read(&rollout)?, before);
        fs::remove_dir_all(&codex).ok();
        Ok(())
    }

    #[test]
    fn project_config_diagnosis_repairs_missing_multi_agent_default() -> AppResult<()> {
        let codex = temp_codex_dir("cc-session-manager-project-config-test");
        let project = temp_codex_dir("cc-session-manager-project-config-worktree");
        fs::create_dir_all(project.join(".codex"))?;
        fs::write(
            project.join(".codex").join("config.toml"),
            "[features.multi_agent_v2]\n\
             enabled = true\n\
             max_concurrent_threads_per_session = 6\n\
             min_wait_timeout_ms = 480000\n",
        )?;
        write_rollout_with_cwd(&codex, "project-config-session", &project)?;

        let report = diagnose_project_configs(codex.to_string_lossy().into_owned())?;
        assert_eq!(report.scanned_projects, 1);
        assert_eq!(report.config_files, 1);
        assert_eq!(report.issue_count, 1);
        assert_eq!(report.repairable_count, 1);
        assert_eq!(
            report.issues[0].suggested_default_wait_timeout_ms,
            Some(480000)
        );

        let preview = repair_project_configs(codex.to_string_lossy().into_owned(), true)?;
        assert_eq!(preview.repaired_count, 1);
        let raw_before = fs::read_to_string(project.join(".codex").join("config.toml"))?;
        assert!(!raw_before.contains("default_wait_timeout_ms"));

        let repaired = repair_project_configs(codex.to_string_lossy().into_owned(), false)?;
        assert_eq!(repaired.repaired_count, 1);
        let raw_after = fs::read_to_string(project.join(".codex").join("config.toml"))?;
        assert!(raw_after.contains("default_wait_timeout_ms = 480000"));

        let clean = diagnose_project_configs(codex.to_string_lossy().into_owned())?;
        assert_eq!(clean.issue_count, 0);

        fs::remove_dir_all(&codex).ok();
        fs::remove_dir_all(&project).ok();
        Ok(())
    }

    #[test]
    fn project_config_diagnosis_refuses_to_guess_invalid_timeout_bounds() -> AppResult<()> {
        let codex = temp_codex_dir("cc-session-manager-project-config-bounds-test");
        let project = temp_codex_dir("cc-session-manager-project-config-bounds-worktree");
        fs::create_dir_all(project.join(".codex"))?;
        fs::write(
            project.join(".codex").join("config.toml"),
            "[features.multi_agent_v2]\n\
             min_wait_timeout_ms = 480000\n\
             max_wait_timeout_ms = 1000\n",
        )?;
        write_rollout_with_cwd(&codex, "project-config-bounds-session", &project)?;

        let report = diagnose_project_configs(codex.to_string_lossy().into_owned())?;
        assert_eq!(report.issue_count, 1);
        assert_eq!(report.repairable_count, 0);
        assert!(!report.issues[0].repairable);
        assert!(report.issues[0].message.contains("需要人工决定"));

        let repaired = repair_project_configs(codex.to_string_lossy().into_owned(), false)?;
        assert_eq!(repaired.repaired_count, 0);

        fs::remove_dir_all(&codex).ok();
        fs::remove_dir_all(&project).ok();
        Ok(())
    }

    #[test]
    fn claude_history_orphans_are_reported_and_pruned() -> AppResult<()> {
        let claude = temp_codex_dir("cc-session-manager-claude-history-test");
        write_claude_session(&claude, "live-session")?;
        fs::write(
            claude.join("history.jsonl"),
            "{\
                \"sessionId\":\"live-session\",\
                \"display\":\"keep\"\
             }\n\
             {\
                \"sessionId\":\"deleted-session\",\
                \"display\":\"remove\"\
             }\n\
             {\
                \"session_id\":\"deleted-session-2\",\
                \"display\":\"remove too\"\
             }\n\
             not-json\n\
             {\"display\":\"no session id\"}\n",
        )?;

        let report = diagnose_claude_history_orphans(claude.to_string_lossy().into_owned())?;
        assert_eq!(report.session_count, 1);
        assert_eq!(report.history_rows, 5);
        assert_eq!(report.linked_rows, 1);
        assert_eq!(report.orphan_rows, 2);
        assert_eq!(report.untracked_rows, 2);
        assert_eq!(
            report.orphan_session_ids,
            vec![
                "deleted-session".to_string(),
                "deleted-session-2".to_string()
            ]
        );

        let preview = prune_claude_history_orphans(claude.to_string_lossy().into_owned(), true)?;
        assert_eq!(preview.removed_rows, 2);
        assert!(fs::read_to_string(claude.join("history.jsonl"))?.contains("deleted-session"));

        let result = prune_claude_history_orphans(claude.to_string_lossy().into_owned(), false)?;
        assert_eq!(result.removed_rows, 2);
        let history = fs::read_to_string(claude.join("history.jsonl"))?;
        assert!(history.contains("live-session"));
        assert!(!history.contains("deleted-session"));
        assert!(history.contains("not-json"));
        assert!(history.contains("no session id"));

        fs::remove_dir_all(&claude).ok();
        Ok(())
    }

    const GUI_TEST_ID_VISIBLE: &str = "11111111-2222-4333-8444-555555555555";
    const GUI_TEST_ID_HIDDEN: &str = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";
    const GUI_TEST_ID_SIDECHAIN: &str = "99999999-8888-4777-8666-555555555555";

    /// 构造一个对 VS Code 插件不可见的会话：
    /// 头部 64KB 被超大 meta 行占满，真正的用户消息在窗口之外，且没有任何标题记录。
    fn write_gui_hidden_session(claude: &Path) -> AppResult<PathBuf> {
        let dir = claude.join("projects").join("gui-project");
        fs::create_dir_all(&dir)?;
        let path = dir.join(format!("{GUI_TEST_ID_HIDDEN}.jsonl"));
        let filler = "x".repeat(80_000);
        let meta_line = serde_json::json!({
            "sessionId": GUI_TEST_ID_HIDDEN,
            "cwd": "F:\\project\\example",
            "timestamp": "2026-04-22T00:00:00Z",
            "type": "user",
            "isMeta": true,
            "message": {"role": "user", "content": filler}
        });
        let user_line = serde_json::json!({
            "sessionId": GUI_TEST_ID_HIDDEN,
            "timestamp": "2026-04-22T00:01:00Z",
            "type": "user",
            "message": {"role": "user", "content": "帮我修复 GUI 列表"}
        });
        fs::write(
            &path,
            format!(
                "{}\n{}\n",
                serde_json::to_string(&meta_line)?,
                serde_json::to_string(&user_line)?
            ),
        )?;
        Ok(path)
    }

    #[test]
    fn gui_visibility_diagnose_and_repair() -> AppResult<()> {
        let claude = temp_codex_dir("cc-session-manager-claude-gui-test");

        // 可见会话：首行即普通用户消息
        write_claude_session(&claude, GUI_TEST_ID_VISIBLE)?;
        // 不可见会话：标题链全部落空
        let hidden_path = write_gui_hidden_session(&claude)?;
        // 子代理会话：首行带 isSidechain，GUI 本就不展示
        let side_dir = claude.join("projects").join("gui-project");
        let side_line = serde_json::json!({
            "sessionId": GUI_TEST_ID_SIDECHAIN,
            "isSidechain": true,
            "timestamp": "2026-04-22T00:00:00Z",
            "type": "user",
            "message": {"role": "user", "content": "subagent"}
        });
        fs::write(
            side_dir.join(format!("{GUI_TEST_ID_SIDECHAIN}.jsonl")),
            format!("{}\n", serde_json::to_string(&side_line)?),
        )?;

        let claude_str = claude.to_string_lossy().into_owned();
        let report = diagnose_claude_gui_visibility(claude_str.clone())?;
        assert_eq!(report.scanned_sessions, 3);
        assert_eq!(report.visible_sessions, 1);
        assert_eq!(report.sidechain_sessions, 1);
        assert_eq!(report.issues.len(), 1);
        let issue = &report.issues[0];
        assert_eq!(issue.session_id, GUI_TEST_ID_HIDDEN);
        assert_eq!(issue.proposed_title, "帮我修复 GUI 列表");

        // dry_run 不写入
        let preview = repair_claude_gui_visibility(claude_str.clone(), true, None)?;
        assert_eq!(preview.fixed, 1);
        assert!(preview.dry_run);
        assert!(!fs::read_to_string(&hidden_path)?.contains("custom-title"));

        // 实际修复：追加 custom-title 记录，且之后诊断不再报告
        let result = repair_claude_gui_visibility(claude_str.clone(), false, None)?;
        assert_eq!(result.fixed, 1);
        assert!(result.errors.is_empty());
        let content = fs::read_to_string(&hidden_path)?;
        let last_line = content.lines().last().unwrap();
        let record: Value = serde_json::from_str(last_line)?;
        assert_eq!(
            record.get("type").and_then(Value::as_str),
            Some("custom-title")
        );
        assert_eq!(
            record.get("customTitle").and_then(Value::as_str),
            Some("帮我修复 GUI 列表")
        );
        assert_eq!(
            record.get("sessionId").and_then(Value::as_str),
            Some(GUI_TEST_ID_HIDDEN)
        );

        let after = diagnose_claude_gui_visibility(claude_str)?;
        assert_eq!(after.issues.len(), 0);
        assert_eq!(after.visible_sessions, 2);

        fs::remove_dir_all(&claude).ok();
        Ok(())
    }

    #[test]
    fn gui_title_extraction_matches_extension_semantics() {
        // ta()：取最后一次出现的值，并处理转义
        let tail = r#"{"type":"custom-title","customTitle":"old"}
{"type":"custom-title","customTitle":"new \"quoted\""}"#;
        assert_eq!(
            gui_last_string_field(tail, "customTitle").as_deref(),
            Some("new \"quoted\"")
        );

        // jie()：跳过 isMeta / tool_result / isCompactSummary / 标签开头文本
        let head = concat!(
            r#"{"type":"user","isMeta":true,"message":{"role":"user","content":"meta"}}"#,
            "\n",
            r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","content":"x"}]}}"#,
            "\n",
            r#"{"type":"user","isCompactSummary":true,"message":{"role":"user","content":"compact"}}"#,
            "\n",
            r#"{"type":"user","message":{"role":"user","content":"<local-command-stdout>out</local-command-stdout>"}}"#,
            "\n",
            r#"{"type":"user","message":{"role":"user","content":"真正的标题"}}"#,
            "\n",
        );
        assert_eq!(gui_head_title(head).as_deref(), Some("真正的标题"));

        // 命令消息只作为兜底标题
        let head_cmd = concat!(
            r#"{"type":"user","message":{"role":"user","content":"<command-message>run</command-message><command-name>/compact</command-name>"}}"#,
            "\n",
        );
        assert_eq!(gui_head_title(head_cmd).as_deref(), Some("/compact"));

        // bash 输入展示为 "! cmd"
        let head_bash = concat!(
            r#"{"type":"user","message":{"role":"user","content":"<bash-input>ls -la</bash-input>"}}"#,
            "\n",
        );
        assert_eq!(gui_head_title(head_bash).as_deref(), Some("! ls -la"));

        // 空标题链 → 不可见
        assert_eq!(gui_visible_title("", ""), None);
        // summary 仅在尾部窗口生效
        assert_eq!(
            gui_visible_title("", r#"{"type":"summary","summary":"总结标题"}"#).as_deref(),
            Some("总结标题")
        );
    }

    #[test]
    fn repair_index_writes_rfc3339_updated_at_and_preserves_custom_title() -> AppResult<()> {
        let codex = temp_codex_dir("cc-session-manager-index-title-rfc3339-test");
        let id = "01a273f9-74d5-7c13-b6b2-0b3f8482a277";
        write_rollout(&codex, id, DEFAULT_PROVIDER)?;
        let rollout = family::scan_rollouts(&codex)?
            .into_iter()
            .next()
            .expect("rollout created");
        {
            let state = rusqlite::Connection::open(codex.join("state_5.sqlite"))?;
            state.execute_batch(
                "CREATE TABLE threads (id TEXT PRIMARY KEY, rollout_path TEXT, title TEXT, name TEXT);",
            )?;
            state.execute(
                "INSERT INTO threads VALUES (?1, ?2, 'legacy title', '自定义会话名称')",
                rusqlite::params![id, rollout.to_string_lossy().as_ref()],
            )?;
        }

        let report = repair_session_index(codex.to_string_lossy().into_owned(), false)?;
        assert_eq!(report.written, 1);

        let content = fs::read_to_string(paths::session_index_path(&codex))?;
        let entry: Value = serde_json::from_str(content.lines().next().unwrap())?;
        assert_eq!(entry["id"], id);
        assert_eq!(entry["thread_name"], "自定义会话名称");
        let updated_at = entry["updated_at"]
            .as_str()
            .expect("updated_at must be RFC3339 string, not integer ms");
        assert!(chrono::DateTime::parse_from_rfc3339(updated_at).is_ok());

        fs::remove_dir_all(&codex).ok();
        Ok(())
    }
}

// 保留 BTreeMap / HashMap 以便将来扩展批量聚合
#[allow(dead_code)]
fn _unused() {
    let _: BTreeMap<String, Family> = BTreeMap::new();
    let _: HashMap<String, Vec<String>> = HashMap::new();
}
