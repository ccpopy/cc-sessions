//! 以原生注解为准，原子更新标题或归档状态，并同步现有的摘要和搜索头。
use std::fs;
use std::io::Write;
use std::ops::Range;
use std::path::Path;

use rusqlite::{params, Connection, OpenFlags, TransactionBehavior};

use super::{
    decode_locator_raw, is_ident_char, is_ident_start, parse_pbtxt_string, resolve_app_dir,
    resolve_transcript_path, same_dir, SQLITE_BUSY_TIMEOUT,
};
use crate::antigravity_transfer::{
    db_write_error, table_columns, validate_db_paths, validate_session_id,
};
use crate::error::{AppError, AppResult};
use crate::models::ProviderDirs;
use crate::mutation_journal::{
    commit_transaction_with_compensation, rollback_transaction_with_compensation, MutationJournal,
};
use crate::path_safety::{validate_descendant, EntryKind};
use crate::{atomic_file, family};

#[derive(Default)]
pub(super) struct Annotation {
    pub(super) title: Option<String>,
    pub(super) archived: bool,
    title_span: Option<Range<usize>>,
    archived_span: Option<Range<usize>>,
    timestamp_span: Option<Range<usize>>,
}

#[derive(Clone, Copy)]
pub(crate) enum Change<'a> {
    Title(&'a str),
    Archived(bool),
}

fn skip_space(bytes: &[u8], i: &mut usize) {
    while *i < bytes.len() {
        if bytes[*i] == b'#' {
            while *i < bytes.len() && bytes[*i] != b'\n' {
                *i += 1;
            }
        } else if bytes[*i].is_ascii_whitespace() {
            *i += 1;
        } else {
            break;
        }
    }
}

fn invalid_annotation() -> AppError {
    AppError::Other("Antigravity 注解字段重复或格式不完整，无法安全修改".into())
}

// 仅记录目标值的字节范围，保留同一行上的其他字段、嵌套消息、转义和注释。
pub(super) fn parse(content: &str) -> AppResult<Annotation> {
    let mut info = Annotation::default();
    let bytes = content.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        skip_space(bytes, &mut i);
        if i == bytes.len() {
            break;
        }
        if matches!(bytes[i], b';' | b',') {
            i += 1;
            continue;
        }
        if !is_ident_start(bytes[i]) {
            return Err(invalid_annotation());
        }
        let start = i;
        while i < bytes.len() && is_ident_char(bytes[i]) {
            i += 1;
        }
        let key = &content[start..i];
        skip_space(bytes, &mut i);
        if bytes.get(i) == Some(&b':') {
            i += 1;
            skip_space(bytes, &mut i);
        } else if !matches!(bytes.get(i), Some(b'{' | b'<')) {
            return Err(invalid_annotation());
        }
        let value_start = i;
        let mut string = None;
        match bytes.get(i).copied().ok_or_else(invalid_annotation)? {
            b'"' | b'\'' => {
                let mut value = parse_pbtxt_string(bytes, &mut i)?;
                loop {
                    let mut next = i;
                    skip_space(bytes, &mut next);
                    if !matches!(bytes.get(next), Some(b'"' | b'\'')) {
                        break;
                    }
                    i = next;
                    value.push_str(&parse_pbtxt_string(bytes, &mut i)?);
                }
                string = Some(value);
            }
            b'{' | b'<' | b'[' => {
                let mut closing = Vec::new();
                loop {
                    skip_space(bytes, &mut i);
                    let b = *bytes.get(i).ok_or_else(invalid_annotation)?;
                    match b {
                        b'"' | b'\'' => {
                            parse_pbtxt_string(bytes, &mut i)?;
                            continue;
                        }
                        b'{' => closing.push(b'}'),
                        b'<' => closing.push(b'>'),
                        b'[' => closing.push(b']'),
                        b'}' | b'>' | b']' => {
                            if closing.pop() != Some(b) {
                                return Err(invalid_annotation());
                            }
                        }
                        _ => {}
                    }
                    i += 1;
                    if closing.is_empty() {
                        break;
                    }
                }
            }
            _ => {
                while i < bytes.len()
                    && (is_ident_char(bytes[i]) || matches!(bytes[i], b'-' | b'+' | b'.'))
                {
                    i += 1;
                }
                if i == value_start {
                    return Err(invalid_annotation());
                }
            }
        }
        let span = value_start..i;
        match key {
            "title" if info.title_span.is_none() => {
                info.title = Some(string.ok_or_else(invalid_annotation)?.trim().to_owned());
                info.title_span = Some(span);
            }
            "archived" if info.archived_span.is_none() => {
                info.archived = match &content[span.clone()] {
                    "true" | "1" => true,
                    "false" | "0" => false,
                    _ => return Err(invalid_annotation()),
                };
                info.archived_span = Some(span);
            }
            "archival_status_timestamp"
                if info.timestamp_span.is_none() && matches!(bytes[value_start], b'{' | b'<') =>
            {
                info.timestamp_span = Some(span);
            }
            "title" | "archived" | "archival_status_timestamp" => return Err(invalid_annotation()),
            _ => {}
        }
    }
    Ok(info)
}

fn replace_field(content: &mut String, key: &str, span: Option<Range<usize>>, value: &str) {
    if let Some(range) = span {
        content.replace_range(range, value);
    } else {
        if !content.is_empty() && !content.ends_with('\n') {
            content.push('\n');
        }
        content.push_str(&format!("{key}:{value}\n"));
    }
}

