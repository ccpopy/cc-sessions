//! Claude Code 会话重命名与项目目录迁移。

use std::fs::{self, File};
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::Value;

use crate::error::{AppError, AppResult};
use crate::models::MoveSessionCwdReport;
use crate::{claude_sessions, paths};

#[cfg(unix)]
mod native_activity;
mod source_version;
#[cfg(all(test, unix))]
mod unix_tests;

static MOVE_SEQUENCE: AtomicU64 = AtomicU64::new(0);

#[cfg(test)]
thread_local! {
    static AFTER_STAGE: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
    static AFTER_DETACH: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
    static AFTER_PUBLISH: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
}

#[derive(Debug)]
struct MoveArtifact {
    source: PathBuf,
    destination: PathBuf,
    stage: PathBuf,
    backup: PathBuf,
}

pub fn rename_session(
    claude_dir: &Path,
    session_id: &str,
    rollout_path: Option<&str>,
    title: &str,
) -> AppResult<u32> {
    let _measurement = crate::operation_metrics::Measurement::for_source("claude_rename", "claude");
    let title = title.trim();
    if title.is_empty() {
        return Err(AppError::Other("会话名称不能为空".into()));
    }
    if title.chars().count() > 120 {
        return Err(AppError::Other("会话名称过长（最多 120 个字符）".into()));
    }
    let session = claude_sessions::resolve_session_summary(claude_dir, session_id, rollout_path)?;
    claude_sessions::invalidate_summary(Path::new(&session.rollout_path));
    crate::repair::append_custom_title(Path::new(&session.rollout_path), session_id, title)?;
    Ok(1)
}

pub fn move_session_cwd(
    claude_dir: &Path,
    session_id: &str,
    rollout_path: Option<&str>,
    target_cwd: &str,
) -> AppResult<MoveSessionCwdReport> {
    move_session_cwd_with_options(claude_dir, session_id, rollout_path, target_cwd, false)
}

