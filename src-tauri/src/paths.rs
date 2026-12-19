use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{OnceLock, RwLock};
use std::time::UNIX_EPOCH;

use crate::error::{AppError, AppResult};
use crate::models::{CodexSqliteCandidate, CodexSqliteStatus};

/// 剥离 Windows 长路径前缀 `\\?\` 以及 UNC 变体 `\\?\UNC\`。
/// 实测 `threads.cwd` 中大量此类前缀需要清理。
pub fn strip_verbatim(s: &str) -> String {
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        return format!(r"\\{}", rest);
    }
    if let Some(rest) = s.strip_prefix(r"\\?\") {
        return rest.to_string();
    }
    s.to_string()
}

pub fn basename_display(s: &str) -> String {
    let stripped = strip_verbatim(s);
    let p = Path::new(&stripped);
    p.file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| stripped.clone())
}

pub fn is_wsl_unc_path(path: &Path) -> bool {
    wsl_unc_mapping(path).is_some()
}

/// Map Linux absolute paths stored by Codex inside WSL back to the selected
/// Windows-accessible WSL UNC root. Non-WSL and non-Linux paths are unchanged.
pub fn host_path_from_codex_record(codex_dir: &Path, raw: &str) -> PathBuf {
    let cleaned = strip_verbatim(raw.trim());
    if cleaned.starts_with('/') {
        if let Some(mapping) = wsl_unc_mapping(codex_dir) {
            return mapping.host_path_for_linux_path(&cleaned);
        }
    }
    PathBuf::from(cleaned)
}

pub fn host_path_string_from_codex_record(codex_dir: &Path, raw: &str) -> String {
    host_path_from_codex_record(codex_dir, raw)
        .to_string_lossy()
        .into_owned()
}

/// Convert a host-visible project path back to the path format stored by Codex.
///
/// A Codex directory selected through WSL is exposed to the Windows desktop app as a UNC path,
/// while the Codex process inside WSL expects Linux paths in `session_meta.cwd` and `threads.cwd`.
/// Refuse paths outside the selected distro instead of persisting an unusable Windows path.
pub fn codex_record_path_from_host(codex_dir: &Path, host_path: &Path) -> AppResult<String> {
    let cleaned = strip_verbatim(&host_path.to_string_lossy());
    if let Some(mapping) = wsl_unc_mapping(codex_dir) {
        return mapping.linux_path_for_host_path(&cleaned).ok_or_else(|| {
            AppError::Path(format!(
                "WSL Codex 的项目目录必须位于当前发行版 {} 中: {}",
                mapping.unc_root, cleaned
            ))
        });
    }
    Ok(cleaned)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct WslUncMapping {
    unc_root: String,
    distro: String,
}

impl WslUncMapping {
    fn host_path_for_linux_path(&self, linux_path: &str) -> PathBuf {
        let mut out = self.unc_root.clone();
        for segment in linux_path.trim_start_matches('/').split('/') {
            if !segment.is_empty() {
                out.push('\\');
                out.push_str(segment);
            }
        }
        PathBuf::from(out)
    }

    fn linux_path_for_host_path(&self, host_path: &str) -> Option<String> {
        let (_, distro, segments) = parse_wsl_unc(host_path)?;
        if !distro.eq_ignore_ascii_case(&self.distro) {
            return None;
        }
        if segments.is_empty() {
            return Some("/".to_string());
        }
        Some(format!("/{}", segments.join("/")))
    }
}

fn parse_wsl_unc(raw: &str) -> Option<(String, String, Vec<String>)> {
    let normalized = strip_verbatim(raw).replace('/', "\\");
    let rest = normalized.strip_prefix(r"\\")?;
    let mut parts = rest.split('\\').filter(|part| !part.is_empty());
    let server = parts.next()?.to_string();
    if !server.eq_ignore_ascii_case("wsl.localhost") && !server.eq_ignore_ascii_case("wsl$") {
        return None;
    }
    let distro = parts.next()?.to_string();
    let segments = parts.map(str::to_string).collect::<Vec<_>>();
    if segments
        .iter()
        .any(|segment| segment == "." || segment == "..")
    {
        return None;
    }
    Some((server, distro, segments))
}

fn wsl_unc_mapping(path: &Path) -> Option<WslUncMapping> {
    let (server, distro, _) = parse_wsl_unc(&path.to_string_lossy())?;
    Some(WslUncMapping {
        unc_root: format!(r"\\{}\{}", server, distro),
        distro,
    })
}

pub fn default_codex_dir() -> PathBuf {
    dirs::home_dir()
        .map(|h| h.join(".codex"))
        .unwrap_or_else(|| PathBuf::from(".codex"))
}

pub fn default_claude_dir() -> PathBuf {
    dirs::home_dir()
        .map(|h| h.join(".claude"))
        .unwrap_or_else(|| PathBuf::from(".claude"))
}

pub fn default_opencode_dir() -> PathBuf {
    dirs::home_dir()
        .map(|home| home.join(".local").join("share").join("opencode"))
        .unwrap_or_else(|| PathBuf::from(".local/share/opencode"))
}

/// Cursor IDE 的用户数据目录，即 VS Code 系的 `<config>/Cursor/User`。
///
/// `dirs::config_dir()` 在三个平台上恰好给出 Cursor 使用的父目录：
/// macOS `~/Library/Application Support`、Windows `%APPDATA%`、Linux `~/.config`。
/// 会话主体存放在其下的 `globalStorage/state.vscdb`。
pub fn default_cursor_dir() -> PathBuf {
    dirs::config_dir()
        .map(|config| config.join("Cursor").join("User"))
        .unwrap_or_else(|| PathBuf::from("Cursor/User"))
}

/// cursor-agent CLI 的家目录 `~/.cursor`，与 IDE 数据目录相互独立。
///
/// 只有 `chats/` 子目录里的会话对本工具有意义；`projects/*/agent-transcripts/`
/// 是同一批会话的有损展示副本（无工具结果、无时间戳），刻意不读。
pub fn default_cursor_agent_dir() -> PathBuf {
    dirs::home_dir()
        .map(|home| home.join(".cursor"))
        .unwrap_or_else(|| PathBuf::from(".cursor"))
}

/// Cursor IDE 的会话数据库。
pub fn cursor_state_db_path(cursor_dir: &Path) -> PathBuf {
    cursor_dir.join("globalStorage").join("state.vscdb")
}

/// VS Code 系的工作区元数据目录，用于把 `workspaceId` 回查成项目路径。
pub fn cursor_workspace_storage_dir(cursor_dir: &Path) -> PathBuf {
    cursor_dir.join("workspaceStorage")
}

/// cursor-agent 的会话根目录，布局为 `chats/<md5(cwd)>/<agentId>/`。
pub fn cursor_agent_chats_dir(agent_dir: &Path) -> PathBuf {
    agent_dir.join("chats")
}

/// Antigravity CLI（`agy`）默认的数据目录 `~/.gemini/antigravity-cli`。
pub fn default_antigravity_dir() -> PathBuf {
    dirs::home_dir()
        .map(|home| home.join(".gemini").join("antigravity-cli"))
        .unwrap_or_else(|| PathBuf::from(".gemini/antigravity-cli"))
}

/// Antigravity 2.0 桌面端默认的数据目录 `~/.gemini/antigravity`。
pub fn default_antigravity_app_dir() -> PathBuf {
    dirs::home_dir()
        .map(|home| home.join(".gemini").join("antigravity"))
        .unwrap_or_else(|| PathBuf::from(".gemini/antigravity"))
}

pub fn default_backup_dir() -> PathBuf {
    let cc_root = default_codex_dir();
    cc_root
        .parent()
        .map(|p| p.join("cc-backups"))
        .unwrap_or_else(|| PathBuf::from("cc-backups"))
}

pub fn validate_codex_dir(path: &Path) -> AppResult<(bool, bool, bool)> {
    validate_codex_dir_with_sqlite(path, None)
}

pub fn validate_codex_dir_with_sqlite(
    path: &Path,
    sqlite_dir: Option<&str>,
) -> AppResult<(bool, bool, bool)> {
    let exists = path.is_dir();
    let env = std::env::var("CODEX_SQLITE_HOME").ok();
    let (resolved_sqlite, _, _) =
        resolve_codex_sqlite_dir_detailed(path, env.as_deref(), Some(sqlite_dir))?;
    let has_state = resolved_sqlite.join("state_5.sqlite").is_file();
    let has_sessions = path.join("sessions").is_dir();
    Ok((exists, has_state, has_sessions))
}

pub fn validate_claude_dir(path: &Path) -> (bool, bool) {
    let exists = path.is_dir();
    let has_projects = path.join("projects").is_dir();
    (exists, has_projects)
}

pub fn claude_projects_dir(claude: &Path) -> PathBuf {
    claude.join("projects")
}

/// 所有与 Codex 目录相关的关键子路径集中在此，方便其他模块引用。
pub fn sessions_dir(codex: &Path) -> PathBuf {
    codex.join("sessions")
}

pub fn archived_sessions_dir(codex: &Path) -> PathBuf {
    codex.join("archived_sessions")
}

pub fn session_index_path(codex: &Path) -> PathBuf {
    codex.join("session_index.jsonl")
}

pub fn history_path(codex: &Path) -> PathBuf {
    codex.join("history.jsonl")
}

/// SQLite files may live separately from CODEX_HOME. Never change the root used
/// for config, sessions, indexes, or manager metadata to locate a database.
pub fn state_db_path(codex: &Path) -> AppResult<PathBuf> {
    Ok(codex_sqlite_dir(codex)?.join("state_5.sqlite"))
}

pub fn thread_history_db_path(codex: &Path) -> AppResult<PathBuf> {
    Ok(codex_sqlite_dir(codex)?.join("thread_history_1.sqlite"))
}

pub fn turn_metadata_db_path(codex: &Path) -> AppResult<PathBuf> {
    Ok(codex_sqlite_dir(codex)?.join("turn_metadata_1.sqlite"))
}

pub fn codex_desktop_db_path(codex: &Path) -> PathBuf {
    codex.join("sqlite").join("codex.db")
}

pub fn logs_db_path(codex: &Path) -> AppResult<PathBuf> {
    let dir = match configured_log_dir(codex)? {
        Some(dir) => dir,
        None => codex_sqlite_dir(codex)?,
    };
    Ok(dir.join("logs_2.sqlite"))
}

pub(crate) fn configured_log_dir(codex: &Path) -> AppResult<Option<PathBuf>> {
    configured_path(codex, &read_codex_path_config(codex)?, "log_dir")
}

const DUAL_SQLITE_PREFERENCE_MARGIN_SECS: i64 = 60;
const CATALOG_SAMPLE_LIMIT: usize = 200;

#[derive(Debug, Default)]
struct StateDbFingerprint {
    backfill_status: Option<String>,
    max_migration_version: Option<i64>,
    threads_count: Option<u64>,
}

impl StateDbFingerprint {
    fn is_stuck_running(&self) -> bool {
        self.backfill_status.as_deref() == Some("running")
    }

    fn is_populated_not_running(&self) -> bool {
        !self.is_stuck_running()
            && (self.backfill_status.is_some()
                || self.max_migration_version.is_some()
                || self.threads_count.unwrap_or(0) > 0)
    }
}

fn sqlite_table_exists(conn: &rusqlite::Connection, table: &str) -> bool {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name=?1)",
        [table],
        |row| row.get::<_, bool>(0),
    )
    .unwrap_or(false)
}

