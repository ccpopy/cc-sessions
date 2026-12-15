//! Native history's required editing fields, with additive columns preserved.
//! Update only the target thread and recompute its byte checkpoints.
use super::*;
use rusqlite::OptionalExtension;
use rusqlite::{types::Value as SqlValue, Connection, OpenFlags};

mod observation;
pub(in crate::edit) use observation::{observe, rollout_identity};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub(in crate::edit) struct ProjectionIdentity {
    pub thread_id: String,
    pub rollout_id: String,
    pub rollout_path: String,
    pub selected_rollout_path: Option<String>,
}

const TABLES: &[(&str,&str)] = &[
    ("thread_items","thread_id,turn_id,item_id,rollout_ordinal,created_at_ms,item_json,item_type,updated_at_ordinal"),
    ("thread_turns","thread_id,turn_id,rollout_ordinal,status,error_json,started_at,completed_at,duration_ms,first_user_item_id,final_agent_item_id,rollout_byte_offset,rollout_end_ordinal,rollout_end_byte_offset"),
    ("thread_realtime_items","thread_id,item_id,rollout_ordinal,created_at_ms,item_type,item_json"),
    ("thread_history_projection_state","thread_id,next_rollout_byte_offset,next_rollout_ordinal"),
];

struct Column {
    name: String,
    default: Option<String>,
}