pub fn move_session_cwd_with_options(
    claude_dir: &Path,
    session_id: &str,
    rollout_path: Option<&str>,
    target_cwd: &str,
    preserve_path_case: bool,
) -> AppResult<MoveSessionCwdReport> {
    let target_cwd = normalize_target_cwd(target_cwd, preserve_path_case)?;
    let _measurement = crate::operation_metrics::Measurement::for_source("claude_move", "claude");
    let session = claude_sessions::resolve_session_summary(claude_dir, session_id, rollout_path)?;
    let source_transcript = PathBuf::from(&session.rollout_path);
    claude_sessions::invalidate_summary(&source_transcript);
    claude_sessions::validate_main_transcript(claude_dir, &source_transcript, session_id)?;
    let destination_project = claude_sessions::project_dir_for_cwd(claude_dir, &target_cwd);
    let destination_transcript = destination_project.join(format!("{session_id}.jsonl"));
    let transcript_stays_in_place =
        same_existing_entry(&source_transcript, &destination_transcript)?;
    if transcript_stays_in_place && session.cwd == target_cwd {
        return Ok(MoveSessionCwdReport {
            recovery_manifest: None,
            desktop_restart_required: false,
            old_cwd: session.cwd,
            new_cwd: target_cwd,
            threads_updated: 0,
            rollout_rewritten: false,
            desktop_project_synced: false,
            artifacts_moved: 0,
            history_rows_updated: 0,
            target_project_id: None,
            requires_project_open: false,
        });
    }

    #[cfg(unix)]
    native_activity::ensure_stopped()?;
    #[cfg(windows)]
    ensure_windows_session_not_active(claude_dir, session_id)?;
    ensure_plain_directory(&paths::claude_projects_dir(claude_dir), "Claude projects")?;
    ensure_plain_directory_path(&destination_project, "Claude 目标项目目录")?;
    let sequence = MOVE_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let recovery_root = claude_dir.join(".cc-sessions-moves");
    ensure_plain_directory_path(&recovery_root, "Claude 迁移恢复目录")?;
    // Recovery directories outlive the process; PID and sequence alone repeat across runs.
    let stage_root = recovery_root.join(format!(
        ".ccsm-move-stage-{}-{}-{sequence}",
        chrono::Utc::now().format("%Y%m%dT%H%M%S%9fZ"),
        std::process::id()
    ));
    if stage_root.exists() {
        return Err(AppError::Other(format!(
            "Claude 迁移暂存目录已存在: {}",
            stage_root.to_string_lossy()
        )));
    }
    fs::create_dir(&stage_root)?;

    let source_sidecar = claude_sessions::sidecar_path_for(&source_transcript)
        .ok_or_else(|| AppError::Path("Claude transcript 无法计算 sidecar".into()))?;
    let destination_sidecar = claude_sessions::sidecar_path_for(&destination_transcript)
        .ok_or_else(|| AppError::Path("Claude 目标 transcript 无法计算 sidecar".into()))?;
    let companions = claude_sessions::companion_files_for(&source_transcript)?;
    let mut artifacts = Vec::new();
    artifacts.push(MoveArtifact {
        source: source_transcript.clone(),
        destination: destination_transcript.clone(),
        stage: stage_root.join("transcript.jsonl"),
        backup: stage_root.join("source-transcript"),
    });
    if path_exists(&source_sidecar)? {
        artifacts.push(MoveArtifact {
            source: source_sidecar.clone(),
            destination: destination_sidecar,
            stage: stage_root.join("sidecar"),
            backup: stage_root.join("source-sidecar"),
        });
    }
    for (index, source) in companions.iter().enumerate() {
        let name = source.file_name().ok_or_else(|| {
            AppError::Path(format!(
                "Claude companion 文件名无效: {}",
                source.to_string_lossy()
            ))
        })?;
        artifacts.push(MoveArtifact {
            source: source.clone(),
            destination: destination_project.join(name),
            stage: stage_root.join("companions").join(name),
            backup: stage_root.join(format!("source-companion-{index}")),
        });
    }

    let versions = artifacts
        .iter()
        .map(|asset| source_version::capture(&asset.source))
        .collect::<AppResult<Vec<_>>>()?;
    let source_sidecar_existed = path_exists(&source_sidecar)?;
    let operation = (|| -> AppResult<(u32, u32)> {
        for artifact in &artifacts {
            if path_exists(&artifact.destination)?
                && !same_existing_entry(&artifact.source, &artifact.destination)?
            {
                return Err(AppError::Other(format!(
                    "Claude 目标项目中已存在同名会话资产: {}",
                    artifact.destination.to_string_lossy()
                )));
            }
            if path_exists(&artifact.backup)? {
                return Err(AppError::Other(format!(
                    "Claude 源目录存在未清理的迁移备份: {}",
                    artifact.backup.to_string_lossy()
                )));
            }
        }

        let manifest = serde_json::json!({
            "version":1,"session_id":session_id,"status":"prepared",
            "assets":artifacts.iter().zip(&versions).map(|(a,v)| serde_json::json!({"source":a.source,"destination":a.destination,"backup":a.backup,"version":v})).collect::<Vec<_>>()
        });
        crate::atomic_file::create_with_writer_if_absent(
            &stage_root.join("move-manifest.json"),
            |file| {
                serde_json::to_writer(file, &manifest)?;
                Ok(())
            },
        )?;
        rewrite_jsonl(
            &source_transcript,
            &artifacts[0].stage,
            &target_cwd,
            Some(session_id),
        )?;
        for artifact in artifacts.iter().skip(1) {
            if artifact.source == source_sidecar {
                copy_tree_with_cwd(&artifact.source, &artifact.stage, &target_cwd)?;
            } else {
                copy_regular_file(&artifact.source, &artifact.stage)?;
            }
        }
        let staged_versions = artifacts
            .iter()
            .map(|asset| source_version::capture(&asset.stage))
            .collect::<AppResult<Vec<_>>>()?;

        #[cfg(test)]
        AFTER_STAGE.with(|hook| {
            if let Some(hook) = hook.borrow_mut().take() {
                hook();
            }
        });
        let _guards =
            source_version::guard(&artifacts, &versions, source_version::Location::Source)?;
        if path_exists(&source_sidecar)? != source_sidecar_existed
            || claude_sessions::companion_files_for(&source_transcript)? != companions
        {
            return Err(source_version::conflict());
        }
        for (asset, version) in artifacts.iter().zip(&versions) {
            source_version::check(&asset.source, version)?;
        }
        // Windows cannot rename a directory while descendant handles are held.
        // Reacquire on the detached source and verify its full version before publishing.
        drop(_guards);
        for (backed_up, artifact) in artifacts.iter().enumerate() {
            if let Err(error) =
                crate::atomic_file::rename_file_no_replace(&artifact.source, &artifact.backup)
            {
                let rollback = rollback_source_backups(&artifacts[..backed_up]);
                return Err(with_rollback(error.into(), rollback));
            }
        }

        #[cfg(test)]
        AFTER_DETACH.with(|hook| {
            if let Some(hook) = hook.borrow_mut().take() {
                hook();
            }
        });

        let mut backup_guards = Some(
            match source_version::guard(&artifacts, &versions, source_version::Location::Backup) {
                Ok(guards) => guards,
                Err(error) => {
                    return Err(with_rollback(error, rollback_source_backups(&artifacts)))
                }
            },
        );
        for (asset, version) in artifacts.iter().zip(&versions) {
            if let Err(error) = source_version::check(&asset.backup, version) {
                drop(backup_guards.take());
                return Err(with_rollback(error, rollback_source_backups(&artifacts)));
            }
        }
        let mut published = 0usize;
        for artifact in &artifacts {
            let boundary = backup_guards.as_ref().unwrap().recheck().and_then(|_| {
                check_detached_sources(
                    &artifacts,
                    published,
                    &source_sidecar,
                    source_sidecar_existed,
                )
            });
            if let Err(error) = boundary {
                drop(backup_guards.take());
                return Err(with_rollback(
                    error,
                    rollback_published(&artifacts[..published], &artifacts),
                ));
            }
            if let Some(parent) = artifact.destination.parent() {
                if let Err(error) = fs::create_dir_all(parent) {
                    drop(backup_guards.take());
                    let rollback = rollback_published(&artifacts[..published], &artifacts);
                    return Err(with_rollback(error.into(), rollback));
                }
            }
            if let Err(error) =
                crate::atomic_file::rename_file_no_replace(&artifact.stage, &artifact.destination)
            {
                drop(backup_guards.take());
                let rollback = rollback_published(&artifacts[..published], &artifacts);
                return Err(with_rollback(error.into(), rollback));
            }
            published += 1;
        }

        #[cfg(test)]
        AFTER_PUBLISH.with(|hook| {
            if let Some(hook) = hook.borrow_mut().take() {
                hook();
            }
        });

        let verify_path = if transcript_stays_in_place {
            &source_transcript
        } else {
            &destination_transcript
        };
        let verify = match claude_sessions::resolve_session_summary(
            claude_dir,
            session_id,
            Some(verify_path.to_string_lossy().as_ref()),
        ) {
            Ok(verify) => verify,
            Err(error) => {
                drop(backup_guards.take());
                let rollback = rollback_published(&artifacts[..published], &artifacts);
                return Err(with_rollback(error, rollback));
            }
        };
        if verify.cwd != target_cwd {
            drop(backup_guards.take());
            let rollback = rollback_published(&artifacts[..published], &artifacts);
            return Err(with_rollback(
                AppError::Other(format!(
                    "Claude 迁移后 transcript cwd 校验失败: 期望 {target_cwd}，实际 {}",
                    verify.cwd
                )),
                rollback,
            ));
        }

        // Check both detached sources and the published files. A native process may
        // have reopened either path. Drop destination handles before any rollback.
        let final_check = (|| -> AppResult<u32> {
            let _destination_guards = source_version::guard(
                &artifacts,
                &staged_versions,
                source_version::Location::Destination,
            )?;
            backup_guards.as_ref().unwrap().recheck()?;
            check_detached_sources(
                &artifacts,
                published,
                &source_sidecar,
                source_sidecar_existed,
            )?;
            for ((asset, source), staged) in artifacts.iter().zip(&versions).zip(&staged_versions) {
                source_version::check(&asset.backup, source)?;
                source_version::check(&asset.destination, staged)?;
            }
            crate::history::rewrite_project_for_session(
                &paths::history_path(claude_dir),
                session_id,
                &target_cwd,
            )
        })();
        let history_rows = match final_check {
            Ok(updated) => updated,
            Err(error) => {
                drop(backup_guards.take());
                let rollback = rollback_published(&artifacts[..published], &artifacts);
                return Err(with_rollback(error, rollback));
            }
        };
        Ok((artifacts.len() as u32, history_rows))
    })();

    let result = match operation {
        Ok(result) => result,
        Err(error) => {
            return Err(AppError::Other(format!(
                "{error}；迁移材料已保留：{}",
                stage_root.to_string_lossy()
            )));
        }
    };

    // Never delete the sole copy still reachable by a native process's old handle.
    // Retained source assets and the durable manifest also survive process interruption.
    crate::atomic_file::overwrite_with_writer(&stage_root.join("status.json"), |file| {
        serde_json::to_writer(
            file,
            &serde_json::json!({"status":"committed","source_backups_retained":true}),
        )?;
        Ok(())
    })
    .map_err(|error| {
        AppError::Other(format!(
            "[MOVE_RECOVERY] 迁移已提交，但完成记录未保存：{error}；材料：{}",
            stage_root.to_string_lossy()
        ))
    })?;
    if let Some(source_project) = source_transcript.parent() {
        remove_empty_directory(source_project).ok();
    }

    Ok(MoveSessionCwdReport {
        recovery_manifest: Some(
            stage_root
                .join("move-manifest.json")
                .to_string_lossy()
                .into_owned(),
        ),
        desktop_restart_required: false,
        old_cwd: session.cwd,
        new_cwd: target_cwd,
        threads_updated: 0,
        rollout_rewritten: true,
        desktop_project_synced: false,
        artifacts_moved: if transcript_stays_in_place {
            0
        } else {
            result.0
        },
        history_rows_updated: result.1,
        target_project_id: None,
        requires_project_open: false,
    })
}