fn sqlite_table_columns(conn: &rusqlite::Connection, table: &str) -> Vec<String> {
    let pragma = format!("PRAGMA table_info(\"{}\")", table.replace('"', "\"\""));
    let Ok(mut stmt) = conn.prepare(&pragma) else {
        return Vec::new();
    };
    stmt.query_map([], |row| row.get::<_, String>(1))
        .ok()
        .map(|rows| rows.filter_map(Result::ok).collect())
        .unwrap_or_default()
}

fn probe_state_db_fingerprint(conn: &rusqlite::Connection) -> StateDbFingerprint {
    let mut fp = StateDbFingerprint::default();

    if sqlite_table_exists(conn, "backfill_state") {
        let cols = sqlite_table_columns(conn, "backfill_state");
        if cols.iter().any(|c| c == "status") {
            let status: Option<String> = conn
                .query_row(
                    "SELECT CASE \
                        WHEN EXISTS(SELECT 1 FROM backfill_state WHERE lower(trim(status)) = 'running') THEN 'running' \
                        ELSE (SELECT lower(trim(status)) FROM backfill_state WHERE status IS NOT NULL LIMIT 1) \
                     END",
                    [],
                    |row| row.get(0),
                )
                .ok()
                .flatten();
            fp.backfill_status = status.filter(|s| !s.is_empty());
        }
    }

    if sqlite_table_exists(conn, "_sqlx_migrations") {
        let cols = sqlite_table_columns(conn, "_sqlx_migrations");
        if cols.iter().any(|c| c == "version") {
            let sql = if cols.iter().any(|c| c == "success") {
                "SELECT MAX(version) FROM _sqlx_migrations WHERE success != 0"
            } else {
                "SELECT MAX(version) FROM _sqlx_migrations"
            };
            fp.max_migration_version = conn.query_row(sql, [], |row| row.get(0)).ok().flatten();
        }
    }

    if sqlite_table_exists(conn, "threads") {
        fp.threads_count = conn
            .query_row("SELECT COUNT(*) FROM threads", [], |row| {
                row.get::<_, i64>(0)
            })
            .ok()
            .and_then(|n| u64::try_from(n).ok());
    }

    fp
}

#[derive(Default)]
struct ThreadActivity {
    updated_at_ms: Option<i64>,
    rollout: Option<PathBuf>,
    missing: u64,
}

// 删除后，旧库可能仍保留时间更晚的孤儿行。只跳过本地会话目录内确认缺失的
// 文件，未记录路径的旧表仍按时间判断。
fn latest_thread_activity(
    root: &Path,
    conn: &rusqlite::Connection,
) -> rusqlite::Result<ThreadActivity> {
    let mut activity = ThreadActivity::default();
    let cols = sqlite_table_columns(conn, "threads");
    let has = |name| cols.iter().any(|c| c == name);
    let time = match (has("updated_at_ms"), has("updated_at")) {
        (true, true) => "COALESCE(updated_at_ms, updated_at * 1000)",
        (true, false) => "updated_at_ms",
        (false, true) => "updated_at * 1000",
        _ => return Ok(activity),
    };
    let path = if has("rollout_path") {
        "rollout_path"
    } else {
        "NULL"
    };
    let mut stmt = conn.prepare(&format!(
        "SELECT {time}, {path} FROM threads WHERE {time} IS NOT NULL ORDER BY 1 DESC LIMIT {CATALOG_SAMPLE_LIMIT}"
    ))?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        if let Some(raw) = row.get::<_, Option<String>>(1)? {
            let file = root.join(host_path_from_codex_record(root, &raw));
            if (file.starts_with(sessions_dir(root))
                || file.starts_with(archived_sessions_dir(root)))
                && !file
                    .components()
                    .any(|c| c == std::path::Component::ParentDir)
                && crate::rollout_io::is_rollout(&file)
            {
                match crate::rollout_io::resolve(&file) {
                    Ok(resolved) => activity.rollout = Some(resolved),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        activity.missing += 1;
                        continue;
                    }
                    Err(_) => {}
                }
            }
        }
        activity.updated_at_ms = row.get(0)?;
        break;
    }
    Ok(activity)
}

