//! OpenCode SQLite 会话上下文编辑。
//!
//! OpenCode 把消息与内容块保存在 `opencode.db`，不能复用 JSONL 会话编辑器。
//! 本模块只快照和替换目标 session 的 message / part 行，绝不整库覆盖。

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use rusqlite::{params, Connection, OpenFlags, Transaction, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::atomic_file;
use crate::error::{AppError, AppResult};
use crate::models::{
    DeletePlan, DeletePlanLine, EditApplyReport, EditHistory, EditHistoryEntry, EditSnapshotInfo,
    PreviewEvent,
};
use crate::paths;

mod recovery;
pub use recovery::{dismiss_conflict, reconcile};

const SNAPSHOT_VERSION: u32 = 1;
const JOURNAL_VERSION: u32 = 1;
const REASON_SELECTED: &str = "selected";
const REASON_CONTEXT_MESSAGE: &str = "context_message";

#[cfg(test)]
thread_local! {
    static FAIL_JOURNAL: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct StoredMessage {
    id: String,
    session_id: String,
    time_created: i64,
    time_updated: i64,
    data: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct StoredPart {
    id: String,
    message_id: String,
    session_id: String,
    time_created: i64,
    time_updated: i64,
    data: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SessionSnapshot {
    version: u32,
    database_path: String,
    session_id: String,
    captured_at: String,
    messages: Vec<StoredMessage>,
    parts: Vec<StoredPart>,
    hash: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct JournalEntry {
    op_id: String,
    ts: String,
    kind: String,
    provider: String,
    session_id: String,
    rollout_path: String,
    description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    base_description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    base_snapshot: Option<String>,
    before_hash: String,
    after_hash: String,
    before_snapshot: String,
    after_snapshot: String,
    changes: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct JournalFile {
    version: u32,
    entries: Vec<JournalEntry>,
}

impl Default for JournalFile {
    fn default() -> Self {
        Self {
            version: JOURNAL_VERSION,
            entries: Vec::new(),
        }
    }
}

struct DeleteExpansion {
    plan: DeletePlan,
    message_ids: BTreeSet<String>,
    part_count: u32,
}

#[derive(Debug)]
struct EventRef {
    part_id: String,
    message_id: String,
    part_type: String,
}

fn now_rfc3339() -> String {
    chrono::Utc::now().to_rfc3339()
}

fn sha_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

fn snapshot_hash(messages: &[StoredMessage], parts: &[StoredPart]) -> AppResult<String> {
    Ok(sha_hex(&serde_json::to_vec(&(messages, parts))?))
}

fn edit_dir(backup_dir: &str, session_id: &str) -> PathBuf {
    PathBuf::from(paths::strip_verbatim(backup_dir))
        .join("session-edits")
        .join(format!("opencode-{}", paths::sanitize_slug(session_id)))
}

fn journal_path(dir: &Path) -> PathBuf {
    dir.join("journal.json")
}

fn resolve_context(locator: &str, session_id: &str) -> AppResult<(PathBuf, String)> {
    let (database_path, locator_session_id) = crate::opencode_sessions::resolve_locator(locator)?;
    if locator_session_id != session_id {
        return Err(AppError::Other(format!(
            "OpenCode 会话定位符与目标会话不一致: {locator_session_id} != {session_id}"
        )));
    }
    Ok((database_path, locator_session_id))
}

fn open_readonly(path: &Path) -> AppResult<Connection> {
    Ok(Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?)
}

fn open_writable(path: &Path) -> AppResult<Connection> {
    let connection = Connection::open(path)?;
    connection.busy_timeout(Duration::from_secs(5))?;
    connection.execute_batch("PRAGMA foreign_keys = ON")?;
    Ok(connection)
}

const SESSION_MESSAGE_V2_BLOCKED_REASON: &str =
    "该 OpenCode 会话使用 session_message 新格式，暂不支持编辑或删除消息";
const MISSING_V1_TABLES_BLOCKED_REASON: &str =
    "该 OpenCode 数据库使用新版表结构（缺少传统 session/message/part 表），暂不支持编辑或删除消息";

/// 参照 `opencode_fork.rs`，拒绝在 `session_message` 新 schema 会话上执行旧版 message/part 写入。
fn ensure_editable_v1_schema(connection: &Connection, session_id: &str) -> AppResult<()> {
    if crate::opencode_sessions::session_uses_v2_messages(connection, session_id)? {
        return Err(AppError::Other(SESSION_MESSAGE_V2_BLOCKED_REASON.into()));
    }
    if !crate::opencode_sessions::legacy_edit_tables_exist(connection)? {
        return Err(AppError::Other(MISSING_V1_TABLES_BLOCKED_REASON.into()));
    }
    Ok(())
}

fn load_snapshot(
    connection: &Connection,
    database_path: &Path,
    session_id: &str,
) -> AppResult<SessionSnapshot> {
    let exists = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM session WHERE id = ?1)",
        [session_id],
        |row| row.get::<_, bool>(0),
    )?;
    if !exists {
        return Err(AppError::NotFound(format!(
            "OpenCode 会话不存在: {session_id}"
        )));
    }

    let mut message_statement = connection.prepare(
        "SELECT id, session_id, time_created, time_updated, data
         FROM message WHERE session_id = ?1 ORDER BY time_created ASC, id ASC",
    )?;
    let messages = message_statement
        .query_map([session_id], |row| {
            Ok(StoredMessage {
                id: row.get(0)?,
                session_id: row.get(1)?,
                time_created: row.get(2)?,
                time_updated: row.get(3)?,
                data: row.get(4)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    drop(message_statement);

    let mut part_statement = connection.prepare(
        "SELECT id, message_id, session_id, time_created, time_updated, data
         FROM part WHERE session_id = ?1 ORDER BY time_created ASC, id ASC",
    )?;
    let parts = part_statement
        .query_map([session_id], |row| {
            Ok(StoredPart {
                id: row.get(0)?,
                message_id: row.get(1)?,
                session_id: row.get(2)?,
                time_created: row.get(3)?,
                time_updated: row.get(4)?,
                data: row.get(5)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;

    let hash = snapshot_hash(&messages, &parts)?;
    Ok(SessionSnapshot {
        version: SNAPSHOT_VERSION,
        database_path: database_path.to_string_lossy().into_owned(),
        session_id: session_id.to_string(),
        captured_at: now_rfc3339(),
        messages,
        parts,
        hash,
    })
}

fn validate_snapshot(snapshot: &SessionSnapshot) -> AppResult<()> {
    if snapshot.version != SNAPSHOT_VERSION {
        return Err(AppError::Other(format!(
            "不支持的 OpenCode 快照版本: {}",
            snapshot.version
        )));
    }
    if snapshot
        .messages
        .iter()
        .any(|message| message.session_id != snapshot.session_id)
        || snapshot
            .parts
            .iter()
            .any(|part| part.session_id != snapshot.session_id)
    {
        return Err(AppError::Other("OpenCode 快照包含其他会话的数据".into()));
    }
    let message_ids = snapshot
        .messages
        .iter()
        .map(|message| message.id.as_str())
        .collect::<BTreeSet<_>>();
    if snapshot
        .parts
        .iter()
        .any(|part| !message_ids.contains(part.message_id.as_str()))
    {
        return Err(AppError::Other("OpenCode 快照包含无主内容块".into()));
    }
    let actual_hash = snapshot_hash(&snapshot.messages, &snapshot.parts)?;
    if actual_hash != snapshot.hash {
        return Err(AppError::Other(
            "OpenCode 快照校验失败，内容可能已损坏".into(),
        ));
    }
    Ok(())
}

fn write_json_absent<T: Serialize>(path: &Path, value: &T) -> AppResult<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    atomic_file::create_with_writer_if_absent(path, |file| {
        serde_json::to_writer_pretty(&mut *file, value)?;
        file.write_all(b"\n")?;
        Ok(())
    })
}

fn replace_json<T: Serialize>(path: &Path, value: &T) -> AppResult<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    if path.is_file() {
        let expected = atomic_file::fingerprint(path)?;
        atomic_file::replace_with_writer_if_unchanged(path, &expected, |file| {
            serde_json::to_writer_pretty(&mut *file, value)?;
            file.write_all(b"\n")?;
            Ok(())
        })
    } else {
        write_json_absent(path, value)
    }
}

fn read_journal(dir: &Path) -> AppResult<JournalFile> {
    let path = journal_path(dir);
    if !path.is_file() {
        return Ok(JournalFile::default());
    }
    let journal: JournalFile = serde_json::from_slice(&fs::read(path)?)?;
    if journal.version != JOURNAL_VERSION {
        return Err(AppError::Other(format!(
            "不支持的 OpenCode 编辑历史版本: {}",
            journal.version
        )));
    }
    Ok(journal)
}

fn write_journal(dir: &Path, journal: &JournalFile) -> AppResult<()> {
    #[cfg(test)]
    if FAIL_JOURNAL.replace(false) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "injected journal failure",
        )
        .into());
    }
    replace_json(&journal_path(dir), journal)
}

fn read_snapshot(path: &Path) -> AppResult<SessionSnapshot> {
    if !path.is_file() {
        return Err(AppError::NotFound(path.to_string_lossy().into_owned()));
    }
    let snapshot: SessionSnapshot = serde_json::from_slice(&fs::read(path)?)?;
    validate_snapshot(&snapshot)?;
    Ok(snapshot)
}

fn unique_public_snapshot_name(dir: &Path, prefix: &str) -> AppResult<String> {
    let timestamp = chrono::Utc::now().timestamp_millis();
    for sequence in 0..1000u32 {
        let suffix = if sequence == 0 {
            String::new()
        } else {
            format!("-{sequence}")
        };
        let name = format!("{prefix}-{timestamp}{suffix}.json");
        if !dir.join(&name).try_exists()? {
            return Ok(name);
        }
    }
    Err(AppError::Other("无法生成唯一的 OpenCode 快照名称".into()))
}

fn ensure_public_snapshot(
    dir: &Path,
    current: &SessionSnapshot,
    journal: &JournalFile,
) -> AppResult<Option<String>> {
    if journal
        .entries
        .last()
        .is_some_and(|entry| entry.after_hash == current.hash)
    {
        return Ok(None);
    }
    let name = unique_public_snapshot_name(dir, "original")?;
    write_json_absent(&dir.join(&name), current)?;
    Ok(Some(name))
}

fn new_op_id(journal_len: usize) -> String {
    format!(
        "op-{}-{}",
        chrono::Utc::now().timestamp_millis(),
        journal_len + 1
    )
}

fn write_operation_snapshot(
    dir: &Path,
    op_id: &str,
    state: &str,
    snapshot: &SessionSnapshot,
) -> AppResult<String> {
    let relative = PathBuf::from("ops").join(format!("{op_id}-{state}.json"));
    write_json_absent(&dir.join(&relative), snapshot)?;
    Ok(relative.to_string_lossy().replace('\\', "/"))
}

fn safe_relative_snapshot_path(dir: &Path, relative: &str) -> AppResult<PathBuf> {
    let path = Path::new(relative);
    if path.is_absolute()
        || path
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err(AppError::Other("编辑历史中的快照路径不合法".into()));
    }
    Ok(dir.join(path))
}

fn safe_public_snapshot_name(name: &str) -> AppResult<()> {
    let path = Path::new(name);
    let mut components = path.components();
    if name.contains('/')
        || name.contains('\\')
        || !matches!(components.next(), Some(Component::Normal(_)))
        || components.next().is_some()
        || path.extension().and_then(|value| value.to_str()) != Some("json")
    {
        return Err(AppError::Other("快照名称不合法".into()));
    }
    Ok(())
}

fn message_value(message: &StoredMessage) -> Value {
    serde_json::from_str(&message.data).unwrap_or(Value::Null)
}

fn message_role(message: &StoredMessage) -> &str {
    let value = message_value(message);
    match value.get("role").and_then(Value::as_str) {
        Some("user") => "user",
        Some("assistant") => "assistant",
        _ => "other",
    }
}

fn message_parent_id(message: &StoredMessage) -> Option<String> {
    message_value(message)
        .get("parentID")
        .and_then(Value::as_str)
        .map(str::to_string)
}

fn event_ref(event: &PreviewEvent) -> Option<EventRef> {
    let raw = event.raw.get("opencode")?;
    Some(EventRef {
        part_id: raw.get("part_id")?.as_str()?.to_string(),
        message_id: raw.get("message_id")?.as_str()?.to_string(),
        part_type: raw.get("part_type")?.as_str()?.to_string(),
    })
}

fn revision(snapshot: &SessionSnapshot) -> String {
    sha_hex(
        format!(
            "{}\0{}\0{}",
            snapshot.database_path, snapshot.session_id, snapshot.hash
        )
        .as_bytes(),
    )
}

fn check_revision(snapshot: &SessionSnapshot, expected: Option<&str>) -> AppResult<()> {
    if expected != Some(revision(snapshot).as_str()) {
        return Err(AppError::Other(
            "[EDIT_CONFLICT] OpenCode 会话已更新或缺少预览版本，请刷新后重新选择".into(),
        ));
    }
    Ok(())
}

fn resolve_targets(
    events: &[PreviewEvent],
    session_id: &str,
    indices: &[usize],
    targets: Option<&[crate::models::SessionEventTarget]>,
) -> AppResult<Vec<usize>> {
    let invalid = || {
        AppError::Other(
            "[EDIT_IDENTITY] OpenCode 操作必须携带匹配的 session/message/part 身份".into(),
        )
    };
    let targets = targets
        .filter(|t| !t.is_empty() && t.len() == indices.len())
        .ok_or_else(invalid)?;
    targets
        .iter()
        .map(|target| {
            let crate::models::SessionEventTarget::OpenCode(target) = target else {
                return Err(invalid());
            };
            if target.session_id != session_id {
                return Err(invalid());
            }
            events
                .iter()
                .find(|event| {
                    event_ref(event).is_some_and(|r| {
                        r.message_id == target.message_id && r.part_id == target.part_id
                    })
                })
                .map(|event| event.index)
                .ok_or_else(invalid)
        })
        .collect()
}

pub fn preview_page(
    locator: &str,
    offset: usize,
    limit: usize,
    expected: Option<&str>,
) -> AppResult<crate::models::PreviewPage> {
    let (database, session) = crate::opencode_sessions::resolve_locator(locator)?;
    let connection = open_readonly(&database)?;
    let tx = connection.unchecked_transaction()?;
    if let Err(blocked) = ensure_editable_v1_schema(&tx, &session) {
        let events = crate::opencode_sessions::load_preview_page(&tx, &session, offset, limit)?;
        return Ok(crate::models::PreviewPage {
            events,
            capability: Some(crate::models::EditCapability {
                revision: String::new(),
                file_sha256: String::new(),
                thread_id: Some(session),
                format: "opencode-v2".into(),
                blocked_reasons: vec![blocked.to_string()],
                diagnostics: Vec::new(),
                content_mappings: Vec::new(),
                projection: None,
            }),
        });
    }
    let snapshot = load_snapshot(&tx, &database, &session)?;
    if expected.is_some() {
        check_revision(&snapshot, expected)?;
    }
    let events = crate::opencode_sessions::load_preview_page(&tx, &session, offset, limit)?;
    Ok(crate::models::PreviewPage {
        events,
        capability: Some(crate::models::EditCapability {
            revision: revision(&snapshot),
            file_sha256: snapshot.hash,
            thread_id: Some(session),
            format: "opencode".into(),
            blocked_reasons: Vec::new(),
            diagnostics: Vec::new(),
            content_mappings: Vec::new(),
            projection: None,
        }),
    })
}

fn expand_delete(
    connection: &Connection,
    database_path: &Path,
    locator: &str,
    session_id: &str,
    line_nos: &[usize],
) -> AppResult<DeleteExpansion> {
    let snapshot = load_snapshot(connection, database_path, session_id)?;
    let events = crate::opencode_sessions::load_preview_events(connection, session_id)?;
    let message_map = snapshot
        .messages
        .iter()
        .map(|message| (message.id.as_str(), message))
        .collect::<HashMap<_, _>>();
    let selected = line_nos.iter().copied().collect::<BTreeSet<_>>();
    let mut message_ids = BTreeSet::new();
    let mut blocked = Vec::new();

    for line_no in &selected {
        let Some(event) = events.iter().find(|event| event.index == *line_no) else {
            blocked.push(format!("事件 {} 不存在", line_no + 1));
            continue;
        };
        let Some(reference) = event_ref(event) else {
            blocked.push(format!("事件 {} 缺少 OpenCode 行标识", line_no + 1));
            continue;
        };
        let Some(message) = message_map.get(reference.message_id.as_str()).copied() else {
            blocked.push(format!("事件 {} 的消息不存在", line_no + 1));
            continue;
        };
        match message_role(message) {
            "user" => {
                message_ids.insert(message.id.clone());
                for candidate in &snapshot.messages {
                    if message_role(candidate) == "assistant"
                        && message_parent_id(candidate).as_deref() == Some(message.id.as_str())
                    {
                        message_ids.insert(candidate.id.clone());
                    }
                }
            }
            "assistant" => {
                if let Some(parent_id) = message_parent_id(message) {
                    for candidate in &snapshot.messages {
                        if message_role(candidate) == "assistant"
                            && message_parent_id(candidate).as_deref() == Some(parent_id.as_str())
                        {
                            message_ids.insert(candidate.id.clone());
                        }
                    }
                } else {
                    message_ids.insert(message.id.clone());
                }
            }
            _ => blocked.push(format!("事件 {} 的消息角色不支持删除", line_no + 1)),
        }
    }

    let mut line_reasons = BTreeMap::new();
    for event in &events {
        let Some(reference) = event_ref(event) else {
            continue;
        };
        if message_ids.contains(&reference.message_id) {
            line_reasons.insert(
                event.index,
                if selected.contains(&event.index) {
                    REASON_SELECTED.to_string()
                } else {
                    REASON_CONTEXT_MESSAGE.to_string()
                },
            );
        }
    }
    let lines = line_reasons
        .into_iter()
        .filter_map(|(index, reason)| {
            let event = events.iter().find(|event| event.index == index)?;
            let reference = event_ref(event)?;
            Some(DeletePlanLine {
                line_no: index,
                role: event.role.clone(),
                kind: format!("opencode/{}", reference.part_type),
                summary: event.text_summary.clone(),
                reason,
            })
        })
        .collect();
    let part_count = snapshot
        .parts
        .iter()
        .filter(|part| message_ids.contains(&part.message_id))
        .count() as u32;
    Ok(DeleteExpansion {
        plan: DeletePlan {
            messages: Vec::new(),
            required_turns: Vec::new(),
            revision: Some(revision(&snapshot)),
            rollout_path: locator.to_string(),
            lines,
            blocked,
        },
        message_ids,
        part_count,
    })
}

fn replace_session_rows(
    transaction: &Transaction<'_>,
    session_id: &str,
    snapshot: &SessionSnapshot,
) -> AppResult<()> {
    validate_snapshot(snapshot)?;
    if snapshot.session_id != session_id {
        return Err(AppError::Other(format!(
            "快照属于其他 OpenCode 会话: {}",
            snapshot.session_id
        )));
    }
    transaction.execute("DELETE FROM part WHERE session_id = ?1", [session_id])?;
    transaction.execute("DELETE FROM message WHERE session_id = ?1", [session_id])?;
    for message in &snapshot.messages {
        transaction.execute(
            "INSERT INTO message (id, session_id, time_created, time_updated, data)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                message.id,
                message.session_id,
                message.time_created,
                message.time_updated,
                message.data
            ],
        )?;
    }
    for part in &snapshot.parts {
        transaction.execute(
            "INSERT INTO part (id, message_id, session_id, time_created, time_updated, data)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                part.id,
                part.message_id,
                part.session_id,
                part.time_created,
                part.time_updated,
                part.data
            ],
        )?;
    }
    Ok(())
}

fn part_diff(before: &SessionSnapshot, after: &SessionSnapshot) -> (u32, u32, u32) {
    let before_map = before
        .parts
        .iter()
        .map(|part| (part.id.as_str(), part))
        .collect::<HashMap<_, _>>();
    let after_map = after
        .parts
        .iter()
        .map(|part| (part.id.as_str(), part))
        .collect::<HashMap<_, _>>();
    let changed = before_map
        .iter()
        .filter(|(id, part)| after_map.get(**id).is_some_and(|after| after != *part))
        .count() as u32;
    let deleted = before_map
        .keys()
        .filter(|id| !after_map.contains_key(**id))
        .count() as u32;
    let restored = after_map
        .keys()
        .filter(|id| !before_map.contains_key(**id))
        .count() as u32;
    (changed, deleted, restored)
}

fn append_entry(dir: &Path, journal: &mut JournalFile, entry: JournalEntry) -> AppResult<()> {
    if let Some(existing) = journal.entries.iter().find(|e| e.op_id == entry.op_id) {
        if existing == &entry {
            return Ok(());
        }
        return Err(AppError::Other(
            "[EDIT_RECOVERY] 操作 ID 已存在但内容不匹配".into(),
        ));
    }
    journal.entries.push(entry);
    write_journal(dir, journal)
}

fn journal_entry(
    op_id: String,
    kind: &str,
    locator: &str,
    session_id: &str,
    description: String,
    base_description: Option<String>,
    base_snapshot: Option<String>,
    before: &SessionSnapshot,
    after: &SessionSnapshot,
    before_snapshot: String,
    after_snapshot: String,
    changes: u32,
) -> JournalEntry {
    JournalEntry {
        op_id,
        ts: now_rfc3339(),
        kind: kind.to_string(),
        provider: "opencode".into(),
        session_id: session_id.to_string(),
        rollout_path: locator.to_string(),
        description,
        base_description,
        base_snapshot,
        before_hash: before.hash.clone(),
        after_hash: after.hash.clone(),
        before_snapshot,
        after_snapshot,
        changes,
    }
}

pub fn plan_delete(
    locator: &str,
    line_nos: &[usize],
    expected: Option<&str>,
    targets: Option<&[crate::models::SessionEventTarget]>,
) -> AppResult<DeletePlan> {
    let (database_path, session_id) = crate::opencode_sessions::resolve_locator(locator)?;
    let connection = open_readonly(&database_path)?;
    let tx = connection.unchecked_transaction()?;
    ensure_editable_v1_schema(&tx, &session_id)?;
    let snapshot = load_snapshot(&tx, &database_path, &session_id)?;
    check_revision(&snapshot, expected)?;
    let events = crate::opencode_sessions::load_preview_events(&tx, &session_id)?;
    let line_nos = resolve_targets(&events, &session_id, line_nos, targets)?;
    Ok(expand_delete(&tx, &database_path, locator, &session_id, &line_nos)?.plan)
}

pub fn apply_edit_text(
    locator: &str,
    session_id: &str,
    backup_dir: &str,
    line_no: usize,
    new_text: &str,
    expected: Option<&str>,
    targets: Option<&[crate::models::SessionEventTarget]>,
) -> AppResult<EditApplyReport> {
    let (database_path, session_id) = resolve_context(locator, session_id)?;
    let mut connection = open_writable(&database_path)?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    ensure_editable_v1_schema(&transaction, &session_id)?;
    let before = load_snapshot(&transaction, &database_path, &session_id)?;
    check_revision(&before, expected)?;
    let events = crate::opencode_sessions::load_preview_events(&transaction, &session_id)?;
    let line_no = resolve_targets(&events, &session_id, &[line_no], targets)?[0];
    let event = events
        .iter()
        .find(|event| event.index == line_no)
        .ok_or_else(|| AppError::Other(format!("OpenCode 事件 {} 不存在", line_no + 1)))?;
    let reference =
        event_ref(event).ok_or_else(|| AppError::Other("该事件缺少 OpenCode 内容块标识".into()))?;
    if reference.part_type != "text" {
        return Err(AppError::Other("OpenCode 只允许改写 text 内容块".into()));
    }
    let message = before
        .messages
        .iter()
        .find(|message| message.id == reference.message_id)
        .ok_or_else(|| AppError::Other("OpenCode 消息不存在".into()))?;
    if !matches!(message_role(message), "user" | "assistant") {
        return Err(AppError::Other("该 OpenCode 消息角色不允许改写".into()));
    }

    let dir = edit_dir(backup_dir, &session_id);
    recovery::ensure_clear(&dir)?;
    let mut journal = read_journal(&dir)?;
    let public_snapshot = ensure_public_snapshot(&dir, &before, &journal)?;
    let op_id = new_op_id(journal.entries.len());
    let before_snapshot = write_operation_snapshot(&dir, &op_id, "before", &before)?;

    let part = before
        .parts
        .iter()
        .find(|part| part.id == reference.part_id)
        .ok_or_else(|| AppError::Other("OpenCode 内容块不存在".into()))?;
    let mut data: Value = serde_json::from_str(&part.data)?;
    if data.get("type").and_then(Value::as_str) != Some("text") {
        return Err(AppError::Other("OpenCode 内容块已不再是 text 类型".into()));
    }
    let object = data
        .as_object_mut()
        .ok_or_else(|| AppError::Other("OpenCode 内容块结构无效".into()))?;
    object.insert("text".into(), Value::String(new_text.to_string()));
    transaction.execute(
        "UPDATE part SET data = ?1 WHERE id = ?2 AND session_id = ?3",
        params![serde_json::to_string(&data)?, reference.part_id, session_id],
    )?;
    let after = load_snapshot(&transaction, &database_path, &session_id)?;
    if after.hash == before.hash {
        return Err(AppError::Other("消息文本没有变化".into()));
    }
    let after_snapshot = write_operation_snapshot(&dir, &op_id, "after", &after)?;

    let description = format!("改写 OpenCode 第 {} 个事件文本", line_no + 1);
    let entry = journal_entry(
        op_id.clone(),
        "edit_text",
        locator,
        &session_id,
        description.clone(),
        Some(description),
        public_snapshot.clone(),
        &before,
        &after,
        before_snapshot,
        after_snapshot,
        1,
    );
    let warning = recovery::commit(transaction, &dir, &mut journal, entry)?;
    Ok(EditApplyReport {
        status: if warning.is_some() {
            "needs_recovery"
        } else {
            "committed_unverified"
        }
        .into(),
        warning,
        op_id,
        kind: "edit_text".into(),
        snapshot_created: public_snapshot,
        changed_lines: 1,
        deleted_lines: 0,
        restored_lines: 0,
    })
}

pub fn apply_delete(
    locator: &str,
    session_id: &str,
    backup_dir: &str,
    line_nos: &[usize],
    expected: Option<&str>,
    targets: Option<&[crate::models::SessionEventTarget]>,
) -> AppResult<EditApplyReport> {
    if line_nos.is_empty() {
        return Err(AppError::Other("未选择要删除的 OpenCode 事件".into()));
    }
    let (database_path, session_id) = resolve_context(locator, session_id)?;
    let mut connection = open_writable(&database_path)?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    ensure_editable_v1_schema(&transaction, &session_id)?;
    let before = load_snapshot(&transaction, &database_path, &session_id)?;
    check_revision(&before, expected)?;
    let events = crate::opencode_sessions::load_preview_events(&transaction, &session_id)?;
    let line_nos = resolve_targets(&events, &session_id, line_nos, targets)?;
    let expansion = expand_delete(
        &transaction,
        &database_path,
        locator,
        &session_id,
        &line_nos,
    )?;
    if !expansion.plan.blocked.is_empty() {
        return Err(AppError::Other(format!(
            "存在不可删除的 OpenCode 事件：{}",
            expansion.plan.blocked.join("；")
        )));
    }
    if expansion.message_ids.is_empty() {
        return Err(AppError::Other("没有可删除的 OpenCode 消息".into()));
    }

    let dir = edit_dir(backup_dir, &session_id);
    recovery::ensure_clear(&dir)?;
    let mut journal = read_journal(&dir)?;
    let public_snapshot = ensure_public_snapshot(&dir, &before, &journal)?;
    let op_id = new_op_id(journal.entries.len());
    let before_snapshot = write_operation_snapshot(&dir, &op_id, "before", &before)?;
    for message_id in &expansion.message_ids {
        transaction.execute(
            "DELETE FROM message WHERE id = ?1 AND session_id = ?2",
            params![message_id, session_id],
        )?;
    }
    let after = load_snapshot(&transaction, &database_path, &session_id)?;
    let after_snapshot = write_operation_snapshot(&dir, &op_id, "after", &after)?;

    let selected_count = line_nos.iter().copied().collect::<BTreeSet<_>>().len();
    let description = format!(
        "删除 {} 个 OpenCode 内容块（选中 {}，按同轮消息级联）",
        expansion.part_count, selected_count
    );
    let entry = journal_entry(
        op_id.clone(),
        "delete_events",
        locator,
        &session_id,
        description.clone(),
        Some(description),
        public_snapshot.clone(),
        &before,
        &after,
        before_snapshot,
        after_snapshot,
        expansion.part_count,
    );
    let warning = recovery::commit(transaction, &dir, &mut journal, entry)?;
    Ok(EditApplyReport {
        status: if warning.is_some() {
            "needs_recovery"
        } else {
            "committed_unverified"
        }
        .into(),
        warning,
        op_id,
        kind: "delete_events".into(),
        snapshot_created: public_snapshot,
        changed_lines: 0,
        deleted_lines: expansion.part_count,
        restored_lines: 0,
    })
}

pub fn undo_last(
    locator: &str,
    session_id: &str,
    backup_dir: &str,
    expected: Option<&str>,
) -> AppResult<EditApplyReport> {
    let (database_path, session_id) = resolve_context(locator, session_id)?;
    let dir = edit_dir(backup_dir, &session_id);
    recovery::ensure_clear(&dir)?;
    let mut journal = read_journal(&dir)?;
    let last = journal
        .entries
        .last()
        .cloned()
        .ok_or_else(|| AppError::Other("该 OpenCode 会话没有编辑记录".into()))?;
    let mut connection = open_writable(&database_path)?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    ensure_editable_v1_schema(&transaction, &session_id)?;
    let before = load_snapshot(&transaction, &database_path, &session_id)?;
    check_revision(&before, expected)?;
    if before.hash != last.after_hash {
        return Err(AppError::Other(
            "OpenCode 会话上下文已在本工具之外发生变化，无法直接撤销；可从快照还原".into(),
        ));
    }
    let target_path = safe_relative_snapshot_path(&dir, &last.before_snapshot)?;
    let target = read_snapshot(&target_path)?;
    if target.session_id != session_id {
        return Err(AppError::Other("撤销快照属于其他 OpenCode 会话".into()));
    }

    let op_id = new_op_id(journal.entries.len());
    let before_snapshot = write_operation_snapshot(&dir, &op_id, "before", &before)?;
    replace_session_rows(&transaction, &session_id, &target)?;
    let after = load_snapshot(&transaction, &database_path, &session_id)?;
    if after.hash != target.hash {
        return Err(AppError::Other("OpenCode 撤销后的会话校验失败".into()));
    }
    let after_snapshot = write_operation_snapshot(&dir, &op_id, "after", &after)?;

    let redo = last.kind == "undo";
    let base = last
        .base_description
        .clone()
        .unwrap_or_else(|| last.description.clone());
    let description = if redo {
        format!("重做：{base}")
    } else {
        format!("撤销：{base}")
    };
    let (changed, deleted, restored) = part_diff(&before, &after);
    let entry = journal_entry(
        op_id.clone(),
        "undo",
        locator,
        &session_id,
        description,
        Some(base),
        None,
        &before,
        &after,
        before_snapshot,
        after_snapshot,
        changed + deleted + restored,
    );
    let warning = recovery::commit(transaction, &dir, &mut journal, entry)?;
    Ok(EditApplyReport {
        status: if warning.is_some() {
            "needs_recovery"
        } else {
            "committed_unverified"
        }
        .into(),
        warning,
        op_id,
        kind: "undo".into(),
        snapshot_created: None,
        changed_lines: changed,
        deleted_lines: deleted,
        restored_lines: restored,
    })
}

pub fn restore_snapshot(
    locator: &str,
    session_id: &str,
    backup_dir: &str,
    snapshot_name: &str,
    expected: Option<&str>,
) -> AppResult<EditApplyReport> {
    safe_public_snapshot_name(snapshot_name)?;
    let (database_path, session_id) = resolve_context(locator, session_id)?;
    let dir = edit_dir(backup_dir, &session_id);
    let target = read_snapshot(&dir.join(snapshot_name))?;
    if target.session_id != session_id {
        return Err(AppError::Other("快照属于其他 OpenCode 会话".into()));
    }

    recovery::ensure_clear(&dir)?;
    let mut journal = read_journal(&dir)?;
    let mut connection = open_writable(&database_path)?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    ensure_editable_v1_schema(&transaction, &session_id)?;
    let before = load_snapshot(&transaction, &database_path, &session_id)?;
    check_revision(&before, expected)?;
    let pre_restore_name = unique_public_snapshot_name(&dir, "pre-restore")?;
    write_json_absent(&dir.join(&pre_restore_name), &before)?;
    let op_id = new_op_id(journal.entries.len());
    let before_snapshot = write_operation_snapshot(&dir, &op_id, "before", &before)?;
    replace_session_rows(&transaction, &session_id, &target)?;
    let after = load_snapshot(&transaction, &database_path, &session_id)?;
    if after.hash != target.hash {
        return Err(AppError::Other("OpenCode 快照还原后的会话校验失败".into()));
    }
    let after_snapshot = write_operation_snapshot(&dir, &op_id, "after", &after)?;

    let (changed, deleted, restored) = part_diff(&before, &after);
    let description =
        format!("还原 OpenCode 快照 {snapshot_name}（还原前状态已保存为 {pre_restore_name}）");
    let entry = journal_entry(
        op_id.clone(),
        "restore_snapshot",
        locator,
        &session_id,
        description,
        None,
        Some(snapshot_name.to_string()),
        &before,
        &after,
        before_snapshot,
        after_snapshot,
        changed + deleted + restored,
    );
    let warning = recovery::commit(transaction, &dir, &mut journal, entry)?;
    Ok(EditApplyReport {
        status: if warning.is_some() {
            "needs_recovery"
        } else {
            "committed_unverified"
        }
        .into(),
        warning,
        op_id,
        kind: "restore_snapshot".into(),
        snapshot_created: Some(pre_restore_name),
        changed_lines: changed,
        deleted_lines: deleted,
        restored_lines: restored,
    })
}

pub fn history(locator: &str, session_id: &str, backup_dir: &str) -> AppResult<EditHistory> {
    let (database_path, session_id) = resolve_context(locator, session_id)?;
    let dir = edit_dir(backup_dir, &session_id);
    let journal = read_journal(&dir)?;
    let connection = open_readonly(&database_path)?;
    let transaction = connection.unchecked_transaction()?;
    if let Err(blocked) = ensure_editable_v1_schema(&transaction, &session_id) {
        return Ok(EditHistory {
            pending_operation: None,
            restore_available: false,
            revision: None,
            entries: Vec::new(),
            snapshots: Vec::new(),
            undo_available: false,
            undo_blocked_reason: Some(blocked.to_string()),
        });
    }
    let current = load_snapshot(&transaction, &database_path, &session_id)?;

    let mut snapshots = Vec::new();
    if dir.is_dir() {
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            if !entry.file_type()?.is_file() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.ends_with(".json")
                || matches!(name.as_str(), "journal.json" | "pending-operation.json")
            {
                continue;
            }
            let metadata = entry.metadata()?;
            let created_at = read_snapshot(&entry.path())
                .map(|snapshot| snapshot.captured_at)
                .unwrap_or_else(|_| {
                    metadata
                        .modified()
                        .ok()
                        .map(chrono::DateTime::<chrono::Utc>::from)
                        .map(|value| value.to_rfc3339())
                        .unwrap_or_default()
                });
            snapshots.push(EditSnapshotInfo {
                name,
                created_at,
                bytes: metadata.len(),
            });
        }
    }
    snapshots.sort_by(|a, b| b.name.cmp(&a.name));

    let (undo_available, undo_blocked_reason) = match journal.entries.last() {
        None => (false, None),
        Some(last) if last.after_hash != current.hash => (
            false,
            Some("OpenCode 会话上下文已在本工具之外发生变化，只能从快照还原".into()),
        ),
        Some(last) => {
            let path = safe_relative_snapshot_path(&dir, &last.before_snapshot)?;
            if path.is_file() {
                (true, None)
            } else {
                (false, Some("撤销所需的内部快照已丢失".into()))
            }
        }
    };
    let entries = journal
        .entries
        .iter()
        .rev()
        .map(|entry| EditHistoryEntry {
            status: "committed_unverified".into(),
            op_id: entry.op_id.clone(),
            ts: entry.ts.clone(),
            kind: entry.kind.clone(),
            description: entry.description.clone(),
            changes: entry.changes,
        })
        .collect();
    let pending_operation = recovery::summary(&dir, &current)?;
    let ready = pending_operation.is_none();
    Ok(EditHistory {
        pending_operation,
        restore_available: ready && !snapshots.is_empty(),
        revision: Some(revision(&current)),
        entries,
        snapshots,
        undo_available: ready && undo_available,
        undo_blocked_reason: if ready {
            undo_blocked_reason
        } else {
            Some("请先核对待恢复的操作".into())
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    use rusqlite::{params, Connection};
    use serde_json::{json, Value};

    static SEQUENCE: AtomicU64 = AtomicU64::new(0);

    struct Fixture {
        root: PathBuf,
        data_dir: PathBuf,
        backup_dir: PathBuf,
        locator: String,
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.root).ok();
        }
    }

    fn fixture() -> AppResult<Fixture> {
        let root = std::env::temp_dir().join(format!(
            "cc-opencode-edit-{}-{}",
            std::process::id(),
            SEQUENCE.fetch_add(1, Ordering::Relaxed)
        ));
        let data_dir = root.join("opencode");
        let backup_dir = root.join("backups");
        fs::create_dir_all(&data_dir)?;
        fs::create_dir_all(&backup_dir)?;
        let connection = Connection::open(crate::opencode_sessions::database_path(&data_dir))?;
        connection.execute_batch(
            "PRAGMA foreign_keys = ON;
             CREATE TABLE session (id TEXT PRIMARY KEY, project_id TEXT NOT NULL, parent_id TEXT, slug TEXT NOT NULL, directory TEXT NOT NULL, title TEXT NOT NULL, version TEXT NOT NULL, time_created INTEGER NOT NULL, time_updated INTEGER NOT NULL, time_archived INTEGER);
             CREATE TABLE message (id TEXT PRIMARY KEY, session_id TEXT NOT NULL REFERENCES session(id) ON DELETE CASCADE, time_created INTEGER NOT NULL, time_updated INTEGER NOT NULL, data TEXT NOT NULL);
             CREATE TABLE part (id TEXT PRIMARY KEY, message_id TEXT NOT NULL REFERENCES message(id) ON DELETE CASCADE, session_id TEXT NOT NULL REFERENCES session(id) ON DELETE CASCADE, time_created INTEGER NOT NULL, time_updated INTEGER NOT NULL, data TEXT NOT NULL);",
        )?;
        for (id, title) in [("ses_target", "Target"), ("ses_other", "Other")] {
            connection.execute(
                "INSERT INTO session VALUES (?1, 'global', NULL, 'slug', 'F:\\project', ?2, '1.0', 1000, 9000, NULL)",
                params![id, title],
            )?;
        }
        for (id, session, created, data) in [
            ("msg_u1", "ses_target", 1000, json!({"role":"user"})),
            (
                "msg_a1_process",
                "ses_target",
                1100,
                json!({"role":"assistant","parentID":"msg_u1","finish":"tool-calls"}),
            ),
            (
                "msg_a1_final",
                "ses_target",
                1200,
                json!({"role":"assistant","parentID":"msg_u1","finish":"stop"}),
            ),
            ("msg_u2", "ses_target", 2000, json!({"role":"user"})),
            (
                "msg_a2_final",
                "ses_target",
                2100,
                json!({"role":"assistant","parentID":"msg_u2","finish":"stop"}),
            ),
            ("msg_other", "ses_other", 3000, json!({"role":"user"})),
        ] {
            connection.execute(
                "INSERT INTO message VALUES (?1, ?2, ?3, ?3, ?4)",
                params![id, session, created, data.to_string()],
            )?;
        }
        for (id, message, session, created, data) in [
            (
                "part_u1",
                "msg_u1",
                "ses_target",
                1000,
                json!({"type":"text","text":"hello"}),
            ),
            (
                "part_reasoning",
                "msg_a1_process",
                "ses_target",
                1100,
                json!({"type":"reasoning","text":"inspect"}),
            ),
            (
                "part_tool",
                "msg_a1_process",
                "ses_target",
                1150,
                json!({"type":"tool","callID":"call_1","tool":"read","state":{"input":{}}}),
            ),
            (
                "part_a1",
                "msg_a1_final",
                "ses_target",
                1200,
                json!({"type":"text","text":"answer one"}),
            ),
            (
                "part_u2",
                "msg_u2",
                "ses_target",
                2000,
                json!({"type":"text","text":"keep"}),
            ),
            (
                "part_a2",
                "msg_a2_final",
                "ses_target",
                2100,
                json!({"type":"text","text":"keep answer"}),
            ),
            (
                "part_other",
                "msg_other",
                "ses_other",
                3000,
                json!({"type":"text","text":"other"}),
            ),
        ] {
            connection.execute(
                "INSERT INTO part VALUES (?1, ?2, ?3, ?4, ?4, ?5)",
                params![id, message, session, created, data.to_string()],
            )?;
        }
        drop(connection);

        let locator = crate::opencode_sessions::list_sessions(&data_dir)?
            .into_iter()
            .find(|session| session.id == "ses_target")
            .expect("target session")
            .rollout_path;
        Ok(Fixture {
            root,
            data_dir,
            backup_dir,
            locator,
        })
    }

    fn open_connection(fixture: &Fixture) -> AppResult<Connection> {
        Ok(Connection::open(crate::opencode_sessions::database_path(
            &fixture.data_dir,
        ))?)
    }

    fn part_data(connection: &Connection, id: &str) -> AppResult<Value> {
        let raw = connection.query_row("SELECT data FROM part WHERE id = ?1", [id], |row| {
            row.get::<_, String>(0)
        })?;
        Ok(serde_json::from_str(&raw)?)
    }

    fn session_rows(
        connection: &Connection,
        session_id: &str,
    ) -> AppResult<(Vec<String>, Vec<String>)> {
        fn rows(connection: &Connection, sql: &str, session_id: &str) -> AppResult<Vec<String>> {
            let mut statement = connection.prepare(sql)?;
            let result = statement
                .query_map([session_id], |row| {
                    Ok(format!(
                        "{}|{}|{}|{}|{}",
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, i64>(3)?,
                        row.get::<_, String>(4)?
                    ))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(result)
        }
        Ok((
            rows(
                connection,
                "SELECT id, session_id, time_created, time_updated, data FROM message WHERE session_id = ?1 ORDER BY time_created, id",
                session_id,
            )?,
            rows(
                connection,
                "SELECT id, session_id, time_created, time_updated, data FROM part WHERE session_id = ?1 ORDER BY time_created, id",
                session_id,
            )?,
        ))
    }

    fn backup_dir(fixture: &Fixture) -> String {
        fixture.backup_dir.to_string_lossy().into_owned()
    }

    #[test]
    fn dismiss_conflict_checks_version_and_snapshot_identity_without_changing_database(
    ) -> AppResult<()> {
        let fixture = fixture()?;
        FAIL_JOURNAL.set(true);
        let report = apply_edit_text(
            &fixture.locator,
            "ses_target",
            &backup_dir(&fixture),
            0,
            "saved",
        )?;
        let old = history(&fixture.locator, "ses_target", &backup_dir(&fixture))?;
        let db = open_connection(&fixture)?;
        db.execute(
            "UPDATE part SET data=json_set(data,'$.text','external') WHERE id='part_u2'",
            [],
        )?;
        let before = session_rows(&db, "ses_target")?;
        drop(db);
        let current = history(&fixture.locator, "ses_target", &backup_dir(&fixture))?;
        let dismiss = |op: &str, revision: Option<&str>| {
            dismiss_conflict(
                &fixture.locator,
                "ses_target",
                &backup_dir(&fixture),
                op,
                revision,
            )
        };
        assert!(dismiss(&report.op_id, old.revision.as_deref()).is_err());
        assert!(dismiss("other-op", current.revision.as_deref()).is_err());
        let dir = edit_dir(&backup_dir(&fixture), "ses_target");
        let manifest = dir.join("pending-operation.json");
        let original = fs::read(&manifest)?;
        let mut wrong: Value = serde_json::from_slice(&original)?;
        wrong["entry"]["before_hash"] = json!("wrong snapshot hash");
        fs::write(&manifest, serde_json::to_vec(&wrong)?)?;
        assert!(dismiss(&report.op_id, current.revision.as_deref())
            .unwrap_err()
            .to_string()
            .contains("EDIT_IDENTITY"));
        assert!(manifest.exists());
        fs::write(&manifest, original)?;
        dismiss(&report.op_id, current.revision.as_deref())?;
        assert!(!manifest.exists());
        assert_eq!(
            session_rows(&open_connection(&fixture)?, "ses_target")?,
            before
        );
        assert_eq!(
            history(&fixture.locator, "ses_target", &backup_dir(&fixture))?
                .snapshots
                .len(),
            current.snapshots.len()
        );
        assert!(fs::read_dir(&dir)?.flatten().any(|entry| entry
            .file_name()
            .to_string_lossy()
            .starts_with("pending-operation.json.dismissed-")));
        apply_edit_text(
            &fixture.locator,
            "ses_target",
            &backup_dir(&fixture),
            0,
            "next",
        )?;
        Ok(())
    }

    #[test]
    fn r03_committed_database_with_failed_journal_is_recoverable() -> AppResult<()> {
        let fixture = fixture()?;
        FAIL_JOURNAL.set(true);
        let report = apply_edit_text(
            &fixture.locator,
            "ses_target",
            &backup_dir(&fixture),
            0,
            "saved",
        )?;
        assert_eq!(report.status, "needs_recovery");
        assert_eq!(
            part_data(&open_connection(&fixture)?, "part_u1")?["text"],
            "saved"
        );
        let history = history(&fixture.locator, "ses_target", &backup_dir(&fixture))?;
        assert!(history.pending_operation.unwrap().can_reconcile);
        assert!(apply_edit_text(
            &fixture.locator,
            "ses_target",
            &backup_dir(&fixture),
            0,
            "retry"
        )
        .unwrap_err()
        .to_string()
        .contains("EDIT_RECOVERY"));
        reconcile(
            &fixture.locator,
            "ses_target",
            &backup_dir(&fixture),
            history.revision.as_deref(),
        )?;
        reconcile(
            &fixture.locator,
            "ses_target",
            &backup_dir(&fixture),
            history.revision.as_deref(),
        )?;
        assert_eq!(
            read_journal(&edit_dir(&backup_dir(&fixture), "ses_target"))?
                .entries
                .len(),
            1
        );
        undo_last(&fixture.locator, "ses_target", &backup_dir(&fixture))?;
        assert_eq!(
            part_data(&open_connection(&fixture)?, "part_u1")?["text"],
            "hello"
        );
        Ok(())
    }

    #[test]
    fn r03_process_exit_child() -> AppResult<()> {
        let Ok(root) = std::env::var("CC_TEST_OPENCODE_ROOT") else {
            return Ok(());
        };
        let database = Path::new(&root).join("opencode/opencode.db");
        let locator = crate::opencode_sessions::encode_locator(&database, "ses_target")?;
        apply_edit_text(
            &locator,
            "ses_target",
            Path::new(&root).join("backups").to_str().unwrap(),
            0,
            "saved",
        )?;
        panic!("child must terminate at checkpoint");
    }

    #[test]
    fn r03_restart_recovers_each_commit_boundary_exactly_once() -> AppResult<()> {
        for phase in ["prepared", "committed", "journaled"] {
            let fixture = fixture()?;
            let before_other = session_rows(&open_connection(&fixture)?, "ses_other")?;
            let output = std::process::Command::new(std::env::current_exe()?)
                .args([
                    "--exact",
                    "opencode_edit::tests::r03_process_exit_child",
                    "--nocapture",
                ])
                .env("CC_TEST_OPENCODE_ROOT", &fixture.root)
                .env("CC_TEST_OPENCODE_EXIT", phase)
                .output()?;
            assert_eq!(
                output.status.code(),
                Some(73),
                "{phase}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            let history = history(&fixture.locator, "ses_target", &backup_dir(&fixture))?;
            let pending = history.pending_operation.unwrap();
            assert!(pending.can_reconcile);
            assert_eq!(
                pending.status,
                if phase == "prepared" {
                    "not_committed"
                } else {
                    "committed_pending_journal"
                }
            );
            for _ in 0..2 {
                reconcile(
                    &fixture.locator,
                    "ses_target",
                    &backup_dir(&fixture),
                    history.revision.as_deref(),
                )?;
            }
            assert_eq!(
                read_journal(&edit_dir(&backup_dir(&fixture), "ses_target"))?
                    .entries
                    .len(),
                usize::from(phase != "prepared")
            );
            if phase != "prepared" {
                undo_last(&fixture.locator, "ses_target", &backup_dir(&fixture))?;
            }
            assert_eq!(
                part_data(&open_connection(&fixture)?, "part_u1")?["text"],
                "hello"
            );
            assert_eq!(
                session_rows(&open_connection(&fixture)?, "ses_other")?,
                before_other
            );
        }
        Ok(())
    }

    #[test]
    fn r03_delete_undo_restore_failures_keep_recovery_and_external_changes() -> AppResult<()> {
        for operation in ["delete", "undo", "restore"] {
            let fixture = fixture()?;
            let first = apply_edit_text(
                &fixture.locator,
                "ses_target",
                &backup_dir(&fixture),
                0,
                "edited",
            )?;
            FAIL_JOURNAL.set(true);
            let report = match operation {
                "delete" => {
                    apply_delete(&fixture.locator, "ses_target", &backup_dir(&fixture), &[0])?
                }
                "undo" => undo_last(&fixture.locator, "ses_target", &backup_dir(&fixture))?,
                _ => restore_snapshot(
                    &fixture.locator,
                    "ses_target",
                    &backup_dir(&fixture),
                    first.snapshot_created.as_deref().unwrap(),
                )?,
            };
            assert_eq!(report.status, "needs_recovery");
            let connection = open_connection(&fixture)?;
            connection.execute(
                "UPDATE part SET data=json_set(data,'$.text','external') WHERE id='part_u2'",
                [],
            )?;
            let current = session_rows(&connection, "ses_target")?;
            drop(connection);
            let history = history(&fixture.locator, "ses_target", &backup_dir(&fixture))?;
            assert!(!history.pending_operation.unwrap().can_reconcile);
            assert!(reconcile(
                &fixture.locator,
                "ses_target",
                &backup_dir(&fixture),
                history.revision.as_deref()
            )
            .is_err());
            assert_eq!(
                session_rows(&open_connection(&fixture)?, "ses_target")?,
                current
            );
        }
        Ok(())
    }

    fn selection(
        locator: &str,
        indices: &[usize],
    ) -> AppResult<(String, Vec<crate::models::SessionEventTarget>)> {
        let page = super::preview_page(locator, 0, usize::MAX, None)?;
        let targets = indices
            .iter()
            .map(|i| {
                let event = page.events.iter().find(|e| e.index == *i).unwrap();
                let r = event_ref(event).unwrap();
                crate::models::SessionEventTarget::OpenCode(crate::models::OpenCodePartTarget {
                    session_id: event.raw["opencode"]["session_id"].as_str().unwrap().into(),
                    message_id: r.message_id,
                    part_id: r.part_id,
                })
            })
            .collect();
        Ok((page.capability.unwrap().revision, targets))
    }
    fn apply_edit_text(
        l: &str,
        id: &str,
        b: &str,
        i: usize,
        text: &str,
    ) -> AppResult<EditApplyReport> {
        let (rev, targets) = selection(l, &[i])?;
        super::apply_edit_text(l, id, b, i, text, Some(&rev), Some(&targets))
    }
    fn apply_delete(l: &str, id: &str, b: &str, indices: &[usize]) -> AppResult<EditApplyReport> {
        let (rev, targets) = selection(l, indices)?;
        super::apply_delete(l, id, b, indices, Some(&rev), Some(&targets))
    }
    fn plan_delete(l: &str, indices: &[usize]) -> AppResult<DeletePlan> {
        let (rev, targets) = selection(l, indices)?;
        super::plan_delete(l, indices, Some(&rev), Some(&targets))
    }
    fn undo_last(l: &str, id: &str, b: &str) -> AppResult<EditApplyReport> {
        let page = super::preview_page(l, 0, 0, None)?;
        super::undo_last(l, id, b, Some(&page.capability.unwrap().revision))
    }
    fn restore_snapshot(l: &str, id: &str, b: &str, name: &str) -> AppResult<EditApplyReport> {
        let page = super::preview_page(l, 0, 0, None)?;
        super::restore_snapshot(l, id, b, name, Some(&page.capability.unwrap().revision))
    }

    #[test]
    fn r02_stale_preview_cannot_overwrite_or_delete_a_new_target() -> AppResult<()> {
        for change in ["insert", "delete", "rewrite"] {
            let fixture = fixture()?;
            let page = crate::rollout::preview_session_page(
                "opencode".into(),
                fixture.locator.clone(),
                0,
                20,
                None,
            )?;
            let revision = page.capability.map(|c| c.revision);
            let (_, targets) = selection(&fixture.locator, &[3])?;
            let connection = open_connection(&fixture)?;
            match change {
                "insert" => {
                    connection.execute("INSERT INTO part SELECT 'part_before',message_id,session_id,0,0,data FROM part WHERE id='part_u1'", [])?;
                }
                "delete" => {
                    connection.execute("DELETE FROM part WHERE id='part_u1'", [])?;
                }
                _ => {
                    connection.execute("UPDATE part SET data=json_set(data,'$.text','external') WHERE id='part_a1'", [])?;
                }
            }
            let before = session_rows(&connection, "ses_target")?;
            drop(connection);
            let result = crate::edit::edit_session_event_text_with_lock(
                "opencode".into(),
                fixture.locator.clone(),
                "ses_target".into(),
                backup_dir(&fixture),
                3,
                "replacement".into(),
                revision.clone(),
                Some(targets.clone()),
                None,
                &Default::default(),
            );
            assert!(result.is_err(), "stale {change} preview must fail");
            let result = crate::edit::delete_session_events_with_lock(
                "opencode".into(),
                fixture.locator.clone(),
                "ses_target".into(),
                backup_dir(&fixture),
                vec![3],
                revision,
                Some(targets),
                &Default::default(),
            );
            assert!(result.is_err(), "stale delete must fail");
            assert_eq!(
                session_rows(&open_connection(&fixture)?, "ses_target")?,
                before
            );
        }
        Ok(())
    }

    #[test]
    fn edit_text_updates_only_selected_part_and_preserves_timestamps() -> AppResult<()> {
        let fixture = fixture()?;
        let before = session_rows(&open_connection(&fixture)?, "ses_target")?;

        let report = apply_edit_text(
            &fixture.locator,
            "ses_target",
            &backup_dir(&fixture),
            0,
            "updated prompt",
        )?;
        assert_eq!(report.changed_lines, 1);
        assert!(report.snapshot_created.is_some());

        let connection = open_connection(&fixture)?;
        assert_eq!(part_data(&connection, "part_u1")?["text"], "updated prompt");
        let after = session_rows(&connection, "ses_target")?;
        assert_eq!(
            before.0, after.0,
            "message rows and timestamps must stay exact"
        );
        assert_eq!(before.1.len(), after.1.len());
        assert_eq!(part_data(&connection, "part_u2")?["text"], "keep");
        Ok(())
    }

    #[test]
    fn deleting_process_event_removes_complete_assistant_chain_only() -> AppResult<()> {
        let fixture = fixture()?;
        let plan = plan_delete(&fixture.locator, &[2])?;
        assert_eq!(plan.lines.len(), 3);
        assert!(plan.lines.iter().any(|line| line.reason == "selected"));
        assert!(plan
            .lines
            .iter()
            .any(|line| line.reason == "context_message"));

        apply_delete(&fixture.locator, "ses_target", &backup_dir(&fixture), &[2])?;
        let connection = open_connection(&fixture)?;
        let remaining = session_rows(&connection, "ses_target")?;
        assert!(remaining.0.iter().any(|row| row.starts_with("msg_u1|")));
        assert!(!remaining
            .0
            .iter()
            .any(|row| row.starts_with("msg_a1_process|")));
        assert!(!remaining
            .0
            .iter()
            .any(|row| row.starts_with("msg_a1_final|")));
        assert!(remaining.0.iter().any(|row| row.starts_with("msg_u2|")));
        assert_eq!(part_data(&connection, "part_other")?["text"], "other");
        Ok(())
    }

    #[test]
    fn deleting_user_event_removes_its_response_chain_but_keeps_other_turns() -> AppResult<()> {
        let fixture = fixture()?;
        apply_delete(&fixture.locator, "ses_target", &backup_dir(&fixture), &[0])?;
        let connection = open_connection(&fixture)?;
        let remaining = session_rows(&connection, "ses_target")?;
        for removed in ["msg_u1", "msg_a1_process", "msg_a1_final"] {
            assert!(!remaining
                .0
                .iter()
                .any(|row| row.starts_with(&format!("{removed}|"))));
        }
        assert!(remaining.0.iter().any(|row| row.starts_with("msg_u2|")));
        assert!(remaining
            .0
            .iter()
            .any(|row| row.starts_with("msg_a2_final|")));
        Ok(())
    }

    #[test]
    fn undo_restores_exact_session_rows() -> AppResult<()> {
        let fixture = fixture()?;
        let before = session_rows(&open_connection(&fixture)?, "ses_target")?;
        apply_delete(&fixture.locator, "ses_target", &backup_dir(&fixture), &[2])?;
        undo_last(&fixture.locator, "ses_target", &backup_dir(&fixture))?;
        let after = session_rows(&open_connection(&fixture)?, "ses_target")?;
        assert_eq!(after, before);
        Ok(())
    }

    #[test]
    fn history_supports_undo_and_redo_without_losing_snapshots() -> AppResult<()> {
        let fixture = fixture()?;
        apply_edit_text(
            &fixture.locator,
            "ses_target",
            &backup_dir(&fixture),
            0,
            "edited",
        )?;
        let first_history = history(&fixture.locator, "ses_target", &backup_dir(&fixture))?;
        assert_eq!(first_history.entries.len(), 1);
        assert_eq!(first_history.snapshots.len(), 1);
        assert!(first_history.undo_available);

        undo_last(&fixture.locator, "ses_target", &backup_dir(&fixture))?;
        assert_eq!(
            part_data(&open_connection(&fixture)?, "part_u1")?["text"],
            "hello"
        );
        let undo_history = history(&fixture.locator, "ses_target", &backup_dir(&fixture))?;
        assert_eq!(undo_history.entries.len(), 2);
        assert!(undo_history.undo_available);

        undo_last(&fixture.locator, "ses_target", &backup_dir(&fixture))?;
        assert_eq!(
            part_data(&open_connection(&fixture)?, "part_u1")?["text"],
            "edited"
        );
        Ok(())
    }

    #[test]
    fn undo_blocks_after_external_target_session_change() -> AppResult<()> {
        let fixture = fixture()?;
        apply_edit_text(
            &fixture.locator,
            "ses_target",
            &backup_dir(&fixture),
            0,
            "edited",
        )?;
        let connection = open_connection(&fixture)?;
        connection.execute(
            "UPDATE part SET data = ?1 WHERE id = 'part_u2'",
            [json!({"type":"text","text":"external"}).to_string()],
        )?;
        drop(connection);

        let error = undo_last(&fixture.locator, "ses_target", &backup_dir(&fixture))
            .expect_err("external change must block undo");
        assert!(error.to_string().contains("外部") || error.to_string().contains("变化"));
        Ok(())
    }

    #[test]
    fn restoring_snapshot_only_replaces_target_session() -> AppResult<()> {
        let fixture = fixture()?;
        let original_target = session_rows(&open_connection(&fixture)?, "ses_target")?;
        let report = apply_edit_text(
            &fixture.locator,
            "ses_target",
            &backup_dir(&fixture),
            0,
            "edited",
        )?;
        let snapshot = report.snapshot_created.expect("original snapshot");

        let connection = open_connection(&fixture)?;
        connection.execute(
            "UPDATE part SET data = ?1 WHERE id = 'part_other'",
            [json!({"type":"text","text":"other changed"}).to_string()],
        )?;
        drop(connection);

        restore_snapshot(
            &fixture.locator,
            "ses_target",
            &backup_dir(&fixture),
            &snapshot,
        )?;
        let connection = open_connection(&fixture)?;
        assert_eq!(session_rows(&connection, "ses_target")?, original_target);
        assert_eq!(
            part_data(&connection, "part_other")?["text"],
            "other changed"
        );
        Ok(())
    }

    #[test]
    fn snapshot_names_are_confined_to_the_edit_directory() -> AppResult<()> {
        let fixture = fixture()?;
        let error = restore_snapshot(
            &fixture.locator,
            "ses_target",
            &backup_dir(&fixture),
            Path::new("..\\outside.json").to_string_lossy().as_ref(),
        )
        .expect_err("path traversal must be rejected");
        assert!(error.to_string().contains("快照名称"));
        Ok(())
    }

    #[test]
    fn guards_mutations_on_session_message_v2_while_keeping_readonly_preview() -> AppResult<()> {
        let fixture = fixture()?;
        let connection = open_connection(&fixture)?;
        connection.execute_batch(
            "CREATE TABLE session_message (
                id TEXT PRIMARY KEY,
                session_id TEXT NOT NULL,
                type TEXT NOT NULL,
                seq INTEGER NOT NULL,
                time_created INTEGER NOT NULL,
                time_updated INTEGER NOT NULL,
                data TEXT NOT NULL
             );",
        )?;
        connection.execute(
            "INSERT INTO session VALUES ('ses_v2', 'global', NULL, 'slug', 'F:\\project', 'V2', '2.0', 1000, 9000, NULL)",
            [],
        )?;
        connection.execute(
            "INSERT INTO session_message VALUES ('sm_1', 'ses_v2', 'user', 1, 1000, 1000, ?1)",
            [json!({"role":"user","parts":[{"type":"text","text":"v2 hello"}]}).to_string()],
        )?;
        drop(connection);

        let v2_locator = crate::opencode_sessions::encode_locator(
            &crate::opencode_sessions::database_path(&fixture.data_dir),
            "ses_v2",
        )?;

        let page = super::preview_page(&v2_locator, 0, 10, None)?;
        assert_eq!(page.events.len(), 1);
        assert_eq!(page.events[0].text_summary, "v2 hello");
        let capability = page.capability.expect("capability");
        assert_eq!(capability.format, "opencode-v2");
        assert!(capability
            .blocked_reasons
            .iter()
            .any(|reason| reason.contains("session_message")));

        let history = super::history(&v2_locator, "ses_v2", &backup_dir(&fixture))?;
        assert!(!history.undo_available);
        assert!(!history.restore_available);
        assert!(history
            .undo_blocked_reason
            .as_deref()
            .is_some_and(|reason| reason.contains("session_message")));

        let plan_err = super::plan_delete(&v2_locator, &[0], None, None)
            .expect_err("plan_delete must reject session_message");
        assert!(plan_err.to_string().contains("session_message"));

        let edit_err = super::apply_edit_text(
            &v2_locator,
            "ses_v2",
            &backup_dir(&fixture),
            0,
            "mutated",
            None,
            None,
        )
        .expect_err("apply_edit_text must reject session_message");
        assert!(edit_err.to_string().contains("session_message"));

        let del_err = super::apply_delete(
            &v2_locator,
            "ses_v2",
            &backup_dir(&fixture),
            &[0],
            None,
            None,
        )
        .expect_err("apply_delete must reject session_message");
        assert!(del_err.to_string().contains("session_message"));

        Ok(())
    }
}