fn check_detached_sources(
    artifacts: &[MoveArtifact],
    published: usize,
    sidecar: &Path,
    sidecar_existed: bool,
) -> AppResult<()> {
    for (index, asset) in artifacts.iter().enumerate() {
        if path_exists(&asset.source)?
            && (index >= published || !same_existing_entry(&asset.source, &asset.destination)?)
        {
            return Err(source_version::conflict());
        }
    }
    if !sidecar_existed && path_exists(sidecar)? {
        return Err(source_version::conflict());
    }
    for companion in claude_sessions::companion_files_for(&artifacts[0].source)? {
        let mut expected = false;
        for asset in &artifacts[..published] {
            if same_existing_entry(&companion, &asset.destination)? {
                expected = true;
                break;
            }
        }
        if !expected {
            return Err(source_version::conflict());
        }
    }
    Ok(())
}

fn normalize_target_cwd(raw: &str, preserve_path_case: bool) -> AppResult<String> {
    let raw = paths::strip_verbatim(raw.trim());
    if raw.is_empty() || raw.chars().any(char::is_control) {
        return Err(AppError::Path("Claude 目标工作目录无效".into()));
    }
    let path = PathBuf::from(&raw);
    if !path.is_absolute() {
        return Err(AppError::Path(format!("工作目录必须是绝对路径: {raw}")));
    }
    let canonical = path.canonicalize().map_err(|error| {
        AppError::NotFound(format!("工作目录不存在或无法访问: {raw} ({error})"))
    })?;
    if !canonical.is_dir() {
        return Err(AppError::Path(format!(
            "目标工作目录不是文件夹: {}",
            canonical.to_string_lossy()
        )));
    }
    if preserve_path_case {
        normalize_preserved_target_cwd(&raw)
    } else {
        Ok(paths::strip_verbatim(&canonical.to_string_lossy()))
    }
}

fn normalize_preserved_target_cwd(raw: &str) -> AppResult<String> {
    let path = Path::new(raw);
    if path
        .components()
        .any(|component| matches!(component, std::path::Component::ParentDir))
    {
        return Err(AppError::Path(
            "保留路径大小写时不能包含父目录片段 '..'".into(),
        ));
    }
    let normalized = path.components().collect::<PathBuf>();
    let mut stored = paths::strip_verbatim(&normalized.to_string_lossy());
    if looks_like_windows_path(&stored) {
        stored = stored.replace('/', "\\");
    }
    trim_trailing_separators(&mut stored);
    Ok(stored)
}

fn looks_like_windows_path(path: &str) -> bool {
    (path.as_bytes().get(1) == Some(&b':')
        && path.as_bytes().first().is_some_and(u8::is_ascii_alphabetic))
        || path.starts_with("\\\\")
        || path.starts_with("//")
}

fn trim_trailing_separators(path: &mut String) {
    let is_unix_root = path == "/";
    let is_drive_root = path.len() == 3
        && path.as_bytes().get(1) == Some(&b':')
        && matches!(path.as_bytes().get(2), Some(b'\\') | Some(b'/'));
    if !is_unix_root && !is_drive_root {
        while path.len() > 1 && (path.ends_with('/') || path.ends_with('\\')) {
            path.pop();
        }
    }
}

