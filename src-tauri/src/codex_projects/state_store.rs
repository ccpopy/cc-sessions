//! Compare-and-swap storage for Codex Desktop's global state.
//!
//! Supports both modern `.codex-global-state.sqlite` (`settings(scope, key, value)` table,
//! preferred when present) and legacy `.codex-global-state.json`.
//! This module owns snapshots, atomic publication, retries, and conditional compensation.
//! The parent module owns the meaning of project and thread-assignment fields.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{params, Connection, OpenFlags, OptionalExtension, TransactionBehavior};
use serde_json::{Map, Value};

use crate::atomic_file::{self, FileFingerprint};
use crate::error::{AppError, AppResult};
use crate::paths;

const STATE_WRITE_ATTEMPTS: usize = 3;
const GLOBAL_SCOPE: &str = "global";

/// Keys in `settings(scope='global')` managed by `codex_projects`.
/// All other keys and scopes in `.codex-global-state.sqlite` are left untouched.
const SQLITE_MANAGED_GLOBAL_KEYS: &[&str] = &[
    "local-projects",
    "project-order",
    "thread-project-assignments",
    "projectless-thread-ids",
    "thread-project-membership-host-ids",
    "pinned-thread-ids",
    "sidebar-project-thread-orders",
];

#[cfg(test)]
thread_local! {
    static TEST_STATE_WRITE_CONFLICTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static TEST_STATE_POST_COMMIT_ERRORS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Force every global-state compare-and-swap attempt in one test to lose a concurrent write.
#[cfg(test)]
pub(crate) struct StateWriteConflictTestGuard(usize);

#[cfg(test)]
impl StateWriteConflictTestGuard {
    pub(crate) fn all_attempts() -> Self {
        let previous = TEST_STATE_WRITE_CONFLICTS.replace(STATE_WRITE_ATTEMPTS);
        Self(previous)
    }
}

#[cfg(test)]
impl Drop for StateWriteConflictTestGuard {
    fn drop(&mut self) {
        TEST_STATE_WRITE_CONFLICTS.set(self.0);
    }
}

#[cfg(test)]
pub(super) struct StatePostCommitErrorTestGuard(usize);

#[cfg(test)]
impl StatePostCommitErrorTestGuard {
    pub(super) fn once() -> Self {
        let previous = TEST_STATE_POST_COMMIT_ERRORS.replace(1);
        Self(previous)
    }
}

#[cfg(test)]
impl Drop for StatePostCommitErrorTestGuard {
    fn drop(&mut self) {
        TEST_STATE_POST_COMMIT_ERRORS.set(self.0);
    }
}

pub(super) struct StateSnapshot {
    pub(super) path: PathBuf,
    fingerprint: Option<FileFingerprint>,
    raw: Option<Vec<u8>>,
    pub(super) root: Value,
}

#[derive(Debug, Clone)]
struct SqliteKeyChange {
    key: String,
    before: Option<String>,
    after: Option<String>,
}

/// Exact receipt for one successful global-state compare-and-swap mutation.
///
/// Compensation is itself compare-and-swap: it restores `before` only while the file/rows still
/// hold the exact values written by this mutation. A later Desktop write is never overwritten.
#[derive(Debug, Clone)]
pub(crate) struct StateMutationReceipt {
    backend: ReceiptBackend,
}

#[derive(Debug, Clone)]
enum ReceiptBackend {
    Json {
        path: PathBuf,
        before: Vec<u8>,
        before_fingerprint: FileFingerprint,
        after_fingerprint: FileFingerprint,
    },
    Sqlite {
        path: PathBuf,
        changes: Vec<SqliteKeyChange>,
    },
}

impl StateMutationReceipt {
    pub(crate) fn compensate(&self) -> AppResult<()> {
        match &self.backend {
            ReceiptBackend::Json {
                path,
                before,
                before_fingerprint,
                after_fingerprint,
            } => {
                let metadata = fs::symlink_metadata(path)?;
                if !metadata.is_file() || crate::path_safety::metadata_is_link_or_reparse(&metadata)
                {
                    return Err(AppError::Path(format!(
                        "Codex 全局状态补偿目标不是普通文件: {}",
                        path.to_string_lossy()
                    )));
                }
                let current = atomic_file::fingerprint(path)?;
                if &current == before_fingerprint {
                    return Ok(());
                }
                if &current != after_fingerprint {
                    return Err(AppError::Other(format!(
                        "Codex 全局状态在本次写入后又发生变化，拒绝补偿并发数据: {}",
                        path.to_string_lossy()
                    )));
                }
                atomic_file::replace_with_writer_if_unchanged(path, after_fingerprint, |file| {
                    file.write_all(before)?;
                    Ok(())
                })
            }
            ReceiptBackend::Sqlite { path, changes } => {
                let metadata = fs::symlink_metadata(path)?;
                validate_state_file_metadata(path, &metadata)?;
                let mut conn = Connection::open_with_flags(
                    path,
                    OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
                )?;
                conn.busy_timeout(Duration::from_secs(5))?;
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                let mut already_restored = true;
                for change in changes {
                    let current: Option<String> = tx
                        .query_row(
                            "SELECT value FROM settings WHERE scope = ?1 AND key = ?2",
                            params![GLOBAL_SCOPE, &change.key],
                            |row| row.get(0),
                        )
                        .optional()?;
                    if current != change.before {
                        already_restored = false;
                        if current != change.after {
                            return Err(AppError::Other(format!(
                                "Codex 全局状态在本次写入后又发生变化，拒绝补偿并发数据: {}",
                                path.to_string_lossy()
                            )));
                        }
                    }
                }
                if already_restored {
                    return Ok(());
                }
                for change in changes {
                    match &change.before {
                        Some(before) => {
                            tx.execute(
                                "INSERT INTO settings (scope, key, value) VALUES (?1, ?2, ?3) \
                                 ON CONFLICT(scope, key) DO UPDATE SET value = excluded.value",
                                params![GLOBAL_SCOPE, &change.key, before],
                            )?;
                        }
                        None => {
                            tx.execute(
                                "DELETE FROM settings WHERE scope = ?1 AND key = ?2",
                                params![GLOBAL_SCOPE, &change.key],
                            )?;
                        }
                    }
                }
                tx.commit()?;
                Ok(())
            }
        }
    }
}

pub(super) fn global_state_sqlite_exists(codex: &Path) -> AppResult<bool> {
    let path = paths::codex_global_state_sqlite_path(codex);
    match fs::symlink_metadata(&path) {
        Ok(metadata) => {
            validate_state_file_metadata(&path, &metadata)?;
            Ok(true)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

pub(super) fn mutate_existing_state_with_receipt<T>(
    codex: &Path,
    mut mutation: impl FnMut(&mut Map<String, Value>) -> AppResult<T>,
) -> AppResult<Option<(T, Option<StateMutationReceipt>)>> {
    if super::should_defer_desktop_state_mutation() {
        return Ok(None);
    }
    if global_state_sqlite_exists(codex)? {
        return mutate_sqlite_state_with_receipt(codex, mutation);
    }
    for attempt in 0..STATE_WRITE_ATTEMPTS {
        let snapshot = match load_json_state(codex) {
            Ok(snapshot) => snapshot,
            Err(error)
                if attempt + 1 < STATE_WRITE_ATTEMPTS
                    && error.retryable_atomic_write_conflict() =>
            {
                continue;
            }
            Err(error) => return Err(error),
        };
        let Some(mut snapshot) = snapshot else {
            return Ok(None);
        };
        let before = snapshot.root.clone();
        let state = snapshot.root.as_object_mut().ok_or_else(|| {
            AppError::Other(format!(
                "Codex 全局状态必须是 JSON 对象: {}",
                snapshot.path.to_string_lossy()
            ))
        })?;
        let result = mutation(state)?;
        if snapshot.root == before {
            return Ok(Some((result, None)));
        }
        let after = serde_json::to_vec(&snapshot.root)?;
        let expected = snapshot
            .fingerprint
            .expect("json state snapshot always records fingerprint");
        let raw = snapshot
            .raw
            .expect("json state snapshot always records raw bytes");
        let receipt = StateMutationReceipt {
            backend: ReceiptBackend::Json {
                path: snapshot.path.clone(),
                before: raw,
                before_fingerprint: expected.clone(),
                after_fingerprint: atomic_file::fingerprint_bytes(&after),
            },
        };
        // Recheck immediately before every compare-and-swap attempt to narrow the process-start
        // race after the earlier private-state check.
        if super::should_defer_desktop_state_mutation() {
            return Ok(None);
        }
        match write_state_bytes_if_unchanged(&snapshot.path, &expected, &after) {
            Ok(()) => return Ok(Some((result, Some(receipt)))),
            Err(error)
                if attempt + 1 < STATE_WRITE_ATTEMPTS
                    && error.retryable_atomic_write_conflict() =>
            {
                continue;
            }
            Err(error) if error.atomic_write_committed() => {
                return Err(match receipt.compensate() {
                    Ok(()) => error,
                    Err(compensation_error) => AppError::Other(format!(
                        "{error}; Codex 全局状态晚失败补偿失败: {compensation_error}"
                    )),
                });
            }
            Err(error) => return Err(error),
        }
    }
    unreachable!("state mutation attempts are non-zero")
}

fn mutate_sqlite_state_with_receipt<T>(
    codex: &Path,
    mut mutation: impl FnMut(&mut Map<String, Value>) -> AppResult<T>,
) -> AppResult<Option<(T, Option<StateMutationReceipt>)>> {
    let path = paths::codex_global_state_sqlite_path(codex);
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    validate_state_file_metadata(&path, &metadata)?;
    let mut conn = Connection::open_with_flags(
        &path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(Duration::from_secs(5))?;
    validate_global_state_sqlite_schema(&conn, &path)?;

    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let (before_raw, mut state) = read_sqlite_global_map(&tx, &path)?;
    let before_map = state.clone();
    let result = mutation(&mut state)?;
    if state == before_map {
        return Ok(Some((result, None)));
    }
    if super::should_defer_desktop_state_mutation() {
        return Ok(None);
    }

    let mut changes = Vec::new();
    let mut keys: Vec<String> = before_raw.keys().cloned().collect();
    for key in state.keys() {
        if !before_raw.contains_key(key) {
            keys.push(key.clone());
        }
    }
    keys.sort();
    keys.dedup();

    for key in keys {
        let before_val = before_map.get(&key);
        let after_val = state.get(&key);
        if before_val == after_val {
            continue;
        }
        let before_str = before_raw.get(&key).cloned();
        let after_str = match after_val {
            Some(val) => Some(serde_json::to_string(val)?),
            None => None,
        };
        match &after_str {
            Some(serialized) => {
                tx.execute(
                    "INSERT INTO settings (scope, key, value) VALUES (?1, ?2, ?3) \
                     ON CONFLICT(scope, key) DO UPDATE SET value = excluded.value",
                    params![GLOBAL_SCOPE, &key, serialized],
                )?;
            }
            None => {
                tx.execute(
                    "DELETE FROM settings WHERE scope = ?1 AND key = ?2",
                    params![GLOBAL_SCOPE, &key],
                )?;
            }
        }
        changes.push(SqliteKeyChange {
            key,
            before: before_str,
            after: after_str,
        });
    }
    if changes.is_empty() {
        return Ok(Some((result, None)));
    }
    tx.commit()?;
    Ok(Some((
        result,
        Some(StateMutationReceipt {
            backend: ReceiptBackend::Sqlite { path, changes },
        }),
    )))
}

pub(super) fn load_state(codex: &Path) -> AppResult<Option<StateSnapshot>> {
    if global_state_sqlite_exists(codex)? {
        return load_sqlite_state(codex);
    }
    load_json_state(codex)
}

fn load_sqlite_state(codex: &Path) -> AppResult<Option<StateSnapshot>> {
    let path = paths::codex_global_state_sqlite_path(codex);
    match fs::symlink_metadata(&path) {
        Ok(metadata) => validate_state_file_metadata(&path, &metadata)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    }
    let conn = crate::state_db::open_ro_probe_at(&path)?;
    validate_global_state_sqlite_schema(&conn, &path)?;
    let (_, map) = read_sqlite_global_map(&conn, &path)?;
    Ok(Some(StateSnapshot {
        path,
        fingerprint: None,
        raw: None,
        root: Value::Object(map),
    }))
}

fn validate_global_state_sqlite_schema(conn: &Connection, path: &Path) -> AppResult<()> {
    let has_settings: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='settings')",
        [],
        |row| row.get(0),
    )?;
    if !has_settings {
        return Err(AppError::Other(format!(
            "Codex 全局状态 SQLite 缺少 settings 表: {}",
            path.to_string_lossy()
        )));
    }
    let mut stmt = conn.prepare("PRAGMA table_info(settings)")?;
    let cols: Vec<String> = stmt
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<Result<Vec<_>, _>>()?;
    for required in ["scope", "key", "value"] {
        if !cols.iter().any(|c| c == required) {
            return Err(AppError::Other(format!(
                "Codex 全局状态 SQLite settings 表缺少 {required} 列: {}",
                path.to_string_lossy()
            )));
        }
    }
    Ok(())
}

fn read_sqlite_global_map(
    conn: &Connection,
    path: &Path,
) -> AppResult<(BTreeMap<String, String>, Map<String, Value>)> {
    let mut raw_map = BTreeMap::new();
    let mut json_map = Map::new();
    let mut stmt = conn.prepare("SELECT value FROM settings WHERE scope = ?1 AND key = ?2")?;
    for &key in SQLITE_MANAGED_GLOBAL_KEYS {
        let value: Option<String> = stmt
            .query_row(params![GLOBAL_SCOPE, key], |row| row.get(0))
            .optional()?;
        if let Some(text) = value {
            let parsed: Value = serde_json::from_str(&text).map_err(|error| {
                AppError::Other(format!(
                    "Codex 全局状态 SQLite 键 {key} JSON 损坏 {}: {error}",
                    path.to_string_lossy()
                ))
            })?;
            raw_map.insert(key.to_string(), text);
            json_map.insert(key.to_string(), parsed);
        }
    }
    Ok((raw_map, json_map))
}

fn load_json_state(codex: &Path) -> AppResult<Option<StateSnapshot>> {
    let path = paths::codex_global_state_json_path(codex);
    match fs::symlink_metadata(&path) {
        Ok(metadata) => validate_state_file_metadata(&path, &metadata)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    }

    let fingerprint = atomic_file::fingerprint(&path)?;
    let raw = fs::read(&path)?;
    if atomic_file::fingerprint_bytes(&raw) != fingerprint {
        return Err(AppError::AtomicWriteConflict(format!(
            "Codex 全局状态在读取期间发生变化，已拒绝使用不一致快照: {}",
            path.to_string_lossy()
        )));
    }
    let root = serde_json::from_slice(&raw).map_err(|error| {
        AppError::Other(format!(
            "Codex 全局状态 JSON 损坏 {}: {error}",
            path.to_string_lossy()
        ))
    })?;
    Ok(Some(StateSnapshot {
        path,
        fingerprint: Some(fingerprint),
        raw: Some(raw),
        root,
    }))
}

pub(super) fn validate_state_file_metadata(path: &Path, metadata: &fs::Metadata) -> AppResult<()> {
    if metadata.is_file() && !crate::path_safety::metadata_is_link_or_reparse(metadata) {
        Ok(())
    } else {
        Err(AppError::Path(format!(
            "Codex 全局状态路径不是普通文件或属于链接/junction: {}",
            path.to_string_lossy()
        )))
    }
}

#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn write_state_bytes_if_unchanged(
    path: &Path,
    expected: &FileFingerprint,
    bytes: &[u8],
) -> AppResult<()> {
    #[cfg(test)]
    inject_test_state_write_conflict(path)?;
    atomic_file::replace_with_writer_if_unchanged(path, expected, |file| {
        file.write_all(bytes)?;
        Ok(())
    })?;
    #[cfg(test)]
    inject_test_state_post_commit_error()?;
    Ok(())
}

#[cfg(test)]
fn inject_test_state_write_conflict(path: &Path) -> AppResult<()> {
    let should_conflict = TEST_STATE_WRITE_CONFLICTS.with(|remaining| {
        let current = remaining.get();
        if current == 0 {
            false
        } else {
            remaining.set(current - 1);
            true
        }
    });
    if !should_conflict {
        return Ok(());
    }
    let mut state: Value = serde_json::from_slice(&fs::read(path)?)?;
    let root = state
        .as_object_mut()
        .ok_or_else(|| AppError::Other("测试并发写入要求全局状态为 JSON 对象".to_string()))?;
    let version = root
        .get("test-concurrent-write")
        .and_then(Value::as_u64)
        .unwrap_or(0)
        + 1;
    root.insert("test-concurrent-write".to_string(), Value::from(version));
    fs::write(path, serde_json::to_vec(&state)?)?;
    Ok(())
}

#[cfg(test)]
fn inject_test_state_post_commit_error() -> AppResult<()> {
    let should_fail = TEST_STATE_POST_COMMIT_ERRORS.with(|remaining| {
        let current = remaining.get();
        if current == 0 {
            false
        } else {
            remaining.set(current - 1);
            true
        }
    });
    if should_fail {
        Err(AppError::AtomicWriteCommitted(
            "测试注入：Codex 全局状态已写入但收尾失败".to_string(),
        ))
    } else {
        Ok(())
    }
}