fn sample_desktop_catalog_local_ids(root: &Path) -> Vec<String> {
    let catalog_db = codex_desktop_db_path(root);
    if !catalog_db.is_file() {
        return Vec::new();
    }
    let Ok(conn) = crate::state_db::open_ro_probe_at(&catalog_db) else {
        return Vec::new();
    };
    if !sqlite_table_exists(&conn, "local_thread_catalog") {
        return Vec::new();
    }
    let cols = sqlite_table_columns(&conn, "local_thread_catalog");
    if !cols.iter().any(|c| c == "thread_id") || !cols.iter().any(|c| c == "host_id") {
        return Vec::new();
    }
    let sql = if cols.iter().any(|c| c == "source_updated_at") {
        format!(
            "SELECT thread_id FROM local_thread_catalog WHERE host_id = 'local' ORDER BY source_updated_at DESC LIMIT {CATALOG_SAMPLE_LIMIT}"
        )
    } else {
        format!(
            "SELECT thread_id FROM local_thread_catalog WHERE host_id = 'local' LIMIT {CATALOG_SAMPLE_LIMIT}"
        )
    };
    let Ok(mut stmt) = conn.prepare(&sql) else {
        return Vec::new();
    };
    stmt.query_map([], |row| row.get::<_, String>(0))
        .ok()
        .map(|rows| rows.filter_map(Result::ok).collect())
        .unwrap_or_default()
}

fn count_catalog_id_hits(db_path: &Path, sample_ids: &[String]) -> usize {
    if sample_ids.is_empty() {
        return 0;
    }
    let Ok(conn) = crate::state_db::open_ro_probe_at(db_path) else {
        return 0;
    };
    if !sqlite_table_exists(&conn, "threads") {
        return 0;
    }
    let Ok(mut stmt) = conn.prepare("SELECT 1 FROM threads WHERE id = ?1 LIMIT 1") else {
        return 0;
    };
    sample_ids
        .iter()
        .filter(|id| stmt.exists([id.as_str()]).unwrap_or(false))
        .count()
}

fn resolve_dual_sqlite_candidate(
    root: &Path,
    root_db: &Path,
    nested: &Path,
    nested_db: &Path,
) -> Option<(PathBuf, &'static str)> {
    if is_wsl_unc_path(root) {
        return None;
    }

    let root_conn = crate::state_db::open_ro_probe_at(root_db).ok()?;
    let nested_conn = crate::state_db::open_ro_probe_at(nested_db).ok()?;
    let root_fp = probe_state_db_fingerprint(&root_conn);
    let nested_fp = probe_state_db_fingerprint(&nested_conn);
    // 探测失败不等于空库，不能因此选中另一份（可能已过时的）数据库。
    if root_fp.threads_count.is_none() || nested_fp.threads_count.is_none() {
        return None;
    }

    // 1. 优先避开 backfill_state 卡在 running 的残缺库。
    if root_fp.is_stuck_running() && nested_fp.is_populated_not_running() {
        return Some((nested.to_path_buf(), "auto_nested"));
    }
    if nested_fp.is_stuck_running() && root_fp.is_populated_not_running() {
        return Some((root.to_path_buf(), "auto_default_root"));
    }

    // 2. 比较 _sqlx_migrations 最大版本号（如 64 vs 37），版本更高者胜出。
    match (
        root_fp.max_migration_version,
        nested_fp.max_migration_version,
    ) {
        (Some(r), Some(n)) if r > n => return Some((root.to_path_buf(), "auto_default_root")),
        (Some(r), Some(n)) if n > r => return Some((nested.to_path_buf(), "auto_nested")),
        (Some(r), None) if r > 0 => return Some((root.to_path_buf(), "auto_default_root")),
        (None, Some(n)) if n > 0 => return Some((nested.to_path_buf(), "auto_nested")),
        _ => {}
    }

    // 3. 如果最新有效记录指向同一个文件（或两边均无剩余会话），
    // 优先选择未残留已删除记录的库，避免旧索引的时间戳让会话重新出现。
    let margin_ms = DUAL_SQLITE_PREFERENCE_MARGIN_SECS * 1000;
    let r = latest_thread_activity(root, &root_conn).ok()?;
    let n = latest_thread_activity(root, &nested_conn).ok()?;
    let same_rollout = r.rollout.is_some() && r.rollout == n.rollout;
    let both_empty =
        root_fp.threads_count == Some(r.missing) && nested_fp.threads_count == Some(n.missing);
    if same_rollout || both_empty {
        match (r.missing, n.missing) {
            (0, 1..) => return Some((root.to_path_buf(), "auto_default_root")),
            (1.., 0) => return Some((nested.to_path_buf(), "auto_nested")),
            _ => {}
        }
    }
    match (r.updated_at_ms, n.updated_at_ms) {
        (Some(r), Some(n)) if r >= n.saturating_add(margin_ms) => {
            return Some((root.to_path_buf(), "auto_default_root"));
        }
        (Some(r), Some(n)) if n >= r.saturating_add(margin_ms) => {
            return Some((nested.to_path_buf(), "auto_nested"));
        }
        (Some(r), None) if r > 0 => return Some((root.to_path_buf(), "auto_default_root")),
        (None, Some(n)) if n > 0 => return Some((nested.to_path_buf(), "auto_nested")),
        _ => {}
    }

    // 4. 若 sqlite/codex.db 存在，抽样比对 local_thread_catalog(host_id='local') 命中率。
    let sample_ids = sample_desktop_catalog_local_ids(root);
    if !sample_ids.is_empty() {
        let root_hits = count_catalog_id_hits(root_db, &sample_ids);
        let nested_hits = count_catalog_id_hits(nested_db, &sample_ids);
        if root_hits > nested_hits {
            return Some((root.to_path_buf(), "auto_default_root"));
        }
        if nested_hits > root_hits {
            return Some((nested.to_path_buf(), "auto_nested"));
        }
    }

    // 5. 最后保留 v0.7.7 的 60 秒 mtime 启发式回退（仅当根目录明显更新时自动选根库）。
    let root_mtime = sqlite_effective_mtime_secs(root_db).unwrap_or(0);
    let nested_mtime = sqlite_effective_mtime_secs(nested_db).unwrap_or(0);
    if root_mtime >= nested_mtime.saturating_add(DUAL_SQLITE_PREFERENCE_MARGIN_SECS) {
        return Some((root.to_path_buf(), "auto_default_root"));
    }

    None
}

static CODEX_SQLITE_OVERRIDES: OnceLock<RwLock<HashMap<String, PathBuf>>> = OnceLock::new();

fn sqlite_override_map() -> &'static RwLock<HashMap<String, PathBuf>> {
    CODEX_SQLITE_OVERRIDES.get_or_init(|| RwLock::new(HashMap::new()))
}

fn normalize_override_key(codex: &Path) -> String {
    let cleaned = strip_verbatim(&codex.to_string_lossy());
    let mut out = if cfg!(windows) {
        cleaned.replace('/', "\\")
    } else {
        cleaned
    };
    while out.len() > 1 && (out.ends_with('/') || out.ends_with('\\')) {
        let bytes = out.as_bytes();
        if bytes.len() == 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            break;
        }
        out.pop();
    }
    #[cfg(windows)]
    out.make_ascii_lowercase();
    out
}