pub(crate) fn update(
    dirs: &ProviderDirs,
    id: &str,
    locator: Option<&str>,
    change: Change<'_>,
    lock: &family::FamilyLock,
) -> AppResult<()> {
    validate_session_id(id)?;
    if let Change::Title(title) = change {
        if title.chars().any(char::is_control) {
            return Err(AppError::Other("标题不能包含控制字符".into()));
        }
    }
    let cli = dirs.antigravity_path();
    let app = resolve_app_dir(dirs.antigravity_app_dir.as_deref().unwrap_or(""));
    let mut roots = vec![cli];
    if !same_dir(&roots[0], &app) {
        roots.push(app);
    }
    let locator = locator.map(decode_locator_raw).transpose()?;
    family::with_roots(lock, &roots, |_| {
        let mut selected = None;
        for root in &roots {
            let Some(transcript) = resolve_transcript_path(root, id) else {
                continue;
            };
            if locator.as_ref().is_some_and(|loc| {
                loc.session != id
                    || Path::new(&loc.root) != root
                    || Path::new(&loc.transcript) != transcript
            }) {
                continue;
            }
            validate_descendant(
                root,
                &transcript,
                EntryKind::File,
                false,
                "Antigravity 会话日志",
            )?;
            if selected.replace(root).is_some() {
                return Err(AppError::Other(
                    "Antigravity 两个目录中存在同 ID 会话，请从列表选择具体会话".into(),
                ));
            }
        }
        let root = selected
            .ok_or_else(|| AppError::NotFound("Antigravity 会话位置已变化，请刷新列表".into()))?;
        update_locked(root, id, change)
    })
}

fn update_locked(root: &Path, id: &str, change: Change<'_>) -> AppResult<()> {
    let db = root.join("conversation_summaries.db");
    let mut conn = if validate_db_paths(root, &db)? {
        let c = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        c.busy_timeout(SQLITE_BUSY_TIMEOUT)?;
        Some(c)
    } else {
        None
    };
    let tx = conn
        .as_mut()
        .map(|c| c.transaction_with_behavior(TransactionBehavior::Immediate))
        .transpose()
        .map_err(db_write_error)?;
    let path = root.join("annotations").join(format!("{id}.pbtxt"));
    let exists = validate_descendant(root, &path, EntryKind::File, true, "Antigravity 注解")?;
    let mut content = if exists {
        fs::read_to_string(&path)?
    } else {
        String::new()
    };
    let expected = exists.then(|| atomic_file::fingerprint_bytes(content.as_bytes()));
    let info = parse(&content)?;
    match change {
        Change::Title(title) => replace_field(
            &mut content,
            "title",
            info.title_span,
            &serde_json::to_string(title)?,
        ),
        Change::Archived(archived) => {
            let now = chrono::Utc::now();
            let timestamp = format!(
                "{{seconds:{} nanos:{}}}",
                now.timestamp(),
                now.timestamp_subsec_nanos()
            );
            // 从后往前替换，值的长度变化不影响前面字段的偏移。
            let mut fields = [
                (
                    "archived",
                    info.archived_span,
                    if archived { "true" } else { "false" },
                ),
                (
                    "archival_status_timestamp",
                    info.timestamp_span,
                    timestamp.as_str(),
                ),
            ];
            fields.sort_by_key(|(_, span, _)| std::cmp::Reverse(span.as_ref().map(|s| s.start)));
            for (key, span, value) in fields {
                replace_field(&mut content, key, span, value);
            }
        }
    }
    if let Some(tx) = &tx {
        update_index(tx, id, change)?;
    }
    fs::create_dir_all(root.join("annotations"))?;
    let write = || {
        let write_bytes = |w: &mut atomic_file::AtomicWriter| {
            w.write_all(content.as_bytes())?;
            Ok(())
        };
        match expected {
            Some(ref old) => atomic_file::replace_with_writer_if_unchanged(&path, old, write_bytes),
            None => atomic_file::create_with_writer_if_absent(&path, write_bytes),
        }
    };
    let Some(tx) = tx else {
        return write();
    };
    let mut journal = MutationJournal::default();
    if let Err(error) = journal.mutate_file(&path, write) {
        return Err(rollback_transaction_with_compensation(tx, journal, error));
    }
    commit_transaction_with_compensation(tx, journal)
}

fn update_index(db: &Connection, id: &str, change: Change<'_>) -> AppResult<()> {
    let columns = table_columns(db, "conversation_summaries")?;
    if columns.iter().any(|c| c == "not_fully_idle") && db.query_row(
        "SELECT EXISTS(SELECT 1 FROM conversation_summaries WHERE conversation_id=?1 AND not_fully_idle<>0)",[id],|r|r.get::<_,bool>(0),
    )? {
        return Err(AppError::Other("[SESSION_BUSY] Antigravity 会话正在运行，请等待完成后重试".into()));
    }
    if let Change::Title(title) = change {
        if !columns.is_empty() {
            db.execute(
                "UPDATE conversation_summaries SET title=?1 WHERE conversation_id=?2",
                params![title, id],
            )?;
        }
    }
    // -1 是会话头，其余行是正文分块。
    let fts = table_columns(db, "conversations_fts")?;
    if fts.iter().any(|c| c == "chunk_index") {
        match change {
            Change::Title(title) => db.execute("UPDATE conversations_fts SET title=?1 WHERE conversation_id=?2 AND chunk_index=-1", params![title,id])?,
            Change::Archived(v) => db.execute("UPDATE conversations_fts SET archived=?1 WHERE conversation_id=?2 AND chunk_index=-1", params![v,id])?,
        };
    }
    Ok(())
}