fn quoted(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn table_columns(conn: &Connection, table: &str, base: &str) -> AppResult<Vec<Column>> {
    let mut q = conn.prepare(&format!("PRAGMA table_xinfo({})", quoted(table)))?;
    let columns = q
        .query_map([], |r| {
            // SQLite recomputes generated columns; never insert their values.
            let column = Column {
                name: r.get(1)?,
                default: r.get(4)?,
            };
            Ok((r.get::<_, i64>(6)? == 0).then_some(column))
        })?
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();
    let missing = base
        .split(',')
        .filter(|name| !columns.iter().any(|c| c.name == *name))
        .collect::<Vec<_>>();
    if !missing.is_empty() {
        return Err(unsupported(format!(
            "历史库 {table} 缺少编辑必需的可写字段：{}；仍可浏览和导出",
            missing.join(",")
        )));
    }
    Ok(columns)
}

fn sql_to_json(value: SqlValue) -> Value {
    match value {
        SqlValue::Null => Value::Null,
        SqlValue::Integer(n) => Value::from(n),
        // Keep SQLite storage classes and all float bits, including infinity.
        // Text remains a string, even if it happens to contain one of these tags.
        SqlValue::Real(n) => serde_json::json!({"$sqlite_real_bits": n.to_bits()}),
        SqlValue::Text(s) => Value::from(s),
        SqlValue::Blob(bytes) => serde_json::json!({"$sqlite_blob": hex::encode(bytes)}),
    }
}

fn json_to_sql(value: &Value) -> AppResult<SqlValue> {
    match value {
        Value::Null => Ok(SqlValue::Null),
        Value::String(s) => Ok(SqlValue::Text(s.clone())),
        Value::Number(n) if n.is_i64() => Ok(SqlValue::Integer(n.as_i64().unwrap())),
        Value::Number(n) if n.is_f64() => Ok(SqlValue::Real(n.as_f64().unwrap())),
        Value::Object(v) if v.len() == 1 => {
            if let Some(bits) = v.get("$sqlite_real_bits").and_then(Value::as_u64) {
                return Ok(SqlValue::Real(f64::from_bits(bits)));
            }
            if let Some(hex) = v.get("$sqlite_blob").and_then(Value::as_str) {
                return hex::decode(hex)
                    .map(SqlValue::Blob)
                    .map_err(|_| unsupported("投影快照含无效的二进制字段"));
            }
            Err(unsupported("投影快照字段编码无效"))
        }
        _ => Err(unsupported("投影快照字段编码无效")),
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub(in crate::edit) struct HistoryImage {
    pub rows: BTreeMap<String, Vec<Value>>,
    #[serde(default)]
    pub summary: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<ProjectionIdentity>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub invalidated_turn_ids: Vec<String>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(in crate::edit) struct HistoryChange {
    pub path: PathBuf,
    pub before: HistoryImage,
    pub after: HistoryImage,
}

impl HistoryImage {
    pub(in crate::edit) fn matches_recorded(&self, recorded: &Self) -> bool {
        // Older snapshots cannot know newly added columns. Compare every saved
        // value, including all required fields, and preserve new values on restore.
        self.summary == recorded.summary
            && self.identity == recorded.identity
            && self.rows.len() == recorded.rows.len()
            && TABLES.iter().all(|(table, base)| {
                self.rows
                    .get(*table)
                    .zip(recorded.rows.get(*table))
                    .is_some_and(|(current, saved)| {
                        current.len() == saved.len()
                            && current.iter().zip(saved).all(|(current, saved)| {
                                base.split(',').all(|name| saved.get(name).is_some())
                                    && saved.as_object().is_some_and(|fields| {
                                        fields
                                            .iter()
                                            .all(|(name, value)| current.get(name) == Some(value))
                                    })
                            })
                    })
            })
    }
}

fn fill_snapshot_columns(
    conn: &Connection,
    snapshot: &mut HistoryImage,
    current: &HistoryImage,
) -> AppResult<()> {
    for (table, base) in TABLES {
        let columns = table_columns(conn, table, base)?;
        let existing_rows: BTreeMap<_, _> = current.rows[*table]
            .iter()
            .map(|row| {
                (
                    [
                        row["thread_id"].as_str(),
                        row["turn_id"].as_str(),
                        row["item_id"].as_str(),
                    ],
                    row,
                )
            })
            .collect();
        let rows = snapshot
            .rows
            .get_mut(*table)
            .ok_or_else(|| unsupported("恢复快照缺少投影表"))?;
        for row in rows {
            let existing = existing_rows
                .get(&[
                    row["thread_id"].as_str(),
                    row["turn_id"].as_str(),
                    row["item_id"].as_str(),
                ])
                .copied();
            let fields = row
                .as_object_mut()
                .ok_or_else(|| unsupported("恢复快照行无效"))?;
            if base.split(',').any(|name| !fields.contains_key(name))
                || fields
                    .keys()
                    .any(|name| !columns.iter().any(|c| c.name == *name))
            {
                return Err(unsupported(format!(
                    "恢复快照的 {table} 字段与当前结构不兼容"
                )));
            }
            for column in &columns {
                if !fields.contains_key(&column.name) {
                    let value = if let Some(value) = existing.and_then(|r| r.get(&column.name)) {
                        value.clone()
                    } else if let Some(default) = &column.default {
                        sql_to_json(conn.query_row(&format!("SELECT {default}"), [], |r| r.get(0))?)
                    } else {
                        Value::Null
                    };
                    fields.insert(column.name.clone(), value);
                }
            }
        }
    }
    Ok(())
}

pub(in crate::edit) fn path(rollout: &Path) -> AppResult<PathBuf> {
    let root = safety::codex_root(rollout).ok_or_else(|| {
        unsupported("分页日志必须位于已识别的数据根 sessions/archived_sessions 中")
    })?;
    paths::thread_history_db_path(&root)
}
fn identity(loaded: &LoadedFile) -> AppResult<&str> {
    loaded
        .parsed
        .iter()
        .flatten()
        .find(|v| codex_outer(v) == "session_meta")
        .and_then(|v| v["payload"]["id"].as_str())
        .ok_or_else(|| unsupported("缺少 thread ID"))
}
pub(in crate::edit) fn open(path: &Path, write: bool) -> AppResult<Connection> {
    let conn = Connection::open_with_flags(
        path,
        if write {
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_URI
        } else {
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI
        },
    )?;
    conn.busy_timeout(std::time::Duration::from_millis(250))?;
    for (table, columns) in TABLES {
        table_columns(&conn, table, columns)?;
    }
    let unknown_triggers:i64=conn.query_row("SELECT count(*) FROM sqlite_schema WHERE type='trigger' AND tbl_name IN ('thread_items','thread_turns','thread_realtime_items','thread_history_projection_state') AND name!='thread_realtime_items_projection_cleanup'",[],|r|r.get(0))?;
    if unknown_triggers > 0 {
        return Err(unsupported("历史库含未知触发器，无法确认受影响线程范围"));
    }
    let state = path.parent().unwrap().join("state_5.sqlite");
    if state.is_file() {
        let state = PathBuf::from(paths::strip_verbatim(
            &state.canonicalize()?.to_string_lossy(),
        ));
        let mut uri = url::Url::from_file_path(&state)
            .map_err(|_| unsupported("无法解析 Core 数据库的绝对路径"))?;
        uri.query_pairs_mut()
            .append_pair("mode", if write { "rw" } else { "ro" });
        conn.execute("ATTACH DATABASE ?1 AS core_state", [uri.as_str()])?;
        conn.prepare("SELECT id,title,first_user_message,preview FROM core_state.threads LIMIT 0")?;
    }
    if write {
        attach_turn_metadata_if_present(&conn, path)?;
    }
    Ok(conn)
}

fn attach_turn_metadata_if_present(conn: &Connection, history_db_path: &Path) -> AppResult<()> {
    let Some(parent) = history_db_path.parent() else {
        return Ok(());
    };
    let turn_meta = parent.join("turn_metadata_1.sqlite");
    let metadata = match fs::symlink_metadata(&turn_meta) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    if !metadata.is_file() || crate::path_safety::metadata_is_link_or_reparse(&metadata) {
        return Ok(());
    }
    let clean = PathBuf::from(paths::strip_verbatim(
        &turn_meta.canonicalize()?.to_string_lossy(),
    ));
    let Ok(mut uri) = url::Url::from_file_path(&clean) else {
        return Ok(());
    };
    uri.query_pairs_mut().append_pair("mode", "rw");
    conn.execute("ATTACH DATABASE ?1 AS turn_metadata", [uri.as_str()])?;
    let has_turns: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM turn_metadata.sqlite_schema WHERE type='table' AND name='turns')",
            [],
            |row| row.get(0),
        )
        .unwrap_or(false);
    if !has_turns
        || conn
            .prepare("SELECT id, rollout, turn_id FROM turn_metadata.turns LIMIT 0")
            .is_err()
    {
        let _ = conn.execute("DETACH DATABASE turn_metadata", []);
    }
    Ok(())
}

fn turn_metadata_attached(conn: &Connection) -> AppResult<bool> {
    Ok(conn
        .prepare("PRAGMA database_list")?
        .query_map([], |r| r.get::<_, String>(1))?
        .collect::<Result<Vec<_>, _>>()?
        .iter()
        .any(|name| name == "turn_metadata"))
}

#[cfg(test)]
pub(in crate::edit) fn capture(conn: &Connection, id: &str) -> AppResult<HistoryImage> {
    capture_for(conn, id, None)
}

fn capture_for(
    conn: &Connection,
    id: &str,
    identity: Option<&ProjectionIdentity>,
) -> AppResult<HistoryImage> {
    if !conn.is_autocommit() {
        return capture_rows(conn, id, identity);
    }
    // Pin all history tables in one SQLite read transaction. Attached WAL databases
    // do not share a commit clock; data_version fences also reject cross-DB races.
    for _ in 0..3 {
        let versions = data_versions(conn)?;
        let tx = conn.unchecked_transaction()?;
        let image = capture_rows(&tx, id, identity)?;
        tx.rollback()?;
        if data_versions(conn)? == versions {
            return Ok(image);
        }
    }
    Err(AppError::Other(
        "[PROJECTION_CHANGING] 数据库在读取期间持续更新，请刷新".into(),
    ))
}

fn attached(conn: &Connection) -> AppResult<bool> {
    Ok(conn
        .prepare("PRAGMA database_list")?
        .query_map([], |r| r.get::<_, String>(1))?
        .collect::<Result<Vec<_>, _>>()?
        .iter()
        .any(|name| name == "core_state"))
}

fn data_versions(conn: &Connection) -> AppResult<(i64, Option<i64>)> {
    Ok((
        conn.query_row("PRAGMA main.data_version", [], |r| r.get(0))?,
        if attached(conn)? {
            Some(conn.query_row("PRAGMA core_state.data_version", [], |r| r.get(0))?)
        } else {
            None
        },
    ))
}

fn capture_rows(
    conn: &Connection,
    id: &str,
    identity: Option<&ProjectionIdentity>,
) -> AppResult<HistoryImage> {
    let mut rows = BTreeMap::new();
    for (table, columns) in TABLES {
        let columns = table_columns(conn, table, columns)?;
        let names = columns
            .iter()
            .map(|c| quoted(&c.name))
            .collect::<Vec<_>>()
            .join(",");
        let mut q = conn.prepare(&format!(
            "SELECT {names} FROM {table} WHERE thread_id=?1 ORDER BY {}",
            if *table == "thread_history_projection_state" {
                "thread_id"
            } else {
                "rollout_ordinal"
            }
        ))?;
        let values = q
            .query_map([id], |r| {
                let mut value = serde_json::Map::new();
                for (i, column) in columns.iter().enumerate() {
                    value.insert(column.name.clone(), sql_to_json(r.get(i)?));
                }
                Ok(Value::Object(value))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        rows.insert((*table).into(), values);
        #[cfg(test)]
        if *table == "thread_items" {
            AFTER_ITEMS_READ.with(|hook| {
                if let Some(hook) = hook.borrow_mut().take() {
                    hook();
                }
            });
        }
    }
    let attached = attached(conn)?;
    let logical_id = identity.map_or(id, |v| v.thread_id.as_str());
    let summary = if attached {
        conn.query_row("SELECT title,first_user_message,preview FROM core_state.threads WHERE id=?1",[logical_id],|r|Ok(serde_json::json!({"title":r.get::<_,String>(0)?,"first_user_message":r.get::<_,String>(1)?,"preview":r.get::<_,String>(2)?}))).optional()?
    } else {
        None
    };
    let mut identity = identity.cloned();
    if let Some(identity) = &mut identity {
        identity.selected_rollout_path = if attached {
            conn.query_row(
                "SELECT rollout_path FROM core_state.threads WHERE id=?1",
                [logical_id],
                |r| r.get(0),
            )
            .optional()?
        } else {
            None
        };
    }
    Ok(HistoryImage {
        rows,
        summary,
        identity,
        invalidated_turn_ids: Vec::new(),
    })
}

#[cfg(test)]
thread_local! {
    pub(in crate::edit) static AFTER_ITEMS_READ: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
}

pub(in crate::edit) fn read(rollout: &Path, loaded: &LoadedFile) -> AppResult<HistoryImage> {
    observe(rollout, loaded).map(|(image, _)| image)
}

pub(in crate::edit) fn prepare(
    rollout: &Path,
    before: &LoadedFile,
    after: &LoadedFile,
    seed: Option<&HistoryImage>,
) -> AppResult<HistoryChange> {
    let before_image = read(rollout, before)?;
    if identity(before)? != identity(after)? {
        return Err(unsupported("恢复数据的 thread ID 与原会话不一致"));
    }
    let mut seed = seed.cloned();
    if let Some(seed) = &mut seed {
        // Snapshots from before physical identities were recorded are valid
        // only for an ordinary rollout whose physical and logical IDs coincide.
        if seed.identity.is_none()
            && before_image.identity.as_ref().is_some_and(|id| {
                id.thread_id == id.rollout_id
                    && seed
                        .rows
                        .values()
                        .flatten()
                        .all(|row| row["thread_id"] == id.thread_id)
            })
        {
            seed.identity = before_image.identity.clone();
        }
        if seed.identity != before_image.identity {
            return Err(unsupported(
                "恢复快照来自不同 rollout 或旧身份格式，请在隔离副本核对；未覆盖当前投影",
            ));
        }
        fill_snapshot_columns(&open(&path(rollout)?, false)?, seed, &before_image)?;
    }
    let mut after_image = project(after, seed.as_ref().unwrap_or(&before_image))?;
    after_image.invalidated_turn_ids = compute_invalidated_turn_ids(&before_image, &after_image);
    rotate_items_revision_if_changed(&before_image, &mut after_image, &after.hash);
    // A suffix after revert/fork is not the first user message of the logical
    // thread. Never derive its Core title/preview from the suffix alone.
    let inherited = before
        .parsed
        .iter()
        .flatten()
        .any(|v| codex_outer(v) == "session_meta" && !v["payload"]["history_base"].is_null());
    if seed.is_none() && !inherited {
        let old = first_user_summary(before)?;
        let new = first_user_summary(after)?;
        if old != new {
            if let Some(summary) = &mut after_image.summary {
                // Core metadata, not Desktop project state. Preserve an explicit title
                // and a goal-derived preview, as native metadata reconciliation does.
                if summary["title"].as_str().unwrap_or("").trim() == old.0 || summary["title"] == ""
                {
                    summary["title"] = Value::String(new.0.clone());
                }
                if summary["preview"] == old.1 || summary["preview"] == "" {
                    summary["preview"] = Value::String(new.1.clone());
                }
                summary["first_user_message"] = Value::String(new.1);
            }
        }
    }
    Ok(HistoryChange {
        path: path(rollout)?,
        before: before_image,
        after: after_image,
    })
}

pub(super) fn project(loaded: &LoadedFile, seed: &HistoryImage) -> AppResult<HistoryImage> {
    let h = model(loaded)?;
    let id = seed
        .identity
        .as_ref()
        .map(|v| v.rollout_id.as_str())
        .or_else(|| {
            seed.rows["thread_history_projection_state"]
                .first()
                .and_then(|r| r["thread_id"].as_str())
        })
        .unwrap_or(identity(loaded)?);
    let mut image = seed.clone();
    let mut positions = BTreeMap::new();
    let mut offset = 0u64;
    let mut next = 0u64;
    for (i, line) in loaded.lines.iter().enumerate() {
        let v = loaded.parsed[i].as_ref().unwrap();
        let ord = v["ordinal"].as_u64().unwrap();
        let end = offset
            + line.len() as u64
            + u64::from(i + 1 < loaded.lines.len() || loaded.trailing_newline);
        positions.insert(ord, (offset, end));
        offset = end;
        next = ord + 1;
    }
    let item_rows: BTreeMap<_, _> = seed.rows["thread_items"]
        .iter()
        .filter_map(|r| Some(((r["turn_id"].as_str()?, r["item_id"].as_str()?), r)))
        .collect();
    let mut lifecycle_by_turn: BTreeMap<&str, Vec<&Value>> = BTreeMap::new();
    for v in loaded.parsed.iter().flatten() {
        if matches!(
            codex_ptype(v),
            "task_started" | "task_complete" | "turn_aborted"
        ) {
            if let Some(turn) = v["payload"]["turn_id"].as_str() {
                lifecycle_by_turn.entry(turn).or_default().push(v);
            }
        }
    }
    let mut rows = Vec::new();
    for item in &h.items {
        let mut row = item_rows
            .get(&(item.key.turn.as_str(), item.key.id.as_str()))
            .map(|r| (*r).clone())
            .ok_or_else(|| {
                unsupported(format!(
                    "item {} 缺少原生投影或恢复快照；请先完成原生历史读取",
                    item.key.id
                ))
            })?;
        let raw = &loaded.parsed[*item.records.last().unwrap()]
            .as_ref()
            .unwrap()["payload"]["item"];
        let mut native: Value = serde_json::from_str(
            row["item_json"]
                .as_str()
                .ok_or_else(|| unsupported("原生 item_json 无效"))?,
        )?;
        let original = native.clone();
        if native["id"] != item.key.id {
            return Err(unsupported("原生投影 item ID 不一致"));
        }
        let text = raw["content"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|v| v["text"].as_str())
                    .collect::<Vec<_>>()
                    .join("")
            })
            .unwrap_or_default();
        if item.kind == "UserMessage" {
            let content = raw["content"]
                .as_array()
                .ok_or_else(|| unsupported("正式用户消息内容无效"))?;
            let projected = native["content"]
                .as_array_mut()
                .ok_or_else(|| unsupported("原生用户消息内容无效"))?;
            if content.len() != projected.len() {
                return Err(unsupported("原生用户消息内容块数量与正式消息不一致"));
            }
            for (source, target) in content.iter().zip(projected) {
                if source["type"] == "text" {
                    if target["type"] != "text" {
                        return Err(unsupported("原生用户消息内容块类型不一致"));
                    }
                    target["text"] = source["text"].clone();
                    if let Some(elements) = source.get("text_elements") {
                        target["text_elements"] = elements.clone();
                    }
                }
            }
        } else if item.kind == "AgentMessage" {
            native["text"] = Value::String(text);
            native["phase"] = raw["phase"].clone();
            if let Some(questions) = raw.get("questions") {
                native["questions"] = questions.clone();
            }
        }
        if native != original {
            row["item_json"] = Value::String(serde_json::to_string(&native)?);
        }
        row["rollout_ordinal"] =
            loaded.parsed[item.records[0]].as_ref().unwrap()["ordinal"].clone();
        row["updated_at_ordinal"] = loaded.parsed[*item.records.last().unwrap()]
            .as_ref()
            .unwrap()["ordinal"]
            .clone();
        rows.push(row);
    }
    rows.sort_by_key(|r| r["rollout_ordinal"].as_u64().unwrap_or(0));
    image.rows.insert("thread_items".into(), rows);
    let items = image.rows["thread_items"].clone();
    for turn in image.rows.get_mut("thread_turns").unwrap() {
        let tid = turn["turn_id"]
            .as_str()
            .ok_or_else(|| unsupported("投影回合 ID 无效"))?
            .to_owned();
        let lifecycle = lifecycle_by_turn
            .get(tid.as_str())
            .map(Vec::as_slice)
            .unwrap_or_default();
        let first = lifecycle
            .first()
            .ok_or_else(|| unsupported(format!("回合 {tid} 缺少生命周期记录")))?;
        let last = lifecycle.last().unwrap();
        turn["rollout_ordinal"] = first["ordinal"].clone();
        turn["rollout_byte_offset"] = Value::from(positions[&first["ordinal"].as_u64().unwrap()].0);
        if matches!(codex_ptype(last), "task_complete" | "turn_aborted") {
            turn["rollout_end_ordinal"] = last["ordinal"].clone();
            turn["rollout_end_byte_offset"] =
                Value::from(positions[&last["ordinal"].as_u64().unwrap()].1);
        }
        turn["first_user_item_id"] = items
            .iter()
            .find(|r| r["turn_id"] == tid && r["item_type"] == "userMessage")
            .map(|r| r["item_id"].clone())
            .unwrap_or(Value::Null);
        turn["final_agent_item_id"] = final_agent(&h, loaded, &tid, &BTreeMap::new(), true)
            .filter(|item| {
                turn["status"] != "inProgress"
                    || loaded.parsed[*item.records.last().unwrap()]
                        .as_ref()
                        .unwrap()["payload"]["item"]["phase"]
                        == "final_answer"
            })
            .map(|item| Value::String(item.key.id.clone()))
            .unwrap_or(Value::Null);
    }
    let mut checkpoint = seed.rows["thread_history_projection_state"]
        .first()
        .cloned()
        .unwrap_or_else(|| serde_json::json!({}));
    checkpoint["thread_id"] = Value::from(id);
    checkpoint["next_rollout_byte_offset"] = Value::from(offset);
    checkpoint["next_rollout_ordinal"] = Value::from(next);
    if checkpoint
        .get("items_revision_byte_offset")
        .is_some_and(|v| !v.is_null())
    {
        checkpoint["items_revision_byte_offset"] = Value::from(offset);
    }
    image
        .rows
        .insert("thread_history_projection_state".into(), vec![checkpoint]);
    Ok(image)
}

fn compute_invalidated_turn_ids(before: &HistoryImage, after: &HistoryImage) -> Vec<String> {
    let mut before_turns: BTreeMap<&str, (&Value, Vec<&Value>)> = BTreeMap::new();
    for turn in &before.rows["thread_turns"] {
        if let Some(tid) = turn["turn_id"].as_str() {
            before_turns.insert(tid, (turn, Vec::new()));
        }
    }
    for item in &before.rows["thread_items"] {
        if let Some(tid) = item["turn_id"].as_str() {
            if let Some(entry) = before_turns.get_mut(tid) {
                entry.1.push(item);
            }
        }
    }

    let mut after_turns: BTreeMap<&str, (&Value, Vec<&Value>)> = BTreeMap::new();
    for turn in &after.rows["thread_turns"] {
        if let Some(tid) = turn["turn_id"].as_str() {
            after_turns.insert(tid, (turn, Vec::new()));
        }
    }
    for item in &after.rows["thread_items"] {
        if let Some(tid) = item["turn_id"].as_str() {
            if let Some(entry) = after_turns.get_mut(tid) {
                entry.1.push(item);
            }
        }
    }

    let mut all_turn_ids = BTreeSet::new();
    all_turn_ids.extend(before_turns.keys().copied());
    all_turn_ids.extend(after_turns.keys().copied());

    all_turn_ids
        .into_iter()
        .filter(|tid| before_turns.get(tid) != after_turns.get(tid))
        .map(str::to_owned)
        .collect()
}

fn rotate_items_revision_if_changed(
    before: &HistoryImage,
    after: &mut HistoryImage,
    after_hash: &str,
) {
    if before.rows == after.rows {
        return;
    }
    let before_rev = before
        .rows
        .get("thread_history_projection_state")
        .and_then(|rows| rows.first())
        .and_then(|row| row.get("items_revision"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let Some(checkpoint) = after
        .rows
        .get_mut("thread_history_projection_state")
        .and_then(|rows| rows.first_mut())
        .and_then(Value::as_object_mut)
    else {
        return;
    };
    let next_offset = checkpoint
        .get("next_rollout_byte_offset")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let next_ordinal = checkpoint
        .get("next_rollout_ordinal")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if checkpoint.contains_key("items_revision") {
        let thread_id = checkpoint
            .get("thread_id")
            .and_then(Value::as_str)
            .unwrap_or("");
        let mut candidate =
            derive_items_revision(thread_id, after_hash, next_offset, next_ordinal, "");
        if before_rev.as_deref() == Some(candidate.as_str()) {
            candidate =
                derive_items_revision(thread_id, after_hash, next_offset, next_ordinal, ":rotated");
        }
        checkpoint.insert("items_revision".into(), Value::String(candidate));
    }
    if checkpoint.contains_key("items_revision_byte_offset") {
        checkpoint.insert(
            "items_revision_byte_offset".into(),
            Value::from(next_offset),
        );
    }
}

fn derive_items_revision(
    thread_id: &str,
    after_hash: &str,
    next_offset: u64,
    next_ordinal: u64,
    salt: &str,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"cc-sessions:items_revision:v1:");
    hasher.update(thread_id.as_bytes());
    hasher.update(b":");
    hasher.update(after_hash.as_bytes());
    hasher.update(b":");
    hasher.update(next_offset.to_string().as_bytes());
    hasher.update(b":");
    hasher.update(next_ordinal.to_string().as_bytes());
    hasher.update(salt.as_bytes());
    let digest = hasher.finalize();
    let mut out = String::with_capacity(32);
    for byte in &digest[..16] {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02X}");
    }
    out
}

pub(in crate::edit) fn replace(conn: &Connection, id: &str, image: &HistoryImage) -> AppResult<()> {
    let logical_id = id;
    if image
        .identity
        .as_ref()
        .is_some_and(|identity| identity.thread_id != logical_id)
    {
        return Err(unsupported("投影快照与逻辑会话身份不一致"));
    }
    let id = image
        .identity
        .as_ref()
        .map_or(id, |v| v.rollout_id.as_str());
    for (table, _) in TABLES {
        conn.execute(&format!("DELETE FROM {table} WHERE thread_id=?1"), [id])?;
    }
    for (table, columns) in TABLES {
        let columns = table_columns(conn, table, columns)?;
        let names = columns
            .iter()
            .map(|c| quoted(&c.name))
            .collect::<Vec<_>>()
            .join(",");
        let placeholders = vec!["?"; columns.len()].join(",");
        for row in &image.rows[*table] {
            if row["thread_id"] != id {
                return Err(unsupported("投影快照包含其他线程"));
            }
            let values = columns
                .iter()
                .map(|c| {
                    row.get(&c.name)
                        .ok_or_else(|| unsupported(format!("投影快照缺少字段 {table}.{}", c.name)))
                        .and_then(json_to_sql)
                })
                .collect::<AppResult<Vec<_>>>()?;
            conn.execute(
                &format!("INSERT INTO {table} ({names}) VALUES ({placeholders})"),
                rusqlite::params_from_iter(values),
            )?;
        }
    }
    if let Some(summary) = &image.summary {
        if conn.execute(
            "UPDATE core_state.threads SET title=?2,first_user_message=?3,preview=?4 WHERE id=?1",
            rusqlite::params![
                logical_id,
                summary["title"].as_str(),
                summary["first_user_message"].as_str(),
                summary["preview"].as_str()
            ],
        )? != 1
        {
            return Err(unsupported("目标线程元数据已不存在"));
        }
    }
    if turn_metadata_attached(conn)? {
        cleanup_turn_metadata_for_image(conn, id, image)?;
    }
    Ok(())
}

fn cleanup_turn_metadata_for_image(
    conn: &Connection,
    rollout_id: &str,
    image: &HistoryImage,
) -> AppResult<()> {
    let surviving_turns: BTreeSet<&str> = image
        .rows
        .get("thread_turns")
        .into_iter()
        .flatten()
        .filter_map(|row| row["turn_id"].as_str())
        .collect();
    let mut affected: BTreeSet<String> = image.invalidated_turn_ids.iter().cloned().collect();
    {
        let mut stmt =
            conn.prepare("SELECT turn_id FROM turn_metadata.turns WHERE rollout = ?1")?;
        let existing = stmt
            .query_map([rollout_id], |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        for turn_id in existing {
            if !surviving_turns.contains(turn_id.as_str()) {
                affected.insert(turn_id);
            }
        }
    }
    if affected.is_empty() {
        return Ok(());
    }
    let has_facts: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM turn_metadata.sqlite_schema WHERE type='table' AND name='facts')",
            [],
            |row| row.get(0),
        )
        .unwrap_or(false);
    for turn_id in affected {
        if has_facts {
            conn.execute(
                "DELETE FROM turn_metadata.facts WHERE turn IN (SELECT id FROM turn_metadata.turns WHERE rollout = ?1 AND turn_id = ?2)",
                rusqlite::params![rollout_id, &turn_id],
            )?;
        }
        conn.execute(
            "DELETE FROM turn_metadata.turns WHERE rollout = ?1 AND turn_id = ?2",
            rusqlite::params![rollout_id, &turn_id],
        )?;
    }
    Ok(())
}

impl HistoryChange {
    pub(in crate::edit) fn capture_current(
        &self,
        conn: &Connection,
        id: &str,
    ) -> AppResult<HistoryImage> {
        if self.before.identity != self.after.identity
            || self
                .before
                .identity
                .as_ref()
                .is_some_and(|v| v.thread_id != id)
        {
            return Err(unsupported("操作清单的投影身份不一致"));
        }
        capture_for(
            conn,
            self.before
                .identity
                .as_ref()
                .map_or(id, |v| v.rollout_id.as_str()),
            self.before.identity.as_ref(),
        )
    }
    pub(in crate::edit) fn can_reconcile(&self, current: &HistoryImage) -> bool {
        // Attached SQLite databases in WAL mode may commit separately on a crash.
        // Only finish components equal to the saved before/after images.
        (current.rows == self.before.rows || current.rows == self.after.rows)
            && (current.summary == self.before.summary || current.summary == self.after.summary)
            && current.identity == self.before.identity
    }
    pub(in crate::edit) fn begin(&self, id: &str) -> AppResult<Connection> {
        let conn = open(&self.path, true)?;
        conn.execute_batch("BEGIN IMMEDIATE")?;
        if self.capture_current(&conn, id)? != self.before {
            return Err(AppError::Other(
                "[EDIT_CONFLICT] 原生历史在预览后变化，未执行修改".into(),
            ));
        }
        Ok(conn)
    }
}

fn first_user_summary(loaded: &LoadedFile) -> AppResult<(String, String)> {
    let h = model(loaded)?;
    let mut title = String::new();
    let mut preview = String::new();
    for item in h.items.iter().filter(|it| it.kind == "UserMessage") {
        let raw = &loaded.parsed[*item.records.last().unwrap()]
            .as_ref()
            .unwrap()["payload"]["item"];
        let content = raw["content"]
            .as_array()
            .ok_or_else(|| unsupported("正式用户消息内容无效"))?;
        let text = content
            .iter()
            .filter_map(|c| c["text"].as_str())
            .collect::<String>();
        let text = text
            .split_once("## My request for Codex:")
            .map_or(text.as_str(), |(_, request)| request)
            .trim();
        if title.is_empty() {
            title = text.into();
        }
        if preview.is_empty() {
            preview = if !text.is_empty() {
                text.into()
            } else if content.iter().any(|c| {
                matches!(
                    c["type"].as_str(),
                    Some("image" | "local_image" | "file_id")
                )
            }) {
                "[Image]".into()
            } else if content
                .iter()
                .any(|c| matches!(c["type"].as_str(), Some("audio" | "local_audio")))
            {
                "[Audio]".into()
            } else {
                String::new()
            };
        }
        if !title.is_empty() && !preview.is_empty() {
            break;
        }
    }
    Ok((title, preview))
}