pub fn set_codex_sqlite_override(codex_dir: &Path, sqlite_dir: Option<&Path>) {
    if codex_dir.as_os_str().is_empty() {
        return;
    }
    let key = normalize_override_key(codex_dir);
    let resolved = sqlite_dir
        .and_then(|dir| {
            let text = dir.to_string_lossy();
            let trimmed = text.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        })
        .and_then(|trimmed| {
            absolute_codex_path(codex_dir, &trimmed, codex_dir)
                .ok()
                .or_else(|| Some(PathBuf::from(trimmed)))
        });
    let mut map = sqlite_override_map()
        .write()
        .unwrap_or_else(|err| err.into_inner());
    match resolved {
        Some(path) => {
            map.insert(key, path);
        }
        None => {
            map.remove(&key);
        }
    }
}

pub fn get_codex_sqlite_override(codex_dir: &Path) -> Option<PathBuf> {
    if codex_dir.as_os_str().is_empty() {
        return None;
    }
    let key = normalize_override_key(codex_dir);
    let map = sqlite_override_map()
        .read()
        .unwrap_or_else(|err| err.into_inner());
    map.get(&key).cloned()
}

fn file_mtime_secs(path: &Path) -> Option<i64> {
    let modified = std::fs::metadata(path).ok()?.modified().ok()?;
    let duration = modified.duration_since(UNIX_EPOCH).ok()?;
    i64::try_from(duration.as_secs()).ok()
}

fn sqlite_effective_mtime_secs(db_path: &Path) -> Option<i64> {
    let wal_path = PathBuf::from(format!("{}-wal", db_path.to_string_lossy()));
    file_mtime_secs(db_path)
        .into_iter()
        .chain(file_mtime_secs(&wal_path))
        .max()
}

fn paths_match(a: &Path, b: &Path) -> bool {
    if normalize_override_key(a) == normalize_override_key(b) {
        return true;
    }
    same_file::is_same_file(a, b).unwrap_or(false)
}

/// Resolve the same SQLite directory for reads, writes, and native app-server.
/// Explicit settings are authoritative even if the target database is missing.
/// For local non-WSL homes with a stale legacy sqlite/ database, prefer the newer root
/// database unless ambiguity remains or WSL UNC paths are used.
pub fn codex_sqlite_dir(codex: &Path) -> AppResult<PathBuf> {
    let env = std::env::var("CODEX_SQLITE_HOME").ok();
    resolve_codex_sqlite_dir(codex, env.as_deref())
}

fn resolve_codex_sqlite_dir(codex: &Path, env: Option<&str>) -> AppResult<PathBuf> {
    resolve_codex_sqlite_dir_detailed(codex, env, None).map(|(dir, _, _)| dir)
}

fn resolve_codex_sqlite_dir_detailed(
    codex: &Path,
    env: Option<&str>,
    explicit_override: Option<Option<&str>>,
) -> AppResult<(PathBuf, &'static str, bool)> {
    let root = if codex.is_absolute() || looks_like_wsl_unc_path(codex) {
        normalize_database_path(codex)?
    } else {
        normalize_database_path(&std::env::current_dir()?.join(codex))?
    };
    let nested = root.join("sqlite");
    let root_db = root.join("state_5.sqlite");
    let nested_db = nested.join("state_5.sqlite");
    let root_exists = root_db.try_exists()?;
    let nested_exists = nested_db.try_exists()?;
    let dual_detected = root_exists && nested_exists;

    let config = read_codex_path_config(codex)?;
    if let Some(dir) = configured_path(codex, &config, "sqlite_home")? {
        return Ok((dir, "config", dual_detected));
    }
    if let Some(value) = env.map(str::trim).filter(|value| !value.is_empty()) {
        return Ok((
            absolute_codex_path(codex, value, &std::env::current_dir()?)?,
            "env",
            dual_detected,
        ));
    }
    let override_dir = match explicit_override {
        Some(Some(raw)) if !raw.trim().is_empty() => {
            Some(absolute_codex_path(codex, raw.trim(), codex)?)
        }
        Some(_) => None,
        None => get_codex_sqlite_override(&root).or_else(|| get_codex_sqlite_override(codex)),
    };
    if let Some(dir) = override_dir {
        return Ok((dir, "settings", dual_detected));
    }

    match (root_exists, nested_exists) {
        (true, true) => {
            if let Some((chosen, source)) =
                resolve_dual_sqlite_candidate(&root, &root_db, &nested, &nested_db)
            {
                Ok((chosen, source, true))
            } else {
                Err(AppError::InvalidCodexDir(format!(
                    "同时找到 {} 和 {}，无法确定当前 Codex 使用的数据库。请在 CC Sessions 设置中直接选择数据库，或核实后在 config.toml 中设置 sqlite_home；不要移动数据库或把 --codex-dir 指向 sqlite 子目录。",
                    root_db.display(),
                    nested_db.display()
                )))
            }
        }
        (false, true) => Ok((nested, "auto_nested", false)),
        _ => Ok((root, "auto_root", false)),
    }
}

pub fn inspect_codex_sqlite_status(
    codex: &Path,
    sqlite_dir: Option<&str>,
) -> AppResult<CodexSqliteStatus> {
    let env = std::env::var("CODEX_SQLITE_HOME").ok();
    inspect_codex_sqlite_status_with_env(codex, env.as_deref(), sqlite_dir)
}

fn inspect_codex_sqlite_status_with_env(
    codex: &Path,
    env: Option<&str>,
    sqlite_dir: Option<&str>,
) -> AppResult<CodexSqliteStatus> {
    let root = if codex.is_absolute() || looks_like_wsl_unc_path(codex) {
        normalize_database_path(codex)?
    } else {
        normalize_database_path(&std::env::current_dir()?.join(codex))?
    };
    let nested = root.join("sqlite");
    let root_db = root.join("state_5.sqlite");
    let nested_db = nested.join("state_5.sqlite");
    let root_exists = root_db.try_exists().unwrap_or(false);
    let nested_exists = nested_db.try_exists().unwrap_or(false);
    let dual_detected = root_exists && nested_exists;

    let (active_path, source, ambiguous) =
        match resolve_codex_sqlite_dir_detailed(codex, env, Some(sqlite_dir)) {
            Ok((dir, source, _)) => (Some(dir), source.to_string(), false),
            Err(AppError::InvalidCodexDir(_)) if dual_detected => {
                (None, "ambiguous".to_string(), true)
            }
            Err(error) => return Err(error),
        };

    let mut candidates = Vec::new();
    for (dir, db) in [(&root, &root_db), (&nested, &nested_db)] {
        if db.is_file() {
            let active = active_path
                .as_ref()
                .is_some_and(|resolved| paths_match(resolved, dir));
            candidates.push(CodexSqliteCandidate {
                dir: strip_verbatim(&dir.to_string_lossy()),
                db_path: strip_verbatim(&db.to_string_lossy()),
                modified_at: sqlite_effective_mtime_secs(db).unwrap_or(0),
                threads_count: crate::state_db::count_threads_at(db).ok(),
                active,
            });
        }
    }
    if let Some(active) = active_path.as_ref() {
        if !candidates
            .iter()
            .any(|c| paths_match(active, Path::new(&c.dir)))
        {
            let custom_db = active.join("state_5.sqlite");
            if custom_db.is_file() {
                candidates.push(CodexSqliteCandidate {
                    dir: strip_verbatim(&active.to_string_lossy()),
                    db_path: strip_verbatim(&custom_db.to_string_lossy()),
                    modified_at: sqlite_effective_mtime_secs(&custom_db).unwrap_or(0),
                    threads_count: crate::state_db::count_threads_at(&custom_db).ok(),
                    active: true,
                });
            }
        }
    }
    candidates.sort_by(|left, right| {
        right
            .modified_at
            .cmp(&left.modified_at)
            .then_with(|| right.active.cmp(&left.active))
    });

    Ok(CodexSqliteStatus {
        active_dir: active_path.map(|dir| strip_verbatim(&dir.to_string_lossy())),
        source,
        ambiguous,
        dual_detected,
        candidates,
    })
}