fn rewrite_jsonl(
    source: &Path,
    destination: &Path,
    target_cwd: &str,
    expected_session_id: Option<&str>,
) -> AppResult<()> {
    let metadata = fs::symlink_metadata(source)?;
    if !metadata.is_file() || crate::path_safety::metadata_is_link_or_reparse(&metadata) {
        return Err(AppError::Path(format!(
            "Claude JSONL 不是普通文件: {}",
            source.to_string_lossy()
        )));
    }
    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut writer = BufWriter::new(File::create(destination)?);
    let mut found_session_id = expected_session_id.is_none();
    for (line_number, line) in BufReader::new(File::open(source)?).lines().enumerate() {
        let line = line?;
        if line.trim().is_empty() {
            writeln!(writer)?;
            continue;
        }
        let mut value: Value = serde_json::from_str(&line).map_err(|error| {
            AppError::Other(format!(
                "Claude JSONL 第 {} 行损坏 {}: {error}",
                line_number + 1,
                source.to_string_lossy()
            ))
        })?;
        if let Some(actual) = value.get("sessionId").and_then(Value::as_str) {
            if let Some(expected) = expected_session_id {
                if actual != expected {
                    return Err(AppError::Other(format!(
                        "Claude transcript sessionId 不匹配: 期望 {expected}，实际 {actual}"
                    )));
                }
                found_session_id = true;
            }
        }
        if let Some(object) = value.as_object_mut() {
            if object.contains_key("cwd") {
                object.insert("cwd".into(), Value::String(target_cwd.to_string()));
            }
        }
        serde_json::to_writer(&mut writer, &value)?;
        writeln!(writer)?;
    }
    writer.flush()?;
    writer.get_ref().sync_all()?;
    if !found_session_id {
        return Err(AppError::Other(format!(
            "Claude transcript 缺少 sessionId: {}",
            source.to_string_lossy()
        )));
    }
    Ok(())
}

fn copy_tree_with_cwd(source: &Path, destination: &Path, target_cwd: &str) -> AppResult<()> {
    let metadata = fs::symlink_metadata(source)?;
    if crate::path_safety::metadata_is_link_or_reparse(&metadata) {
        return Err(AppError::Path(format!(
            "Claude sidecar 包含链接或 junction: {}",
            source.to_string_lossy()
        )));
    }
    if metadata.is_file() {
        if source.extension().and_then(|value| value.to_str()) == Some("jsonl") {
            return rewrite_jsonl(source, destination, target_cwd, None);
        }
        return copy_regular_file(source, destination);
    }
    if !metadata.is_dir() {
        return Err(AppError::Path(format!(
            "Claude sidecar 不是文件或目录: {}",
            source.to_string_lossy()
        )));
    }
    fs::create_dir_all(destination)?;
    for entry in walkdir::WalkDir::new(source)
        .follow_links(false)
        .min_depth(1)
    {
        let entry = entry.map_err(|error| AppError::Other(error.to_string()))?;
        let relative = entry.path().strip_prefix(source).map_err(|_| {
            AppError::Path(format!(
                "Claude sidecar 条目逃出源目录: {}",
                entry.path().to_string_lossy()
            ))
        })?;
        let target = destination.join(relative);
        let metadata = fs::symlink_metadata(entry.path())?;
        if crate::path_safety::metadata_is_link_or_reparse(&metadata) {
            return Err(AppError::Path(format!(
                "Claude sidecar 包含链接或 junction: {}",
                entry.path().to_string_lossy()
            )));
        }
        if metadata.is_dir() {
            fs::create_dir_all(&target)?;
        } else if metadata.is_file() {
            if entry.path().extension().and_then(|value| value.to_str()) == Some("jsonl") {
                rewrite_jsonl(entry.path(), &target, target_cwd, None)?;
            } else {
                copy_regular_file(entry.path(), &target)?;
            }
        }
    }
    Ok(())
}

fn copy_regular_file(source: &Path, destination: &Path) -> AppResult<()> {
    let metadata = fs::symlink_metadata(source)?;
    if !metadata.is_file() || crate::path_safety::metadata_is_link_or_reparse(&metadata) {
        return Err(AppError::Path(format!(
            "Claude 资产不是普通文件: {}",
            source.to_string_lossy()
        )));
    }
    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::copy(source, destination)?;
    File::options().write(true).open(destination)?.sync_all()?;
    Ok(())
}

fn rollback_source_backups(artifacts: &[MoveArtifact]) -> Vec<String> {
    let mut errors = Vec::new();
    for artifact in artifacts.iter().rev() {
        if let Err(error) =
            crate::atomic_file::rename_file_no_replace(&artifact.backup, &artifact.source)
        {
            errors.push(format!(
                "恢复 Claude 源资产失败 {}: {error}",
                artifact.source.to_string_lossy()
            ));
        }
    }
    errors
}

fn rollback_published(published: &[MoveArtifact], all: &[MoveArtifact]) -> Vec<String> {
    let mut errors = Vec::new();
    for artifact in published.iter().rev() {
        if let Err(error) =
            crate::atomic_file::rename_file_no_replace(&artifact.destination, &artifact.stage)
        {
            errors.push(format!(
                "移除 Claude 已发布目标失败 {}: {error}",
                artifact.destination.to_string_lossy()
            ));
        }
    }
    errors.extend(rollback_source_backups(all));
    errors
}

fn with_rollback(error: AppError, rollback_errors: Vec<String>) -> AppError {
    if rollback_errors.is_empty() {
        error
    } else {
        AppError::Other(format!(
            "{error}; Claude 迁移补偿失败: {}",
            rollback_errors.join(" | ")
        ))
    }
}

fn path_exists(path: &Path) -> AppResult<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

fn same_existing_entry(source: &Path, destination: &Path) -> AppResult<bool> {
    if !path_exists(destination)? {
        return Ok(false);
    }
    same_file::is_same_file(source, destination).map_err(Into::into)
}

fn ensure_plain_directory(path: &Path, label: &str) -> AppResult<()> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_dir() || crate::path_safety::metadata_is_link_or_reparse(&metadata) {
        return Err(AppError::Path(format!(
            "{label} 必须是普通目录且不能是链接或 junction: {}",
            path.to_string_lossy()
        )));
    }
    Ok(())
}

