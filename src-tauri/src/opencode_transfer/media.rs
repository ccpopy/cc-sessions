//! OpenCode 2.x 的附件可能由多个会话共用。blob_v2.session_id 只是标签，以实际引用为准。
use super::*;
use crate::atomic_file;
use crate::mutation_journal::MutationJournal;
use crate::path_safety::{validate_descendant, EntryKind};

const STORES: [(&str, &str); 2] = [("blob_v2", "id"), ("blob", "hash")];

fn references(tables: &[OpenCodeTableSnapshot], store: &str) -> HashSet<String> {
    let mut ids = HashSet::new();
    for table in tables {
        let key = match (store, table.name.as_str()) {
            ("blob_v2", "blob_ref_v2" | "session_asset") => "blob_id",
            ("blob", "blob_ref") => "hash",
            _ => continue,
        };
        ids.extend(
            table
                .rows
                .iter()
                .filter_map(|row| table_text(table, row, key)),
        );
    }
    ids
}

fn hash_of(table: &OpenCodeTableSnapshot, row: &[SnapshotValue]) -> AppResult<String> {
    table_text(table, row, "hash")
        .filter(|hash| {
            hash.len() == 64 && hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        })
        .ok_or_else(|| AppError::Other("OpenCode 附件的 SHA-256 无效".into()))
}

pub(super) fn export(
    connection: &Connection,
    data_dir: &Path,
    session_id: &str,
    tables: &mut Vec<OpenCodeTableSnapshot>,
) -> AppResult<BTreeMap<String, String>> {
    let mut files = BTreeMap::new();
    for (store, key) in STORES {
        let ids = references(tables, store);
        if ids.is_empty() {
            continue;
        }
        let columns = table_columns(connection, store)?;
        let table = read_table_rows(
            connection,
            store,
            &columns,
            SessionFilter::Values(key, ids.into_iter().collect()),
            session_id,
        )?;
        if store == "blob_v2" {
            for row in &table.rows {
                let hash = hash_of(&table, row)?;
                if files.contains_key(&hash) {
                    continue;
                }
                let path = data_dir.join("blobs").join(&hash);
                validate_descendant(data_dir, &path, EntryKind::File, false, "OpenCode 附件")?;
                files.insert(hash, STANDARD.encode(fs::read(path)?));
            }
        }
        tables.push(table);
    }
    Ok(files)
}

fn decode(encoded: &str, hash: &str) -> AppResult<Vec<u8>> {
    let bytes = STANDARD
        .decode(encoded)
        .map_err(|error| AppError::Other(format!("OpenCode 附件编码无效: {error}")))?;
    if atomic_file::fingerprint_bytes(&bytes).sha256_hex() != hash {
        return Err(AppError::Other(format!("OpenCode 附件校验失败: {hash}")));
    }
    Ok(bytes)
}

pub(super) fn validate(snapshot: &OpenCodeSessionSnapshot) -> AppResult<()> {
    let mut hashes = HashSet::new();
    for (store, key) in STORES {
        let mut ids = references(&snapshot.tables, store);
        if let Some(table) = snapshot.tables.iter().find(|t| t.name == store) {
            for row in &table.rows {
                let hash = hash_of(table, row)?;
                if !table_text(table, row, key).is_some_and(|id| ids.remove(&id)) {
                    return Err(AppError::Other(
                        "OpenCode 快照包含重复或未被引用的附件".into(),
                    ));
                }
                if store == "blob_v2" {
                    hashes.insert(hash);
                } else {
                    let Some(SnapshotValue::Blob(data)) = table
                        .columns
                        .iter()
                        .position(|c| c == "data")
                        .map(|i| &row[i])
                    else {
                        return Err(AppError::Other("OpenCode 旧版附件数据缺失".into()));
                    };
                    decode(data, &hash)?;
                }
            }
        }
        if !ids.is_empty() {
            return Err(AppError::Other(
                "OpenCode 快照缺少会话引用的附件记录".into(),
            ));
        }
    }
    if hashes.len() != snapshot.blob_files.len()
        || hashes.iter().any(|h| !snapshot.blob_files.contains_key(h))
    {
        return Err(AppError::Other(
            "OpenCode 会话的附件记录与文件不匹配".into(),
        ));
    }
    for (hash, encoded) in &snapshot.blob_files {
        decode(encoded, hash)?;
    }
    Ok(())
}

pub(super) fn already_stored(
    connection: &Connection,
    table: &OpenCodeTableSnapshot,
    row: &[SnapshotValue],
) -> AppResult<bool> {
    let existing = match table.name.as_str() {
        "blob_v2" => connection
            .query_row(
                "SELECT hash FROM blob_v2 WHERE id=?1",
                [table_text(table, row, "id")],
                |r| r.get::<_, String>(0),
            )
            .optional()?,
        "blob" => connection
            .query_row(
                "SELECT data FROM blob WHERE hash=?1",
                [table_text(table, row, "hash")],
                |r| r.get::<_, Vec<u8>>(0),
            )
            .optional()?
            .map(|bytes| atomic_file::fingerprint_bytes(&bytes).sha256_hex()),
        _ => return Ok(false),
    };
    let Some(existing) = existing else {
        return Ok(false);
    };
    if existing != hash_of(table, row)? {
        return Err(AppError::Other(
            "OpenCode 本地存在内容不同的同 ID 附件，未覆盖".into(),
        ));
    }
    Ok(true)
}

pub(super) fn restore(
    data_dir: &Path,
    snapshot: &OpenCodeSessionSnapshot,
    journal: &mut MutationJournal,
) -> AppResult<()> {
    for (hash, encoded) in &snapshot.blob_files {
        let dir = data_dir.join("blobs");
        let path = dir.join(hash);
        if validate_descendant(data_dir, &path, EntryKind::File, true, "OpenCode 附件")? {
            if atomic_file::fingerprint(&path)?.sha256_hex() != *hash {
                return Err(AppError::Other(format!(
                    "OpenCode 本地附件校验失败，未覆盖: {hash}"
                )));
            }
            continue;
        }
        fs::create_dir_all(&dir)?;
        let bytes = decode(encoded, hash)?;
        journal.mutate_file(&path, || {
            atomic_file::create_with_writer_if_absent(&path, |file| {
                file.write_all(&bytes)?;
                Ok(())
            })
        })?;
    }
    Ok(())
}