fn read_codex_path_config(codex: &Path) -> AppResult<toml::Table> {
    let path = config_toml_path(codex);
    let content = match std::fs::read_to_string(&path) {
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(toml::Table::new()),
        Err(error) => return Err(error.into()),
    };
    toml::from_str::<toml::Table>(&content).map_err(|error| {
        AppError::InvalidCodexDir(format!(
            "无法解析 {}，未选择或修改数据库: {}",
            path.display(),
            error.message()
        ))
    })
}

fn configured_path(codex: &Path, config: &toml::Table, key: &str) -> AppResult<Option<PathBuf>> {
    let Some(value) = config.get(key) else {
        return Ok(None);
    };
    let raw = value
        .as_str()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            AppError::InvalidCodexDir(format!("config.toml 的 {key} 必须是非空路径字符串"))
        })?;
    absolute_codex_path(codex, raw, codex).map(Some)
}

fn absolute_codex_path(codex: &Path, raw: &str, base: &Path) -> AppResult<PathBuf> {
    let expanded =
        if raw == "~" || raw.starts_with("~/") || (cfg!(windows) && raw.starts_with("~\\")) {
            // A WSL home selected through UNC belongs to a different OS user. Do not
            // expand its tilde against the Windows user's home directory.
            if is_wsl_unc_path(codex) {
                return Err(AppError::InvalidCodexDir(
                    "WSL 数据目录的路径配置请使用绝对 Linux 路径，不能在 Windows 中展开 ~".into(),
                ));
            }
            let home = dirs::home_dir().ok_or_else(|| AppError::Path("无法确定用户目录".into()))?;
            home.join(raw.get(2..).unwrap_or(""))
        } else if looks_like_wsl_unc_path(Path::new(raw)) {
            PathBuf::from(raw)
        } else {
            match wsl_unc_mapping(codex).filter(|_| raw.starts_with('/')) {
                Some(mapping) => mapping.host_path_for_linux_path(raw),
                None => PathBuf::from(raw),
            }
        };
    if expanded.is_absolute() || looks_like_wsl_unc_path(&expanded) {
        return normalize_database_path(&expanded);
    }
    let base = if base.is_absolute() || is_wsl_unc_path(base) {
        base.to_path_buf()
    } else {
        std::env::current_dir()?.join(base)
    };
    normalize_database_path(&base.join(expanded))
}

fn looks_like_wsl_unc_path(path: &Path) -> bool {
    let raw = strip_verbatim(&path.to_string_lossy())
        .replace('/', "\\")
        .to_ascii_lowercase();
    raw.starts_with(r"\\wsl.localhost\") || raw.starts_with(r"\\wsl$\")
}

fn normalize_database_path(path: &Path) -> AppResult<PathBuf> {
    // Keep UNC classification reliable even on non-Windows hosts used by tests.
    let normalized = strip_verbatim(&path.to_string_lossy()).replace('/', "\\");
    if let Some(rest) = normalized.strip_prefix(r"\\") {
        let mut parts = rest.split('\\').filter(|part| !part.is_empty());
        if let (Some(server), Some(distro)) = (parts.next(), parts.next()) {
            if server.eq_ignore_ascii_case("wsl.localhost") || server.eq_ignore_ascii_case("wsl$") {
                let mut segments = Vec::new();
                for part in parts {
                    match part {
                        "." => {}
                        ".." => {
                            segments.pop();
                        }
                        value => segments.push(value),
                    }
                }
                let mut out = format!(r"\\{}\{}", server, distro);
                for part in segments {
                    out.push('\\');
                    out.push_str(part);
                }
                return Ok(PathBuf::from(out));
            }
        }
    }
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            component => out.push(component.as_os_str()),
        }
    }
    Ok(out)
}

pub fn config_toml_path(codex: &Path) -> PathBuf {
    codex.join("config.toml")
}

/// Codex App 的 Electron 全局状态文件：维护当前的本地项目定义、会话项目归属和
/// project-order；写回时保留应用拥有的其他未知字段。只更新 rollout/SQLite cwd 时，
/// 官方 App 的左侧项目列表不会把会话移动到目标项目。
pub fn codex_global_state_json_path(codex: &Path) -> PathBuf {
    codex.join(".codex-global-state.json")
}

/// 新版 Codex Desktop（2026-11 起）使用的 SQLite 全局状态库（`settings(scope, key, value)`）。
pub fn codex_global_state_sqlite_path(codex: &Path) -> PathBuf {
    codex.join(".codex-global-state.sqlite")
}

/// manager 自己维护的家族树元数据文件（Codex 原生不感知）。
pub fn family_store_path(codex: &Path) -> PathBuf {
    codex.join("session_family.json")
}

/// CC Sessions 自己维护的归档来源登记，Codex/Claude 原生均不读取。
/// 放在 codex_home 根目录（与 session_family.json 平级），不放 sessions/ 或
/// archived_sessions/——官方 `codex doctor` 的 scan_rollout_files 会扫描这两个根。
pub fn archive_ledger_path(codex: &Path) -> PathBuf {
    codex.join("archive_ledger.json")
}

/// CC Sessions 自己维护的转换来源登记，Codex/Claude 原生均不读取。
pub fn session_provenance_path(codex: &Path) -> PathBuf {
    codex.join("session_provenance.json")
}

/// 从 rollout 绝对路径推算相对于 codex_dir 的相对路径。
/// 若不是 codex 子路径则返回 `sessions/<basename>`（保底）。
#[allow(dead_code)]
pub fn rollout_relpath(abs: &str, codex: &Path) -> PathBuf {
    let abs_clean = strip_verbatim(abs);
    let codex_clean = strip_verbatim(&codex.to_string_lossy());
    let abs_p = PathBuf::from(&abs_clean);
    let cx_p = PathBuf::from(&codex_clean);
    match abs_p.strip_prefix(&cx_p) {
        Ok(rel) => rel.to_path_buf(),
        Err(_) => abs_p
            .file_name()
            .map(|n| PathBuf::from("sessions").join(n))
            .unwrap_or_else(|| PathBuf::from("sessions/unknown.jsonl")),
    }
}

/// 机器标识：优先取环境变量 `CSM_MACHINE_LABEL`，否则用 hostname/COMPUTERNAME。
pub fn machine_label() -> String {
    if let Ok(v) = std::env::var("CSM_MACHINE_LABEL") {
        if !v.trim().is_empty() {
            return sanitize_slug(v.trim());
        }
    }
    if let Ok(v) = std::env::var("COMPUTERNAME") {
        if !v.trim().is_empty() {
            return sanitize_slug(v.trim());
        }
    }
    if let Ok(v) = std::env::var("HOSTNAME") {
        if !v.trim().is_empty() {
            return sanitize_slug(v.trim());
        }
    }
    "unknown-machine".into()
}

/// 把任意字符串变成跨平台安全的文件/目录名片段。
pub fn sanitize_slug(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        let ok = c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.');
        out.push(if ok { c } else { '_' });
    }
    if out.is_empty() {
        "_".into()
    } else {
        out
    }
}