fn ensure_plain_directory_path(path: &Path, label: &str) -> AppResult<()> {
    fs::create_dir_all(path)?;
    let mut current = PathBuf::new();
    for component in path.components() {
        current.push(component.as_os_str());
        if current.as_os_str().is_empty() {
            continue;
        }
        let metadata = fs::symlink_metadata(&current)?;
        if !metadata.is_dir() || crate::path_safety::metadata_is_link_or_reparse(&metadata) {
            return Err(AppError::Path(format!(
                "{label} 的父链必须全部是普通目录: {}",
                current.to_string_lossy()
            )));
        }
    }
    Ok(())
}

fn remove_empty_directory(path: &Path) -> AppResult<()> {
    if path.read_dir()?.next().is_none() {
        fs::remove_dir(path)?;
    }
    Ok(())
}

const SESSION_MARKER_MAX_BYTES: u64 = 64 * 1024;

#[cfg(windows)]
fn ensure_windows_session_not_active(claude_dir: &Path, session_id: &str) -> AppResult<()> {
    check_active_session_markers(claude_dir, session_id, windows_is_claude_process_alive)
}

#[cfg(any(windows, test))]
fn check_active_session_markers<F>(
    claude_dir: &Path,
    session_id: &str,
    mut is_live_claude_pid: F,
) -> AppResult<()>
where
    F: FnMut(u32) -> bool,
{
    let sessions_dir = claude_dir.join("sessions");
    let Ok(dir_meta) = fs::symlink_metadata(&sessions_dir) else {
        return Ok(());
    };
    if !dir_meta.is_dir() || crate::path_safety::metadata_is_link_or_reparse(&dir_meta) {
        return Ok(());
    }
    let Ok(entries) = fs::read_dir(&sessions_dir) else {
        return Ok(());
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.is_file()
            || crate::path_safety::metadata_is_link_or_reparse(&meta)
            || meta.len() > SESSION_MARKER_MAX_BYTES
        {
            continue;
        }
        let Ok(content) = fs::read_to_string(&path) else {
            continue;
        };
        let Ok(value) = serde_json::from_str::<Value>(&content) else {
            continue;
        };
        let marker_session_id = value
            .get("sessionId")
            .or_else(|| value.get("session_id"))
            .and_then(Value::as_str)
            .map(str::trim);
        if marker_session_id != Some(session_id) {
            continue;
        }
        let pid = value
            .get("pid")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
            .or_else(|| {
                path.file_stem()
                    .and_then(|stem| stem.to_str())
                    .and_then(|stem| stem.parse::<u32>().ok())
            });
        if let Some(pid) = pid {
            if pid > 0 && is_live_claude_pid(pid) {
                return Err(AppError::Other(format!(
                    "[SESSION_BUSY] 检测到 Claude Code 进程 (PID {pid}) 正在使用该会话，请先关闭对应会话后再迁移"
                )));
            }
        }
    }
    Ok(())
}

#[cfg(any(windows, test))]
fn is_claude_host_exe_name(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "claude.exe" | "claude-code.exe" | "node.exe" | "bun.exe"
    )
}