/// 校验外部 manifest / zip 中声明的相对路径，拒绝绝对路径和目录穿越。
pub fn checked_relative_path(raw: &str) -> AppResult<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(AppError::Path("相对路径不能为空".into()));
    }
    if trimmed.contains('\0') {
        return Err(AppError::Path(format!("路径包含 NUL 字符: {raw}")));
    }
    if trimmed.starts_with('/') || trimmed.starts_with('\\') {
        return Err(AppError::Path(format!("拒绝绝对路径: {raw}")));
    }

    let normalized = trimmed.replace('\\', "/");
    let bytes = normalized.as_bytes();
    if bytes.len() >= 2 && bytes[1] == b':' && bytes[0].is_ascii_alphabetic() {
        return Err(AppError::Path(format!("拒绝 Windows 盘符路径: {raw}")));
    }

    let mut out = PathBuf::new();
    for segment in normalized.split('/') {
        if segment.is_empty() || segment == "." {
            continue;
        }
        if segment == ".." {
            return Err(AppError::Path(format!("拒绝目录穿越路径: {raw}")));
        }
        if segment.contains(':') {
            return Err(AppError::Path(format!("路径片段包含冒号: {raw}")));
        }
        if segment.chars().any(|c| c.is_control()) {
            return Err(AppError::Path(format!("路径包含控制字符: {raw}")));
        }
        out.push(segment);
    }

    if out.as_os_str().is_empty() {
        return Err(AppError::Path(format!("相对路径无有效片段: {raw}")));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    struct SqliteFixture(PathBuf);

    impl SqliteFixture {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "cc-sqlite-layout-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::fs::create_dir_all(path.join("sqlite")).unwrap();
            Self(path)
        }
        fn touch(&self, path: &str) {
            std::fs::write(self.0.join(path), []).unwrap();
        }
        fn config(&self, value: &str) {
            std::fs::write(self.0.join("config.toml"), value).unwrap();
        }
    }
    impl Drop for SqliteFixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn resolves_root_and_nested_sqlite_without_rebasing_codex_home() -> AppResult<()> {
        let f = SqliteFixture::new();
        assert_eq!(resolve_codex_sqlite_dir(&f.0, None)?, f.0);
        f.touch("state_5.sqlite");
        assert_eq!(resolve_codex_sqlite_dir(&f.0, None)?, f.0);
        std::fs::remove_file(f.0.join("state_5.sqlite"))?;
        f.touch("sqlite/state_5.sqlite");
        assert_eq!(resolve_codex_sqlite_dir(&f.0, None)?, f.0.join("sqlite"));
        assert_eq!(sessions_dir(&f.0), f.0.join("sessions"));
        assert_eq!(session_index_path(&f.0), f.0.join("session_index.jsonl"));
        assert_eq!(config_toml_path(&f.0), f.0.join("config.toml"));
        Ok(())
    }

    #[test]
    fn rejects_ambiguous_databases_until_explicitly_configured() -> AppResult<()> {
        let f = SqliteFixture::new();
        f.touch("state_5.sqlite");
        f.touch("sqlite/state_5.sqlite");
        let error = resolve_codex_sqlite_dir(&f.0, None)
            .unwrap_err()
            .to_string();
        assert!(error.contains("同时找到") && error.contains("sqlite_home"));
        f.config("sqlite_home = 'sqlite'");
        assert_eq!(resolve_codex_sqlite_dir(&f.0, None)?, f.0.join("sqlite"));
        Ok(())
    }

    #[test]
    fn sqlite_config_precedes_environment_and_missing_paths_do_not_fall_back() -> AppResult<()> {
        let f = SqliteFixture::new();
        f.touch("state_5.sqlite");
        f.config("sqlite_home = 'missing'");
        assert_eq!(
            resolve_codex_sqlite_dir(&f.0, Some("other"))?,
            f.0.join("missing")
        );
        assert!(!f.0.join("missing").exists());
        Ok(())
    }

    #[test]
    fn external_sqlite_home_does_not_rebase_config_or_sessions() -> AppResult<()> {
        let home = SqliteFixture::new();
        let database = SqliteFixture::new();
        home.config("model_provider = 'custom'");
        // A Windows-side DB must not win over the WSL engine's explicit path.
        home.touch("state_5.sqlite");
        database.touch("state_5.sqlite");
        database.touch("thread_history_1.sqlite");
        assert_eq!(
            resolve_codex_sqlite_dir(&home.0, database.0.to_str())?,
            database.0
        );
        assert_eq!(config_toml_path(&home.0), home.0.join("config.toml"));
        assert_eq!(sessions_dir(&home.0), home.0.join("sessions"));
        assert_eq!(
            session_index_path(&home.0),
            home.0.join("session_index.jsonl")
        );
        assert_eq!(
            read_codex_path_config(&home.0)?["model_provider"].as_str(),
            Some("custom")
        );
        Ok(())
    }

    #[test]
    fn sqlite_environment_is_trimmed_and_relative_to_process_cwd() -> AppResult<()> {
        let f = SqliteFixture::new();
        assert_eq!(
            resolve_codex_sqlite_dir(&f.0, Some("  custom-db  "))?,
            std::env::current_dir()?.join("custom-db")
        );
        assert_eq!(resolve_codex_sqlite_dir(&f.0, Some("  "))?, f.0);
        Ok(())
    }

    #[test]
    fn sqlite_config_preserves_path_whitespace_and_resolves_against_home() -> AppResult<()> {
        let f = SqliteFixture::new();
        f.config("sqlite_home = ' database with spaces '");
        assert_eq!(
            resolve_codex_sqlite_dir(&f.0, None)?,
            f.0.join(" database with spaces ")
        );
        Ok(())
    }

    #[test]
    fn sqlite_resolution_rejects_invalid_config_without_fallback() {
        let f = SqliteFixture::new();
        f.touch("state_5.sqlite");
        for config in ["sqlite_home = 123", "sqlite_home = ''", "broken = ["] {
            f.config(config);
            assert!(resolve_codex_sqlite_dir(&f.0, None).is_err());
        }
    }

    #[test]
    fn sqlite_config_maps_linux_absolute_paths_to_selected_wsl_distro() -> AppResult<()> {
        let codex = Path::new(r"\\wsl.localhost\Ubuntu\home\alice\.codex");
        assert_eq!(
            absolute_codex_path(codex, "/home/alice/.codex/sqlite", codex)?,
            PathBuf::from(r"\\wsl.localhost\Ubuntu\home\alice\.codex\sqlite")
        );
        assert!(absolute_codex_path(codex, "~/db", codex).is_err());
        let relative = absolute_codex_path(codex, "../sqlite/./db/..", codex)?;
        assert_eq!(
            relative,
            PathBuf::from(r"\\wsl.localhost\Ubuntu\home\alice\sqlite")
        );
        assert!(is_wsl_unc_path(&relative));
        Ok(())
    }

    #[test]
    fn maps_linux_paths_under_wsl_unc_root() {
        let codex = Path::new(r"\\wsl.localhost\Ubuntu\home\alice\.codex");
        let mapped =
            host_path_string_from_codex_record(codex, "/home/alice/.codex/sessions/a.jsonl");

        assert_eq!(
            mapped,
            r"\\wsl.localhost\Ubuntu\home\alice\.codex\sessions\a.jsonl"
        );
    }

    #[test]
    fn maps_linux_paths_under_wsl_dollar_unc_root() {
        let codex = Path::new(r"\\wsl$\Ubuntu\home\alice\.codex");
        let mapped = host_path_string_from_codex_record(codex, "/home/alice/project");

        assert_eq!(mapped, r"\\wsl$\Ubuntu\home\alice\project");
    }

    #[test]
    fn leaves_non_wsl_linux_paths_unchanged() {
        let codex = Path::new(r"C:\Users\alice\.codex");
        let mapped = host_path_string_from_codex_record(codex, "/home/alice/.codex/a.jsonl");

        assert_eq!(mapped, r"/home/alice/.codex/a.jsonl");
    }

    #[test]
    fn maps_wsl_host_paths_back_to_linux_records() -> AppResult<()> {
        let codex = Path::new(r"\\wsl.localhost\Ubuntu\home\alice\.codex");
        let host = Path::new(r"\\wsl.localhost\Ubuntu\home\alice\project");

        assert_eq!(
            codex_record_path_from_host(codex, host)?,
            "/home/alice/project"
        );
        Ok(())
    }

    #[test]
    fn maps_wsl_host_paths_across_unc_aliases_and_ascii_case() -> AppResult<()> {
        let codex = Path::new(r"\\wsl$\Ubuntu\home\alice\.codex");
        let host = Path::new(r"\\WSL.LOCALHOST\ubuntu\home\alice\project");

        assert_eq!(
            codex_record_path_from_host(codex, host)?,
            "/home/alice/project"
        );
        Ok(())
    }

    #[test]
    fn rejects_host_paths_outside_the_selected_wsl_distro() {
        let codex = Path::new(r"\\wsl$\Ubuntu\home\alice\.codex");
        let host = Path::new(r"C:\work\project");

        assert!(codex_record_path_from_host(codex, host).is_err());

        let other_distro = Path::new(r"\\wsl.localhost\Ubuntu-Preview\home\alice\project");
        assert!(codex_record_path_from_host(codex, other_distro).is_err());

        let unicode_distro = Path::new(r"\\wsl.localhost\发行版\home\alice\project");
        assert!(codex_record_path_from_host(codex, unicode_distro).is_err());

        let traversal = Path::new(r"\\wsl.localhost\Ubuntu\home\alice\..\bob\project");
        assert!(codex_record_path_from_host(codex, traversal).is_err());
    }

    #[test]
    fn prefers_newer_non_wsl_root_db_over_stale_nested_copy_and_supports_override() -> AppResult<()>
    {
        use rusqlite::Connection;
        use std::fs::{File, FileTimes};
        use std::time::{Duration, SystemTime};

        let f = SqliteFixture::new();
        let root_db = f.0.join("state_5.sqlite");
        let nested_db = f.0.join("sqlite/state_5.sqlite");

        for (db, id) in [(&root_db, "root-1"), (&nested_db, "nested-1")] {
            let conn = Connection::open(db)?;
            conn.execute_batch(&format!(
                "CREATE TABLE threads (id TEXT); INSERT INTO threads VALUES ('{id}');"
            ))?;
        }
        let now = SystemTime::now();
        let stale = now - Duration::from_secs(3600);
        File::options()
            .write(true)
            .open(&nested_db)?
            .set_times(FileTimes::new().set_modified(stale))?;
        File::options()
            .write(true)
            .open(&root_db)?
            .set_times(FileTimes::new().set_modified(now))?;

        let (resolved, source, dual) = resolve_codex_sqlite_dir_detailed(&f.0, None, None)?;
        assert_eq!(resolved, f.0);
        assert_eq!(source, "auto_default_root");
        assert!(dual);

        let status = inspect_codex_sqlite_status_with_env(&f.0, None, None)?;
        assert!(status.dual_detected);
        assert!(!status.ambiguous);
        assert_eq!(status.source, "auto_default_root");
        assert_eq!(status.candidates.len(), 2);
        assert!(status.candidates[0].active);
        assert_eq!(status.candidates[0].threads_count, Some(1));

        // Explicit CC Sessions override selects sqlite/ when neither config.toml nor env is set.
        set_codex_sqlite_override(&f.0, Some(Path::new("sqlite")));
        let (override_dir, override_src, _) = resolve_codex_sqlite_dir_detailed(&f.0, None, None)?;
        assert_eq!(override_dir, f.0.join("sqlite"));
        assert_eq!(override_src, "settings");

        // CODEX_SQLITE_HOME still outranks CC Sessions override.
        let (env_dir, env_src, _) =
            resolve_codex_sqlite_dir_detailed(&f.0, Some(f.0.to_str().unwrap()), None)?;
        assert_eq!(env_dir, f.0);
        assert_eq!(env_src, "env");
        set_codex_sqlite_override(&f.0, None);

        // If sqlite/ is newer than root, auto mode remains ambiguous until user chooses.
        File::options()
            .write(true)
            .open(&root_db)?
            .set_times(FileTimes::new().set_modified(stale))?;
        File::options()
            .write(true)
            .open(&nested_db)?
            .set_times(FileTimes::new().set_modified(now))?;
        assert!(resolve_codex_sqlite_dir_detailed(&f.0, None, None).is_err());
        let ambiguous = inspect_codex_sqlite_status_with_env(&f.0, None, None)?;
        assert!(ambiguous.ambiguous);
        assert!(ambiguous.dual_detected);
        assert!(ambiguous.active_dir.is_none());
        assert_eq!(ambiguous.candidates.len(), 2);

        Ok(())
    }

    #[test]
    fn dual_db_unreadable_candidate_must_not_make_the_other_database_win() -> AppResult<()> {
        let f = SqliteFixture::new();
        fs::write(f.0.join("state_5.sqlite"), b"not a sqlite database")?;
        rusqlite::Connection::open(f.0.join("sqlite/state_5.sqlite"))?.execute_batch(
            "CREATE TABLE threads (updated_at INTEGER); INSERT INTO threads VALUES (1234);",
        )?;
        let status = inspect_codex_sqlite_status_with_env(&f.0, None, None)?;
        assert!(status.ambiguous);
        assert!(status.active_dir.is_none());
        Ok(())
    }

    #[test]
    fn dual_db_large_wal_probe_does_not_create_source_shm() -> AppResult<()> {
        let f = SqliteFixture::new();
        let source = rusqlite::Connection::open(f.0.join("seed.sqlite"))?;
        source.execute_batch(
            "PRAGMA journal_mode=WAL;
             CREATE TABLE threads (updated_at INTEGER);
             PRAGMA wal_checkpoint(TRUNCATE);
             INSERT INTO threads VALUES (4321);",
        )?;
        let db = f.0.join("sqlite/state_5.sqlite");
        fs::copy(f.0.join("seed.sqlite"), &db)?;
        fs::copy(
            f.0.join("seed.sqlite-wal"),
            f.0.join("sqlite/state_5.sqlite-wal"),
        )?;
        fs::OpenOptions::new()
            .write(true)
            .open(&db)?
            .set_len(65 * 1024 * 1024)?;
        rusqlite::Connection::open(f.0.join("state_5.sqlite"))?.execute_batch(
            "CREATE TABLE threads (updated_at INTEGER); INSERT INTO threads VALUES (1234);",
        )?;
        let status = inspect_codex_sqlite_status_with_env(&f.0, None, None)?;
        assert!(!f.0.join("sqlite/state_5.sqlite-shm").exists());
        assert!(status.ambiguous);
        Ok(())
    }

    #[test]
    fn dual_db_content_fingerprints_resolve_by_priority_without_touching_shm_or_mtime(
    ) -> AppResult<()> {
        use rusqlite::Connection;
        use std::fs::{File, FileTimes};
        use std::time::{Duration, SystemTime};

        let now = SystemTime::now();
        let stale = now - Duration::from_secs(7200);
        let set_mtime = |path: &Path, time: SystemTime| -> AppResult<()> {
            File::options()
                .write(true)
                .open(path)?
                .set_times(FileTimes::new().set_modified(time))?;
            Ok(())
        };

        // 1) Migration version 64 vs 37 beats stale file mtime AND never creates/touches -shm.
        {
            let f = SqliteFixture::new();
            let root_db = f.0.join("state_5.sqlite");
            let nested_db = f.0.join("sqlite/state_5.sqlite");
            {
                let c = Connection::open(&root_db)?;
                c.execute_batch(
                    "PRAGMA journal_mode=WAL;
                     CREATE TABLE _sqlx_migrations (version BIGINT PRIMARY KEY, success BOOLEAN);
                     INSERT INTO _sqlx_migrations VALUES (64, 1);
                     CREATE TABLE threads (id TEXT PRIMARY KEY, updated_at INTEGER, updated_at_ms INTEGER);
                     INSERT INTO threads VALUES ('t-root', 1797242000, 1797242000000);",
                )?;
            }
            {
                let c = Connection::open(&nested_db)?;
                c.execute_batch(
                    "PRAGMA journal_mode=WAL;
                     CREATE TABLE _sqlx_migrations (version BIGINT PRIMARY KEY, success BOOLEAN);
                     INSERT INTO _sqlx_migrations VALUES (37, 1);
                     CREATE TABLE threads (id TEXT PRIMARY KEY, updated_at INTEGER, updated_at_ms INTEGER);
                     INSERT INTO threads VALUES ('t-old', 1781674000, 1781674000000);",
                )?;
            }
            // Deliberately make nested DB file mtime NEWER than root to verify content wins over mtime.
            set_mtime(&root_db, stale)?;
            set_mtime(&nested_db, now)?;
            let nested_shm = PathBuf::from(format!("{}-shm", nested_db.to_string_lossy()));
            let _ = std::fs::remove_file(&nested_shm);
            let root_mtime_before = std::fs::metadata(&root_db)?.modified()?;
            let nested_mtime_before = std::fs::metadata(&nested_db)?.modified()?;

            let (chosen, source, dual) = resolve_codex_sqlite_dir_detailed(&f.0, None, None)?;
            assert_eq!(chosen, f.0);
            assert_eq!(source, "auto_default_root");
            assert!(dual);

            let status = inspect_codex_sqlite_status_with_env(&f.0, None, None)?;
            assert!(!status.ambiguous);
            assert_eq!(status.source, "auto_default_root");

            assert!(
                !nested_shm.exists(),
                "read-only probe must never create -shm on stale nested WAL db"
            );
            assert_eq!(std::fs::metadata(&root_db)?.modified()?, root_mtime_before);
            assert_eq!(
                std::fs::metadata(&nested_db)?.modified()?,
                nested_mtime_before
            );
        }

        // 2) Stuck backfill_state='running' loses to completed DB even with higher migration/mtime.
        {
            let f = SqliteFixture::new();
            let root_db = f.0.join("state_5.sqlite");
            let nested_db = f.0.join("sqlite/state_5.sqlite");
            {
                let c = Connection::open(&root_db)?;
                c.execute_batch(
                    "CREATE TABLE backfill_state (id INTEGER PRIMARY KEY, status TEXT);
                     INSERT INTO backfill_state VALUES (1, 'running');
                     CREATE TABLE _sqlx_migrations (version BIGINT PRIMARY KEY, success BOOLEAN);
                     INSERT INTO _sqlx_migrations VALUES (64, 1);
                     CREATE TABLE threads (id TEXT PRIMARY KEY);",
                )?;
            }
            {
                let c = Connection::open(&nested_db)?;
                c.execute_batch(
                    "CREATE TABLE backfill_state (id INTEGER PRIMARY KEY, status TEXT);
                     INSERT INTO backfill_state VALUES (1, 'complete');
                     CREATE TABLE _sqlx_migrations (version BIGINT PRIMARY KEY, success BOOLEAN);
                     INSERT INTO _sqlx_migrations VALUES (37, 1);
                     CREATE TABLE threads (id TEXT PRIMARY KEY);
                     INSERT INTO threads VALUES ('t-nested');",
                )?;
            }
            let (chosen, source, dual) = resolve_codex_sqlite_dir_detailed(&f.0, None, None)?;
            assert_eq!(chosen, f.0.join("sqlite"));
            assert_eq!(source, "auto_nested");
            assert!(dual);
        }

        // 3) Same migration version: newer MAX(COALESCE(updated_at_ms, updated_at * 1000)) wins.
        {
            let f = SqliteFixture::new();
            let root_db = f.0.join("state_5.sqlite");
            let nested_db = f.0.join("sqlite/state_5.sqlite");
            for (db, updated_ms) in [
                (&root_db, 1_790_000_000_000i64),
                (&nested_db, 1_795_000_000_000i64),
            ] {
                let c = Connection::open(db)?;
                c.execute_batch(&format!(
                    "CREATE TABLE _sqlx_migrations (version BIGINT PRIMARY KEY, success BOOLEAN);
                     INSERT INTO _sqlx_migrations VALUES (64, 1);
                     CREATE TABLE threads (id TEXT PRIMARY KEY, updated_at INTEGER, updated_at_ms INTEGER);
                     INSERT INTO threads VALUES ('t1', 0, {updated_ms});"
                ))?;
            }
            set_mtime(&nested_db, stale)?;
            set_mtime(&root_db, now)?;
            let (chosen, source, _) = resolve_codex_sqlite_dir_detailed(&f.0, None, None)?;
            assert_eq!(chosen, f.0.join("sqlite"));
            assert_eq!(source, "auto_nested");
        }

        // 4) Equal migration & timestamp: sqlite/codex.db local_thread_catalog hit rate breaks tie.
        {
            let f = SqliteFixture::new();
            let root_db = f.0.join("state_5.sqlite");
            let nested_db = f.0.join("sqlite/state_5.sqlite");
            let catalog_db = f.0.join("sqlite/codex.db");
            for (db, tid) in [(&root_db, "active-1"), (&nested_db, "old-1")] {
                let c = Connection::open(db)?;
                c.execute_batch(&format!(
                    "CREATE TABLE _sqlx_migrations (version BIGINT PRIMARY KEY, success BOOLEAN);
                     INSERT INTO _sqlx_migrations VALUES (64, 1);
                     CREATE TABLE threads (id TEXT PRIMARY KEY, updated_at_ms INTEGER);
                     INSERT INTO threads VALUES ('{tid}', 1795000000000);"
                ))?;
            }
            {
                let c = Connection::open(&catalog_db)?;
                c.execute_batch(
                    "CREATE TABLE local_thread_catalog (host_id TEXT, thread_id TEXT, source_updated_at REAL);
                     INSERT INTO local_thread_catalog VALUES ('local', 'active-1', 1795000000.0);",
                )?;
            }
            set_mtime(&root_db, stale)?;
            set_mtime(&nested_db, now)?;
            let (chosen, source, _) = resolve_codex_sqlite_dir_detailed(&f.0, None, None)?;
            assert_eq!(chosen, f.0);
            assert_eq!(source, "auto_default_root");
        }

        // 5) WSL UNC paths remain strictly fail-closed in auto mode.
        let wsl_root = Path::new(r"\\wsl.localhost\Ubuntu\home\alice\.codex");
        assert!(resolve_dual_sqlite_candidate(
            wsl_root,
            &wsl_root.join("state_5.sqlite"),
            &wsl_root.join("sqlite"),
            &wsl_root.join("sqlite/state_5.sqlite"),
        )
        .is_none());

        Ok(())
    }
}