#[cfg(windows)]
fn windows_is_claude_process_alive(target_pid: u32) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };

    if target_pid == 0 || target_pid == std::process::id() {
        return false;
    }

    struct OwnedHandle(windows_sys::Win32::Foundation::HANDLE);
    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            unsafe {
                CloseHandle(self.0);
            }
        }
    }

    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snapshot == INVALID_HANDLE_VALUE {
        return false;
    }
    let snapshot = OwnedHandle(snapshot);
    let mut entry = PROCESSENTRY32W::default();
    entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
    if unsafe { Process32FirstW(snapshot.0, &mut entry) } == 0 {
        return false;
    }
    loop {
        if entry.th32ProcessID == target_pid {
            let nul = entry
                .szExeFile
                .iter()
                .position(|value| *value == 0)
                .unwrap_or(entry.szExeFile.len());
            let exe = String::from_utf16_lossy(&entry.szExeFile[..nul]);
            return is_claude_host_exe_name(&exe);
        }
        if unsafe { Process32NextW(snapshot.0, &mut entry) } == 0 {
            return false;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    static SEQUENCE: AtomicU64 = AtomicU64::new(0);

    fn temp_directory() -> std::io::Result<PathBuf> {
        // macOS TMPDIR commonly traverses /var -> /private/var. Use a plain
        // physical fixture root so the move's symlink protection stays enabled.
        #[cfg(unix)]
        return std::env::temp_dir().canonicalize();
        #[cfg(not(unix))]
        Ok(std::env::temp_dir())
    }

    #[test]
    fn r04_stage_append_cannot_be_lost_by_move() -> AppResult<()> {
        for sidecar in [false, true] {
            let (claude, old, new) = fixture()?;
            let project = claude_sessions::project_dir_for_cwd(&claude, old.to_str().unwrap());
            let transcript = project.join("session-1.jsonl");
            let changed = if sidecar {
                project.join("session-1/subagents/agent-a.jsonl")
            } else {
                transcript.clone()
            };
            let append_path = changed.clone();
            AFTER_STAGE.with(|hook| *hook.borrow_mut() = Some(Box::new(move || {
                let mut file = fs::OpenOptions::new().append(true).open(append_path).unwrap();
                writeln!(file,"{{\"type\":\"assistant\",\"sessionId\":\"session-1\",\"message\":{{\"role\":\"assistant\",\"content\":\"NEW-B\"}}}}").unwrap();
            })));
            let result = move_session_cwd(
                &claude,
                "session-1",
                Some(transcript.to_str().unwrap()),
                new.to_str().unwrap(),
            );
            assert!(
                result.is_err(),
                "changed source must conflict before publication"
            );
            assert!(fs::read_to_string(&changed)?.contains("NEW-B"));
            assert!(!claude_sessions::project_dir_for_cwd(
                &claude,
                &normalize_target_cwd(new.to_str().unwrap(), false)?
            )
            .join("session-1.jsonl")
            .exists());
            fs::remove_dir_all(claude.parent().unwrap())?;
        }
        Ok(())
    }

    #[test]
    fn r04_open_native_writer_prevents_publication() -> AppResult<()> {
        for asset in [
            "session-1.jsonl",
            "session-1/subagents/agent-a.jsonl",
            "session-1.claudinal.json",
        ] {
            let (claude, old, new) = fixture()?;
            let project = claude_sessions::project_dir_for_cwd(&claude, old.to_str().unwrap());
            let source = project.join("session-1.jsonl");
            let occupied = project.join(asset);
            let before = source_version::capture(&project)?;
            let history_before = fs::read(claude.join("history.jsonl"))?;
            let handle = fs::OpenOptions::new().append(true).open(&occupied)?;
            let result = move_session_cwd(
                &claude,
                "session-1",
                Some(source.to_str().unwrap()),
                new.to_str().unwrap(),
            );
            assert!(result.unwrap_err().to_string().contains("SESSION_BUSY"));
            assert_eq!(source_version::capture(&project)?, before);
            assert_eq!(fs::read(claude.join("history.jsonl"))?, history_before);
            drop(handle);
            // Releasing the writer must restore the normal move path, including sidecars.
            let reader = File::open(&source)?;
            let report = move_session_cwd(
                &claude,
                "session-1",
                Some(source.to_str().unwrap()),
                new.to_str().unwrap(),
            )?;
            assert!(report.rollout_rewritten);
            assert!(report.recovery_manifest.is_some());
            assert!(!source.exists());
            drop(reader);
            fs::remove_dir_all(claude.parent().unwrap())?;
        }
        Ok(())
    }

    #[test]
    fn r04_new_sidecar_member_is_not_silently_omitted() -> AppResult<()> {
        let (claude, old, new) = fixture()?;
        let project = claude_sessions::project_dir_for_cwd(&claude, old.to_str().unwrap());
        let source = project.join("session-1.jsonl");
        let extra = project.join("session-1/subagents/new.txt");
        let path = extra.clone();
        AFTER_STAGE.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || fs::write(path, "NEW-B").unwrap()))
        });
        assert!(move_session_cwd(
            &claude,
            "session-1",
            Some(source.to_str().unwrap()),
            new.to_str().unwrap()
        )
        .is_err());
        assert_eq!(fs::read_to_string(extra)?, "NEW-B");
        fs::remove_dir_all(claude.parent().unwrap())?;
        Ok(())
    }

    #[test]
    fn leftover_stage_from_an_earlier_process_does_not_block_a_move() -> AppResult<()> {
        let (claude, old, new) = fixture()?;
        let source = claude_sessions::project_dir_for_cwd(&claude, old.to_str().unwrap())
            .join("session-1.jsonl");
        // Recovery material is retained, and PIDs and sequences repeat across runs.
        let next = MOVE_SEQUENCE.load(Ordering::Relaxed);
        for sequence in next..next + 256 {
            fs::create_dir_all(claude.join(".cc-sessions-moves").join(format!(
                ".ccsm-move-stage-{}-{sequence}",
                std::process::id()
            )))?;
        }
        move_session_cwd(
            &claude,
            "session-1",
            Some(source.to_str().unwrap()),
            new.to_str().unwrap(),
        )?;
        fs::remove_dir_all(claude.parent().unwrap())?;
        Ok(())
    }

    #[test]
    fn old_recovery_material_and_late_writes_survive_the_next_move() -> AppResult<()> {
        let (claude, old, new) = fixture()?;
        let source = claude_sessions::project_dir_for_cwd(&claude, old.to_str().unwrap())
            .join("session-1.jsonl");
        let moves = claude.join(".cc-sessions-moves");
        let old_time =
            std::time::SystemTime::now() - std::time::Duration::from_secs(14 * 24 * 60 * 60);
        for (name, status, aged) in [
            ("expired", Some("committed"), true),
            ("recent", Some("committed"), false),
            ("failed", None, true),
            ("unknown", Some("prepared"), true),
        ] {
            let dir = moves.join(name);
            fs::create_dir_all(&dir)?;
            fs::write(dir.join("source-transcript"), "copy")?;
            if let Some(status) = status {
                let path = dir.join("status.json");
                fs::write(&path, serde_json::json!({ "status": status }).to_string())?;
                if aged {
                    File::options()
                        .write(true)
                        .open(&path)?
                        .set_modified(old_time)?;
                }
            }
        }
        fs::write(
            moves.join("expired/source-transcript"),
            "late native append",
        )?;
        move_session_cwd(
            &claude,
            "session-1",
            Some(source.to_str().unwrap()),
            new.to_str().unwrap(),
        )?;
        for kept in ["expired", "recent", "failed", "unknown"] {
            assert!(
                moves.join(kept).join("source-transcript").exists(),
                "{kept}"
            );
        }
        assert_eq!(
            fs::read_to_string(moves.join("expired/source-transcript"))?,
            "late native append"
        );
        fs::remove_dir_all(claude.parent().unwrap())?;
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn r04_in_place_case_change_keeps_companion_identity() -> AppResult<()> {
        let (claude, old, _) = fixture()?;
        let source = claude_sessions::project_dir_for_cwd(&claude, old.to_str().unwrap())
            .join("session-1.jsonl");
        let target = old.to_str().unwrap().to_ascii_uppercase();
        let report = move_session_cwd_with_options(
            &claude,
            "session-1",
            Some(source.to_str().unwrap()),
            &target,
            true,
        )?;
        assert_eq!(report.artifacts_moved, 0);
        assert_eq!(report.new_cwd, target);
        assert_eq!(claude_sessions::companion_files_for(&source)?.len(), 1);
        fs::remove_dir_all(claude.parent().unwrap())?;
        Ok(())
    }

    pub(super) fn fixture() -> AppResult<(PathBuf, PathBuf, PathBuf)> {
        let root = temp_directory()?.join(format!(
            "cc-sessions-claude-move-{}-{}",
            std::process::id(),
            SEQUENCE.fetch_add(1, Ordering::Relaxed)
        ));
        let claude = root.join(".claude");
        let old_cwd = root.join("old project");
        let new_cwd = root.join("new project");
        fs::create_dir_all(&old_cwd)?;
        fs::create_dir_all(&new_cwd)?;
        let project =
            claude_sessions::project_dir_for_cwd(&claude, old_cwd.to_string_lossy().as_ref());
        fs::create_dir_all(project.join("session-1/subagents"))?;
        let transcript = project.join("session-1.jsonl");
        fs::write(
            &transcript,
            format!(
                "{}\n{}\n",
                serde_json::json!({"type":"user","sessionId":"session-1","cwd":old_cwd,"message":{"role":"user","content":"hello"}}),
                serde_json::json!({"type":"assistant","sessionId":"session-1","cwd":old_cwd,"message":{"role":"assistant","content":[{"type":"text","text":"world"}]}}),
            ),
        )?;
        fs::write(
            project.join("session-1/subagents/agent-a.jsonl"),
            format!(
                "{}\n",
                serde_json::json!({"type":"assistant","sessionId":"session-1","cwd":old_cwd,"message":{"role":"assistant","content":[]}})
            ),
        )?;
        fs::write(
            project.join("session-1.claudinal.json"),
            serde_json::json!({"result":{"session_id":"session-1"}}).to_string(),
        )?;
        fs::write(
            claude.join("history.jsonl"),
            format!(
                "{}\n",
                serde_json::json!({"sessionId":"session-1","project":old_cwd,"display":"hello"})
            ),
        )?;
        Ok((claude, old_cwd, new_cwd))
    }

    #[test]
    fn project_encoding_matches_claude_rules() {
        assert_eq!(
            claude_sessions::encode_project_dir(
                r"F:\project\sessions-management\codex-session-manager"
            ),
            "F--project-sessions-management-codex-session-manager"
        );
    }

    #[test]
    fn move_rewrites_in_place_when_only_the_recorded_cwd_needs_normalizing() -> AppResult<()> {
        let root = temp_directory()?.join(format!(
            "cc-sessions-claude-normalize-in-place-{}-{}",
            std::process::id(),
            SEQUENCE.fetch_add(1, Ordering::Relaxed)
        ));
        let claude = root.join(".claude");
        let target = root.join("same project");
        fs::create_dir_all(&target)?;
        let normalized_target = normalize_target_cwd(target.to_string_lossy().as_ref(), false)?;
        let stale_cwd = format!("{normalized_target}{}", std::path::MAIN_SEPARATOR);
        let project = claude_sessions::project_dir_for_cwd(&claude, &normalized_target);
        fs::create_dir_all(project.join("session-in-place/subagents"))?;
        let transcript = project.join("session-in-place.jsonl");
        fs::write(
            &transcript,
            format!(
                "{}\n",
                serde_json::json!({
                    "type":"user",
                    "sessionId":"session-in-place",
                    "cwd":stale_cwd,
                    "message":{"role":"user","content":"hello"}
                })
            ),
        )?;
        let sidecar = project.join("session-in-place/subagents/agent-a.jsonl");
        fs::write(
            &sidecar,
            format!(
                "{}\n",
                serde_json::json!({
                    "type":"assistant",
                    "sessionId":"session-in-place",
                    "cwd":stale_cwd,
                    "message":{"role":"assistant","content":[]}
                })
            ),
        )?;
        let companion = project.join("session-in-place.claudinal.json");
        fs::write(
            &companion,
            serde_json::json!({"result":{"session_id":"session-in-place"}}).to_string(),
        )?;
        fs::write(
            claude.join("history.jsonl"),
            format!(
                "{}\n",
                serde_json::json!({
                    "sessionId":"session-in-place",
                    "project":stale_cwd,
                    "display":"hello"
                })
            ),
        )?;

        let report = move_session_cwd(
            &claude,
            "session-in-place",
            Some(transcript.to_string_lossy().as_ref()),
            target.to_string_lossy().as_ref(),
        )?;

        assert!(report.rollout_rewritten);
        assert_eq!(report.artifacts_moved, 0);
        assert_eq!(report.history_rows_updated, 1);
        assert_eq!(report.new_cwd, normalized_target);
        assert!(transcript.is_file());
        let line = fs::read_to_string(&transcript)?
            .lines()
            .next()
            .unwrap_or_default()
            .to_string();
        let value: Value = serde_json::from_str(&line)?;
        assert_eq!(value["cwd"], report.new_cwd);
        let sidecar_line = fs::read_to_string(&sidecar)?
            .lines()
            .next()
            .unwrap_or_default()
            .to_string();
        let sidecar_value: Value = serde_json::from_str(&sidecar_line)?;
        assert_eq!(sidecar_value["cwd"], report.new_cwd);
        assert!(companion.is_file());

        fs::remove_dir_all(root).ok();
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn exact_mode_preserves_drive_letter_case_while_default_mode_normalizes_it() -> AppResult<()> {
        let root = std::env::temp_dir().join(format!(
            "cc-sessions-claude-exact-case-{}-{}",
            std::process::id(),
            SEQUENCE.fetch_add(1, Ordering::Relaxed)
        ));
        let target = root.join("exact project");
        fs::create_dir_all(&target)?;
        let normalized = normalize_target_cwd(target.to_string_lossy().as_ref(), false)?;
        let mut exact = normalized.clone();
        let drive = exact[..1].to_string();
        let replacement = if drive == drive.to_ascii_lowercase() {
            drive.to_ascii_uppercase()
        } else {
            drive.to_ascii_lowercase()
        };
        exact.replace_range(..1, &replacement);

        assert_ne!(exact, normalized);
        assert_eq!(normalize_target_cwd(&exact, false)?, normalized);
        assert_eq!(normalize_target_cwd(&exact, true)?, exact);

        let claude = root.join(".claude");
        let project = claude_sessions::project_dir_for_cwd(&claude, &normalized);
        fs::create_dir_all(&project)?;
        let transcript = project.join("session-exact.jsonl");
        fs::write(
            &transcript,
            format!(
                "{}\n",
                serde_json::json!({
                    "type":"user",
                    "sessionId":"session-exact",
                    "cwd":normalized,
                    "message":{"role":"user","content":"hello"}
                })
            ),
        )?;

        let report = move_session_cwd_with_options(
            &claude,
            "session-exact",
            Some(transcript.to_string_lossy().as_ref()),
            &exact,
            true,
        )?;
        assert!(report.rollout_rewritten);
        assert_eq!(report.artifacts_moved, 0);
        assert_eq!(report.new_cwd, exact);
        let line = fs::read_to_string(&transcript)?
            .lines()
            .next()
            .unwrap_or_default()
            .to_string();
        let value: Value = serde_json::from_str(&line)?;
        assert_eq!(value["cwd"], report.new_cwd);

        fs::remove_dir_all(root).ok();
        Ok(())
    }

    #[test]
    fn move_rewrites_transcript_sidecar_and_history_and_moves_companion() -> AppResult<()> {
        let (claude, old_cwd, new_cwd) = fixture()?;
        let source =
            claude_sessions::project_dir_for_cwd(&claude, old_cwd.to_string_lossy().as_ref())
                .join("session-1.jsonl");
        let report = move_session_cwd(
            &claude,
            "session-1",
            Some(source.to_string_lossy().as_ref()),
            new_cwd.to_string_lossy().as_ref(),
        )?;
        assert_eq!(report.artifacts_moved, 3);
        assert_eq!(report.history_rows_updated, 1);
        let normalized_new_cwd = report.new_cwd.clone();
        let destination = claude_sessions::project_dir_for_cwd(&claude, &normalized_new_cwd);
        assert!(destination.join("session-1.jsonl").is_file());
        assert!(destination.join("session-1.claudinal.json").is_file());
        assert!(destination
            .join("session-1/subagents/agent-a.jsonl")
            .is_file());
        assert!(!source.exists());
        let transcript_line = fs::read_to_string(destination.join("session-1.jsonl"))?
            .lines()
            .next()
            .map(str::to_string)
            .unwrap_or_default();
        let transcript: Value = serde_json::from_str(&transcript_line)?;
        assert_eq!(
            transcript.get("cwd").and_then(Value::as_str),
            Some(normalized_new_cwd.as_str())
        );
        let sidecar_line =
            fs::read_to_string(destination.join("session-1/subagents/agent-a.jsonl"))?
                .lines()
                .next()
                .map(str::to_string)
                .unwrap_or_default();
        let sidecar: Value = serde_json::from_str(&sidecar_line)?;
        assert_eq!(
            sidecar.get("cwd").and_then(Value::as_str),
            Some(normalized_new_cwd.as_str())
        );
        let history_line = fs::read_to_string(claude.join("history.jsonl"))?
            .lines()
            .next()
            .map(str::to_string)
            .unwrap_or_default();
        let history: Value = serde_json::from_str(&history_line)?;
        assert_eq!(
            history.get("project").and_then(Value::as_str),
            Some(normalized_new_cwd.as_str())
        );
        fs::remove_dir_all(claude.parent().unwrap_or(&claude)).ok();
        Ok(())
    }

    #[test]
    fn rename_appends_native_custom_title() -> AppResult<()> {
        let (claude, old_cwd, _) = fixture()?;
        let source =
            claude_sessions::project_dir_for_cwd(&claude, old_cwd.to_string_lossy().as_ref())
                .join("session-1.jsonl");
        assert_eq!(
            rename_session(
                &claude,
                "session-1",
                Some(source.to_string_lossy().as_ref()),
                "Renamed"
            )?,
            1
        );
        let tail = fs::read_to_string(&source)?;
        assert!(tail.contains("\"type\":\"custom-title\""));
        assert!(tail.contains("\"customTitle\":\"Renamed\""));
        fs::remove_dir_all(claude.parent().unwrap_or(&claude)).ok();
        Ok(())
    }

    #[test]
    fn active_session_markers_block_only_confirmed_live_matching_session() -> AppResult<()> {
        let (claude, _, _) = fixture()?;
        let sessions_dir = claude.join("sessions");
        fs::create_dir_all(&sessions_dir)?;
        fs::write(
            sessions_dir.join("12345.json"),
            serde_json::json!({
                "pid": 12345,
                "sessionId": "session-1",
                "version": "2.1.339"
            })
            .to_string(),
        )?;
        fs::write(
            sessions_dir.join("67890.json"),
            serde_json::json!({
                "pid": 67890,
                "sessionId": "other-session"
            })
            .to_string(),
        )?;

        // 目标会话对应的 PID 存活 -> 拦截并带 SESSION_BUSY
        let blocked = check_active_session_markers(&claude, "session-1", |pid| pid == 12345)
            .expect_err("live matching Claude process must block move");
        assert!(blocked.to_string().contains("SESSION_BUSY"));

        // 过期残余 marker（PID 已死）-> 不误拦
        check_active_session_markers(&claude, "session-1", |_| false)?;

        // 仅其他会话的 PID 存活 -> 不误拦
        check_active_session_markers(&claude, "session-1", |pid| pid == 67890)?;

        assert!(is_claude_host_exe_name("claude.exe"));
        assert!(is_claude_host_exe_name("Claude.EXE"));
        assert!(is_claude_host_exe_name("node.exe"));
        assert!(is_claude_host_exe_name("bun.exe"));
        assert!(!is_claude_host_exe_name("notepad.exe"));
        assert!(!is_claude_host_exe_name("cc-sessions.exe"));

        fs::remove_dir_all(claude.parent().unwrap_or(&claude)).ok();
        Ok(())
    }
}
