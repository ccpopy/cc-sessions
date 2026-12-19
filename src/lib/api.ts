import { invoke } from "@tauri-apps/api/core";
import { copyText } from "@/lib/clipboard";
import { isTauriRuntime, isWebRuntime, webuiApiToken } from "@/lib/runtime";
import { compareVersions, normalizeVersion } from "@/lib/version";
import { cleanSessionBusyErrors, sessionBusyMessages } from "@/lib/session-activity";

async function invokeCommand<T>(command: string, args?: Record<string, unknown>): Promise<T> {
  try {
    const result = await invokeCommandRaw<T>(command, args);
    // The invoking view owns feedback, including busy-session errors. Do not open a
    // second global dialog over its toast or inline error.
    return cleanSessionBusyErrors(result);
  } catch (error) {
    if (sessionBusyMessages(error).length) {
      throw new Error(cleanSessionBusyErrors(error instanceof Error ? error.message : String(error), true));
    }
    throw error;
  }
}

async function invokeCommandRaw<T>(command: string, args?: Record<string, unknown>): Promise<T> {
  if (isTauriRuntime()) {
    return invoke<T>(command, args);
  }
  const apiToken = webuiApiToken();
  if (!apiToken) {
    throw new Error("Web UI API token 未初始化，请刷新页面。");
  }

  const response = await fetch(`/api/invoke/${encodeURIComponent(command)}`, {
    method: "POST",
    headers: {
      "Content-Type": "application/json",
      "X-CC-Sessions-Webui-Token": apiToken,
    },
    body: JSON.stringify(args ?? {}),
  });
  const text = await response.text();
  const data = text ? JSON.parse(text) : null;
  if (!response.ok) {
    throw new Error(String(data?.error ?? response.statusText));
  }
  return data as T;
}

export type CoreSessionProvider = "codex" | "claude";
export type SessionProvider = CoreSessionProvider | "opencode" | "cursor" | "antigravity";
export type StatsProvider = "all" | SessionProvider;

export type UpdateNetworkSettings = {
  proxy_url: string;
  download_mirror: string;
};

export type Settings = {
  codex_dir: string;
  codex_sqlite_dir: string;
  claude_dir: string;
  opencode_dir: string;
  cursor_dir: string;
  antigravity_dir: string;
  antigravity_app_dir: string;
  backup_dir: string;
  open_command: string;
  refresh_interval_ms: number;
  preview_only_messages: boolean;
  /** true = 过程消息默认全部收起；false = 默认全部展开。 */
  preview_collapse_process: boolean;
  update_network: UpdateNetworkSettings;
};

export type DirValidation = {
  valid: boolean;
  has_state_db: boolean;
  has_sessions: boolean;
  threads_count: number;
};

export type CodexSqliteCandidate = {
  dir: string;
  db_path: string;
  modified_at: number;
  threads_count: number | null;
  active: boolean;
};

export type CodexSqliteStatus = {
  active_dir: string | null;
  source: string;
  ambiguous: boolean;
  dual_detected: boolean;
  candidates: CodexSqliteCandidate[];
};

export type CursorResidueSample = {
  id: string;
  title: string;
  cwd: string;
  bubbles: number;
};

export type CursorResidueGroup = {
  kind: "empty_sessions" | "orphan_records" | "missing_project" | string;
  label: string;
  description: string;
  sessions: number;
  rows: number;
  bytes: number;
  /** 为 true 表示删除会丢失真实对话，界面上必须额外确认。 */
  destructive: boolean;
  samples: CursorResidueSample[];
};

export type CursorResidueReport = {
  database_path: string;
  database_bytes: number;
  header_rows: number;
  visible_sessions: number;
  groups: CursorResidueGroup[];
};

export type CursorPruneReport = {
  database_path: string;
  dry_run: boolean;
  removed_header_rows: number;
  removed_kv_rows: number;
  freed_bytes: number;
  kinds: string[];
  /** 内容块可达性扫描读不出来的行数；不为 0 时那一类被整体跳过。 */
  blob_scan_errors: number;
};

export type CursorCompactReport = {
  bytes_before: number;
  bytes_after: number;
  bytes_reclaimed: number;
};

export type AppUpdateInfo = {
  current_version: string;
  latest_version: string;
  html_url: string;
  available: boolean;
  can_auto_install: boolean;
  install_mode: "portable" | "nsis" | "msi" | "webui" | "unsupported" | string;
  install_dir: string | null;
  asset_name: string | null;
  message: string | null;
  release_notes?: string | null;
  published_at?: string | null;
};

export type UpdateCheckResult =
  | {
      state: "idle";
    }
  | {
      state: "checking";
    }
  | (AppUpdateInfo & {
      state: "current" | "available" | "installing";
    })
  | {
      state: "error";
      message: string;
    };

export type SessionConversionOrigin = {
  source_provider: SessionProvider;
  source_id: string;
  conversion_mode: SessionConversionMode | null;
  converted_at: string;
};

export type SessionSummary = {
  provider: SessionProvider;
  id: string;
  rollout_path: string;
  cwd: string;
  cwd_display: string;
  title: string;
  first_user_message: string;
  model: string | null;
  reasoning_effort: string | null;
  source: string | null;
  agent_nickname: string | null;
  agent_role: string | null;
  conversion_origin: SessionConversionOrigin | null;
  tokens_used: number;
  created_at: number;
  updated_at: number;
  activity_at_ms?: number | null;
  archived: boolean;
  git_branch: string | null;
  rollout_bytes: number;
  logs_count: number;
  has_backup: boolean;
  resume_command: string;
};

export type ContentSearchMatch = {
  event_key: string | null;
  raw_event: boolean;
  event_index: number;
  event_offset: number;
  timestamp: string;
  role: string;
  snippet: string;
};

export type ContentSearchResult = {
  session: SessionSummary;
  matches: ContentSearchMatch[];
};

export type ContentSearchStatus = {
  job_id: number;
  state: "running" | "completed" | "cancelled" | "failed";
  query: string;
  scanned_files: number;
  total_files: number;
  skipped_files: number;
  unreadable_files: number;
  scanned_bytes: number;
  total_bytes: number;
  results: ContentSearchResult[];
  truncated: boolean;
  error: string | null;
};

export type ProjectGroup = {
  cwd: string;
  cwd_display: string;
  sessions: SessionSummary[];
  latest_updated_at: number;
  latest_activity_at_ms?: number;
  total_tokens: number;
};

export type PreviewEvent = {
  index: number;
  timestamp: string;
  role: "user" | "assistant" | "tool_call" | "tool_result" | "reasoning" | "meta" | "other" | string;
  kind: string;
  text_summary: string;
  raw: unknown;
};

export type TimelineMessageBrief = {
  /** Agent 回复所在的会话文件行号；仅用于该轮悬浮摘要，不作为独立时间线刻度。 */
  index: number;
  /** Agent 回复在预览分页计数中的事件序号。 */
  offset: number;
  timestamp: string;
  text: string;
};

export type UserPromptBrief = TimelineMessageBrief & {
  /** 同一轮最终 Agent 回复，只展示在左侧刻度的悬浮摘要中。 */
  response: TimelineMessageBrief | null;
};

export type UserPromptList = {
  prompts: UserPromptBrief[];
  total_events: number;
};

export type SessionMetaBrief = {
  id: string | null;
  timestamp: string | null;
  cwd: string | null;
  originator: string | null;
  cli_version: string | null;
  source: string | null;
  model_provider: string | null;
};

export type ClaudeMemoryProject = {
  project_key: string;
  project_path: string;
  memory_dir: string;
  file_count: number;
  total_bytes: number;
  updated_at: number;
  has_index: boolean;
};

export type ClaudeMemoryFile = {
  project_key: string;
  file_name: string;
  path: string;
  title: string;
  preview: string;
  bytes: number;
  updated_at: number;
  is_index: boolean;
  sha256: string;
};

export type ClaudeMemoryDocument = {
  file: ClaudeMemoryFile;
  content: string;
};

export type DeleteResult = {
  id: string;
  rollout_path: string | null;
  threads_rows_deleted: number;
  logs_rows_deleted: number;
  history_rows_deleted: number;
  rollout_deleted: boolean;
  rollout_missing: boolean;
  sidecar_deleted: boolean;
  tasks_deleted: boolean;
  file_history_deleted: boolean;
  shared_data_preserved: boolean;
  desktop_restart_required: boolean;
  ok: boolean;
  error: string | null;
};

export type DeleteTarget = {
  id: string;
  rollout_path?: string;
};

export type PaginatedItemTarget = { thread_id: string; turn_id: string; item_id: string };
export type OpenCodePartTarget = { session_id: string; message_id: string; part_id: string };
export type SessionEventTarget = PaginatedItemTarget | OpenCodePartTarget;
export type TextBlockEdit = { content_index: number; text: string };
export type DeletePlanMessage = { target: PaginatedItemTarget | null; line_no: number; role: string; summary: string; reason: string };
export type DeleteTurnSelection = { turn_id: string; messages: DeletePlanMessage[] };

export type DeletePlanLine = {
  line_no: number;
  role: string;
  kind: string;
  summary: string;
  reason: "selected" | "tool_pair" | "mirror" | "reasoning_attached" | string;
};

export type DeletePlan = {
  rollout_path: string;
  revision: string | null;
  lines: DeletePlanLine[];
  blocked: string[];
  messages: DeletePlanMessage[];
  required_turns: DeleteTurnSelection[];
};

export type EditApplyReport = {
  op_id: string;
  status: "committed_unverified" | "needs_recovery";
  warning: string | null;
  kind: string;
  snapshot_created: string | null;
  changed_lines: number;
  deleted_lines: number;
  restored_lines: number;
};

export type EditHistoryEntry = {
  op_id: string;
  status: string;
  ts: string;
  kind: string;
  description: string;
  changes: number;
};

export type EditSnapshotInfo = {
  name: string;
  created_at: string;
  bytes: number;
};

export type ContentMappingDetail = {
  thread_id: string;
  turn_id: string;
  item_id: string;
  context_ordinal: number | null;
  cli_version: string;
  item_type: string;
  source: string;
  mapping_basis: string;
  status: "matched" | "unsupported" | "inconsistent";
  reason_code: string | null;
  reason: string | null;
  operations: Record<"edit_text" | "delete_message" | "delete_turn", { supported: boolean; reason_code: string | null; reason: string | null }>;
  canonical_block_types: string[];
  context_block_types: string[];
  source_kinds: string[];
  canonical_text_blocks: number;
  context_text_blocks: number;
  context_body_text_blocks: number | null;
  block_pairs: { canonical_index: number; context_index: number }[];
  wrappers: { context_index: number; kind: string }[];
  first_difference: { canonical_index: number | null; context_index: number | null; utf8_byte_offset: number | null } | null;
};

export type EditCapability = {
  revision: string;
  file_sha256: string;
  thread_id: string | null;
  format: string;
  blocked_reasons: string[];
  diagnostics: string[];
  content_mappings: ContentMappingDetail[];
  projection?: {
    state: "ready" | "updating" | "failed" | "identity_pending" | "inconsistent";
    reason_code: string;
    message: string;
    thread_id: string;
    rollout_id: string;
    rollout_path: string;
    next_rollout_byte_offset: number | null;
    next_rollout_ordinal: number | null;
    file_bytes: number;
    item: { turn_id: string; item_id: string; item_type: string; ordinal: number; start_byte: number; end_byte: number; covered: boolean } | null;
  } | null;
};

export type PreviewPage = { events: PreviewEvent[]; capability: EditCapability | null };

export type EditHistory = {
  restore_available: boolean;
  revision: string | null;
  pending_operation: { op_id: string; status: string; description: string; can_reconcile: boolean } | null;
  entries: EditHistoryEntry[];
  snapshots: EditSnapshotInfo[];
  undo_available: boolean;
  undo_blocked_reason: string | null;
};

export type MoveSessionCwdReport = {
  recovery_manifest: string | null;
  desktop_restart_required?: boolean;
  old_cwd: string;
  new_cwd: string;
  threads_updated: number;
  rollout_rewritten: boolean;
  desktop_project_synced: boolean;
  artifacts_moved: number;
  history_rows_updated: number;
  target_project_id?: string | null;
  requires_project_open: boolean;
};

export type BackupSummary = {
  path: string;
  name: string;
  provider: SessionProvider | null;
  created_at: string;
  sessions_count: number;
  total_bytes: number;
  note: string | null;
};

export type ManifestSession = {
  provider: SessionProvider | null;
  id: string;
  rollout_relpath: string;
  history_base_rollouts?: Array<{
    relpath: string;
    bytes: number;
    sha256: string;
  }>;
  source_relpath: string | null;
  sidecar_relpath: string | null;
  sidecar_files?: Array<{
    relpath: string;
    bytes: number;
    sha256: string;
  }>;
  companions_relpath?: string | null;
  companion_files?: Array<{
    relpath: string;
    bytes: number;
    sha256: string;
  }>;
  tasks_relpath?: string | null;
  task_files?: Array<{
    relpath: string;
    bytes: number;
    sha256: string;
  }>;
  title: string;
  cwd: string;
  created_at: number;
  updated_at: number;
  tokens_used: number;
  model: string | null;
  bytes_rollout: number;
  logs_count: number;
  history_rows: number;
  sha256_rollout: string;
};

export type Manifest = {
  version: number;
  provider: SessionProvider | null;
  created_at: string;
  app_version: string;
  codex_dir: string;
  claude_dir: string | null;
  opencode_dir?: string | null;
  note: string | null;
  artifacts?: Array<{
    relpath: string;
    bytes: number;
    sha256: string;
  }>;
  sessions: ManifestSession[];
};

export type BackupDetail = { summary: BackupSummary; manifest: Manifest };

export type RestoreResult = {
  desktop_restart_required?: boolean;
  id: string;
  ok: boolean;
  threads_inserted: boolean;
  logs_inserted: number;
  history_appended: number;
  rollout_copied: boolean;
  conflict: boolean;
  error: string | null;
};

export type VerifyItem = {
  id: string;
  ok: boolean;
  expected_sha: string;
  actual_sha: string | null;
  missing: boolean;
};

export type VerifyReport = { items: VerifyItem[]; all_ok: boolean };

export type Kpi = {
  sessions_total: number;
  tokens_total: number;
  active_projects: number;
  avg_tokens_per_session: number;
};

export type TimeseriesPoint = { bucket_start: number; sessions: number; tokens: number };
export type ProjectStat = {
  provider: SessionProvider | null;
  cwd: string;
  cwd_display: string;
  sessions: number;
  tokens: number;
};
export type ModelStat = {
  provider: SessionProvider | null;
  model: string;
  reasoning_effort: string | null;
  sessions: number;
  tokens: number;
};

export type StatsSnapshot = {
  kpi: Kpi;
  timeseries: TimeseriesPoint[];
  by_project: ProjectStat[];
  by_model: ModelStat[];
  heatmap: number[][];
};

// ========================= 修复 / 诊断 =========================

export type ProviderInfo = {
  current: string | null;
  is_explicit: boolean;
  config_path: string;
  exists: boolean;
};

export type ProjectConfigIssue = {
  project_cwd: string;
  config_path: string;
  session_count: number;
  session_ids: string[];
  current_min_wait_timeout_ms: number | null;
  current_default_wait_timeout_ms: number | null;
  current_max_wait_timeout_ms: number | null;
  suggested_default_wait_timeout_ms: number | null;
  repairable: boolean;
  message: string;
};

export type ProjectConfigReport = {
  scanned_projects: number;
  config_files: number;
  issue_count: number;
  repairable_count: number;
  issues: ProjectConfigIssue[];
};

export type ProjectConfigRepairItem = {
  project_cwd: string;
  config_path: string;
  changed: boolean;
  dry_run: boolean;
  old_default_wait_timeout_ms: number | null;
  new_default_wait_timeout_ms: number;
};

export type ProjectConfigRepairReport = {
  scanned_projects: number;
  config_files: number;
  issue_count: number;
  repaired_count: number;
  dry_run: boolean;
  items: ProjectConfigRepairItem[];
  errors: string[];
};

export type OrphanPruneReport = {
  index_removed: number;
  threads_removed: number;
  subagents_removed: number;
  family_branches_removed: number;
  families_removed: number;
  families_recovered: number;
  families_normalized: number;
  families_skipped: string[];
  desktop_restart_required: boolean;
  dry_run: boolean;
};

export type ArchiveOriginBackfillReport = {
  scanned: number;
  skipped_existing: number;
  fork_marked: number;
  provider_sync_marked: number;
  unknown_marked: number;
  dry_run: boolean;
};

export type SetArchiveOriginReport = {
  session_id: string;
  origin: ArchiveOrigin;
  family_synced: boolean;
};

export type HistoryOrphanReport = {
  provider: SessionProvider;
  history_path: string;
  session_count: number;
  history_rows: number;
  linked_rows: number;
  orphan_rows: number;
  untracked_rows: number;
  orphan_session_ids: string[];
};

export type HistoryPruneReport = {
  provider: SessionProvider;
  history_path: string;
  removed_rows: number;
  dry_run: boolean;
  orphan_session_ids: string[];
};

export type GuiVisibilityIssue = {
  session_id: string;
  path: string;
  project_dir: string;
  cwd: string;
  proposed_title: string;
  updated_at: number;
  file_size: number;
};

export type GuiVisibilityReport = {
  provider: SessionProvider;
  projects_root: string;
  scanned_sessions: number;
  visible_sessions: number;
  sidechain_sessions: number;
  empty_sessions: number;
  unfixable_sessions: number;
  issues: GuiVisibilityIssue[];
};

export type GuiVisibilityFixReport = {
  provider: SessionProvider;
  fixed: number;
  skipped: number;
  dry_run: boolean;
  fixed_session_ids: string[];
  errors: string[];
};

export type DiagnosticReport = {
  rollout_count: number;
  archived_rollout_count: number;
  index_count: number;
  threads_count: number;
  threads_active_count: number;
  threads_archived_count: number;
  rollout_ids: string[];
  index_ids: string[];
  threads_ids: string[];
  missing_in_index: string[];
  missing_in_threads: string[];
  orphan_in_index: string[];
  orphan_in_threads: string[];
  orphan_subagent_count: number;
  orphan_subagent_ids: string[];
  current_provider: string | null;
  provider_mismatched_families: number;
};

export type IndexRepairReport = {
  scanned: number;
  written: number;
  salvaged: number;
  dry_run: boolean;
  errors: string[];
};

export type ThreadsRebuildReport = {
  scanned: number;
  upserted: number;
  skipped: number;
  dry_run: boolean;
  errors: string[];
};

export type CloneReport = {
  backup_path?: string | null;
  source_id: string;
  new_id: string | null;
  new_rollout_path: string | null;
  new_provider: string;
  desktop_restart_required: boolean;
  ok: boolean;
  skipped_reason: string | null;
  error: string | null;
};

export type ProviderSyncStatus = {
  job_id: number;
  state: "running" | "completed" | "failed";
  current_provider: string | null;
  completed: number;
  total: number;
  succeeded: number;
  failed: number;
  current_session_id: string | null;
  reports: CloneReport[];
  error: string | null;
};

export type ConvertReport = {
  source_id: string;
  source_provider: SessionProvider;
  target_provider: SessionProvider;
  conversion_mode: SessionConversionMode | null;
  new_id: string;
  new_path: string;
  resume_command: string;
  imported_messages: number;
  dropped_reasoning: number;
  tool_notes: number;
  warnings: string[];
};

export type SessionConversionMode = "simple" | "native";

export type SyncBranchReport = {
  active_id: string;
  source_id: string;
  appended_lines: number;
  total_lines: number;
};

export type BranchSyncReport = {
  source_id: string;
  target_id: string;
  appended_lines: number;
  total_lines: number;
};

export type BranchSyncRelation =
  | "current"
  | "same"
  | "branch_ahead"
  | "active_ahead"
  | "diverged"
  | "missing"
  | "unavailable";

export type BranchSyncState = {
  branch_id: string;
  provider: string | null;
  rollout_relpath: string | null;
  relation: BranchSyncRelation;
  active_lines: number | null;
  branch_lines: number | null;
  appendable_lines_to_active: number;
  appendable_lines_to_branch: number;
  error: string | null;
};

export type ForkSessionReport = {
  desktop_restart_required?: boolean;
  source_id: string;
  new_id: string;
  new_rollout_path: string;
  event_index: number;
  included_lines: number;
  cut_role: string;
  cut_kind: string;
  cut_summary: string;
};

export type DuplicateSessionReport = {
  source_id: string;
  new_id: string;
  new_rollout_path: string;
  total_lines: number;
  desktop_restart_required?: boolean;
};

export type SwitchStrategy = "continuous" | "scatter" | "follow";

export type OpenCodeForkPoint = {
  event_index: number;
  message_id: string;
  part_id: string;
};

export type OpenCodeCopyReport = {
  source_id: string;
  new_id: string;
  new_rollout_path: string;
  message_count: number;
  part_count: number;
};

// ========================= 家族树 =========================

export type BranchStatus = "active" | "archived" | "deleted";
export type ArchiveOrigin =
  | "manual"
  | "official"
  | "fork"
  | "provider_sync"
  | "restore"
  | "import"
  | "unknown";

export type ArchiveLedgerEntry = {
  session_id: string;
  origin: ArchiveOrigin;
  archived_at: number | null;
  source_path: string | null;
  sha256: string | null;
};

export type FamilyBranch = {
  id: string;
  provider: string;
  created_at: string;
  status: BranchStatus;
  rollout_relpath: string;
  sha256: string | null;
  line_count: number | null;
  note: string | null;
  archive_origin?: ArchiveOrigin | null;
};

export type Family = {
  family_id: string;
  root_id: string;
  title: string;
  chain: FamilyBranch[];
  active_id: string;
  updated_at: string;
};

export type FamilyStore = {
  version: number;
  families: Record<string, Family>;
  index: Record<string, string>;
};

export type FamilyIntegrityItem = {
  family_id: string;
  branch_id: string;
  ok: boolean;
  expected_sha: string | null;
  actual_sha: string | null;
  expected_lines: number | null;
  actual_lines: number | null;
  missing: boolean;
};

export type FamilyIntegrityReport = { items: FamilyIntegrityItem[]; all_ok: boolean };

// ========================= Bundle 导出 / 导入 =========================

export type BundleManifest = {
  version: number;
  provider: SessionProvider | null;
  session_id: string;
  rollout_relpath: string;
  source_relpath: string | null;
  sidecar_relpath: string | null;
  companions_relpath?: string | null;
  tasks_relpath?: string | null;
  exported_at: string;
  updated_at: number;
  thread_name: string;
  session_cwd: string;
  session_source: string | null;
  session_originator: string | null;
  model_provider: string | null;
  export_machine: string;
  export_group: string;
  sha256_rollout: string;
  rollout_line_count: number;
  has_history: boolean;
  artifacts?: Array<{
    relpath: string;
    bytes: number;
    sha256: string;
  }>;
};

export type BundleExportTarget = {
  id: string;
  rollout_path?: string;
};

export type BackupRestoreTarget = {
  id: string;
  backup_rollout_relpath: string;
};

export type BundleListItem = {
  bundle_dir: string;
  manifest: BundleManifest;
  verified: boolean | null;
};

export type ExportReport = {
  session_id: string;
  ok: boolean;
  bundle_path: string | null;
  error: string | null;
  skipped_reason: string | null;
};

export type ImportMode = "keep_local" | "overwrite" | "skip";

export type ProjectPathMapping = {
  source_cwd: string;
  target_cwd: string;
};

export type ImportReport = {
  desktop_restart_required?: boolean;
  session_id: string;
  ok: boolean;
  rollout_written: boolean;
  history_appended: number;
  threads_upserted: boolean;
  index_appended: boolean;
  skipped_reason: string | null;
  error: string | null;
  verified: boolean;
  sha_mismatch: boolean;
};

export type CloneState = "matches" | "resync" | "clonable" | "subagent" | "unknown";

export type FamilyOverlay = {
  session_id: string;
  provider: string | null;
  forked_from_id?: string | null;
  fork_count?: number;
  family_id: string | null;
  branch_count: number;
  is_active_branch: boolean;
  archive_origin?: ArchiveOrigin | null;
  clone_state: CloneState;
};

export type ZipReport = { path: string; files: number; bytes: number };

// ========================= Markdown 导出 =========================

export type MarkdownExportOptions = {
  include_front_matter: boolean;
  include_reasoning: boolean;
  include_tools: boolean;
  ai_handoff_preamble: boolean;
  selected_indices?: number[] | null;
  /** 仅导出时间戳不早于该 epoch 秒的事件（含）；与 selected_indices 同时给出时取交集 */
  time_from?: number | null;
  /** 仅导出时间戳早于该 epoch 秒的事件（不含） */
  time_to?: number | null;
};

export type MarkdownExportHeader = {
  title: string;
  session_id: string;
  provider: SessionProvider;
  model?: string | null;
  reasoning_effort?: string | null;
  cwd?: string;
  created_at?: number;
  updated_at?: number;
  tokens_used?: number;
  resume_command?: string;
};

export type MarkdownExportReport = {
  ok: boolean;
  out_path: string | null;
  markdown: string;
  message_count: number;
  /** 会话内全部对话条数；大于 message_count 时说明导出的是节选 */
  total_message_count: number;
  bytes: number;
};

export type MarkdownPreviewPage = {
  markdown: string;
  messages: Array<{ index: number; role: "user" | "assistant"; timestamp: string; text: string }>;
  next_offset: number;
  has_more: boolean;
  truncated: boolean;
};

export type PreviewImageData = {
  data_url: string;
  mime: string;
};

export const api = {
  appVersion: () => invokeCommand<string>("app_version"),
  checkAppUpdate: async (network?: UpdateNetworkSettings): Promise<AppUpdateInfo> => {
    if (isTauriRuntime()) {
      return invokeCommand<AppUpdateInfo>("check_app_update", { network });
    }

    const [currentVersion, response] = await Promise.all([
      invokeCommand<string>("app_version"),
      fetch("https://api.github.com/repos/ccpopy/cc-sessions/releases/latest", {
        headers: { Accept: "application/vnd.github+json" },
      }),
    ]);
    if (!response.ok) {
      throw new Error(`GitHub 返回 ${response.status}`);
    }
    const payload = (await response.json()) as {
      tag_name?: unknown;
      html_url?: unknown;
      body?: unknown;
      published_at?: unknown;
    };
    const latestTag = typeof payload.tag_name === "string" ? payload.tag_name : "";
    const htmlUrl = typeof payload.html_url === "string" ? payload.html_url : "";
    const releaseNotes =
      typeof payload.body === "string" && payload.body.trim().length > 0
        ? payload.body.trim()
        : null;
    const publishedAt =
      typeof payload.published_at === "string" && payload.published_at.trim().length > 0
        ? payload.published_at.trim()
        : null;
    if (!latestTag || !htmlUrl) {
      throw new Error("GitHub Release 响应缺少 tag_name 或 html_url");
    }
    const latestVersion = normalizeVersion(latestTag);
    const available = compareVersions(latestVersion, currentVersion) > 0;
    return {
      current_version: currentVersion,
      latest_version: latestVersion,
      html_url: htmlUrl,
      available,
      can_auto_install: false,
      install_mode: "webui",
      install_dir: null,
      asset_name: null,
      message: available
        ? "CLI WebUI 无法自动替换桌面程序，请打开下载页面手动更新。"
        : null,
      release_notes: releaseNotes,
      published_at: publishedAt,
    };
  },
  installAppUpdate: async (network?: UpdateNetworkSettings) => {
    if (!isTauriRuntime()) {
      throw new Error("CLI WebUI 无法自动安装桌面更新，请打开下载页面。");
    }
    return invokeCommand<void>("install_app_update", { network });
  },
  getSettings: () => invokeCommand<Settings>("get_settings"),
  saveSettings: (settings: Settings) => invokeCommand<void>("save_settings", { settings }),
  openLatestReleasePage: async () => {
    if (isWebRuntime()) {
      window.open("https://github.com/ccpopy/cc-sessions/releases/latest", "_blank", "noopener,noreferrer");
      return;
    }
    return invokeCommand<void>("open_latest_release_page");
  },
  openRepositoryPage: async () => {
    if (isWebRuntime()) {
      window.open("https://github.com/ccpopy/cc-sessions", "_blank", "noopener,noreferrer");
      return;
    }
    return invokeCommand<void>("open_repository_page");
  },
  defaultCodexDir: () => invokeCommand<string>("default_codex_dir"),
  defaultClaudeDir: () => invokeCommand<string>("default_claude_dir"),
  defaultOpenCodeDir: () => invokeCommand<string>("default_opencode_dir"),
  defaultCursorDir: () => invokeCommand<string>("default_cursor_dir"),
  defaultAntigravityDir: () => invokeCommand<string>("default_antigravity_dir"),
  validateCodexDir: (path: string, sqliteDir?: string) =>
    invokeCommand<DirValidation>("validate_codex_dir", {
      path,
      sqliteDir: sqliteDir?.trim() ? sqliteDir.trim() : undefined,
    }),
  inspectCodexSqliteStatus: (path: string, sqliteDir?: string) =>
    invokeCommand<CodexSqliteStatus>("inspect_codex_sqlite_status", {
      path,
      sqliteDir: sqliteDir?.trim() ? sqliteDir.trim() : undefined,
    }),
  validateClaudeDir: (path: string) => invokeCommand<DirValidation>("validate_claude_dir", { path }),
  validateOpenCodeDir: (path: string) => invokeCommand<DirValidation>("validate_opencode_dir", { path }),
  validateCursorDir: (path: string) => invokeCommand<DirValidation>("validate_cursor_dir", { path }),
  validateAntigravityDir: (path: string) =>
    invokeCommand<DirValidation>("validate_antigravity_dir", { path }),

  listSessions: (
    provider: SessionProvider,
    codexDir: string,
    claudeDir?: string,
    opencodeDir?: string,
    cursorDir?: string,
    antigravityDir?: string,
    antigravityAppDir?: string,
  ) =>
    invokeCommand<SessionSummary[]>("list_sessions", {
      provider,
      codexDir,
      claudeDir,
      opencodeDir,
      cursorDir,
      antigravityDir,
      ...(antigravityAppDir !== undefined ? { antigravityAppDir } : {}),
    }),
  groupByProject: (
    provider: SessionProvider,
    codexDir: string,
    claudeDir?: string,
    opencodeDir?: string,
    cursorDir?: string,
    antigravityDir?: string,
    antigravityAppDir?: string,
  ) =>
    invokeCommand<ProjectGroup[]>("group_sessions_by_project", {
      provider,
      codexDir,
      claudeDir,
      opencodeDir,
      cursorDir,
      antigravityDir,
      ...(antigravityAppDir !== undefined ? { antigravityAppDir } : {}),
    }),
  searchSessions: (
    provider: SessionProvider,
    codexDir: string,
    claudeDir: string | undefined,
    opencodeDir: string | undefined,
    cursorDir: string | undefined,
    query: string,
    antigravityDir?: string,
    antigravityAppDir?: string,
  ) =>
    invokeCommand<SessionSummary[]>("search_sessions", {
      provider,
      codexDir,
      claudeDir,
      opencodeDir,
      cursorDir,
      antigravityDir,
      ...(antigravityAppDir !== undefined ? { antigravityAppDir } : {}),
      query,
    }),
  startContentSearch: (p: {
    rawEvents?: boolean;
    provider: SessionProvider;
    codexDir: string;
    claudeDir: string;
    opencodeDir: string;
    cursorDir: string;
    antigravityDir?: string;
    antigravityAppDir?: string;
    query: string;
    rolloutPaths: readonly string[];
  }) => invokeCommand<{ job_id: number }>("start_content_search", p),
  contentSearchStatus: (jobId: number) =>
    invokeCommand<ContentSearchStatus>("content_search_status", { jobId }),
  activeContentSearch: () =>
    invokeCommand<{ job_id: number } | null>("active_content_search"),
  cancelContentSearch: (jobId: number) =>
    invokeCommand<void>("cancel_content_search", { jobId }),
  setArchived: (p: {
    provider: SessionProvider;
    codexDir: string;
    opencodeDir?: string;
    cursorDir?: string;
    antigravityDir?: string;
    antigravityAppDir?: string;
    id: string;
    rolloutPath: string;
    v: boolean;
  }) => invokeCommand<void>("set_archived", p),
  /** 扫描 Cursor 数据库里的空会话、孤儿记录与项目目录已消失的会话。 */
  diagnoseCursorResidue: (codexDir: string, cursorDir?: string) =>
    invokeCommand<CursorResidueReport>("diagnose_cursor_residue", { codexDir, cursorDir }),
  pruneCursorResidue: (p: {
    codex_dir: string;
    cursor_dir?: string;
    kinds: string[];
    dry_run: boolean;
  }) =>
    invokeCommand<CursorPruneReport>("prune_cursor_residue", {
      codexDir: p.codex_dir,
      cursorDir: p.cursor_dir,
      kinds: p.kinds,
      dryRun: p.dry_run,
    }),
  /** 回收 Cursor 数据库中删除留下的空页；库可能有数 GB，耗时较长。 */
  compactCursorDatabase: (codexDir: string, cursorDir?: string) =>
    invokeCommand<CursorCompactReport>("compact_cursor_database", { codexDir, cursorDir }),
  renameSession: (p: {
    provider: SessionProvider;
    codex_dir: string;
    claude_dir?: string;
    opencode_dir?: string;
    cursor_dir?: string;
    antigravity_dir?: string;
    antigravity_app_dir?: string;
    id: string;
    rollout_path?: string;
    title: string;
  }) => invokeCommand<number>("rename_session", {
    provider: p.provider,
    codexDir: p.codex_dir,
    claudeDir: p.claude_dir,
    opencodeDir: p.opencode_dir,
    cursorDir: p.cursor_dir,
    antigravityDir: p.antigravity_dir,
    antigravityAppDir: p.antigravity_app_dir,
    id: p.id,
    rolloutPath: p.rollout_path,
    title: p.title,
  }),
  moveSessionCwd: (p: {
    provider: SessionProvider;
    codex_dir: string;
    claude_dir?: string;
    opencode_dir?: string;
    id: string;
    rollout_path?: string;
    target_cwd: string;
    preserve_claude_path_case?: boolean;
  }) => invokeCommand<MoveSessionCwdReport>("move_session_cwd", {
    provider: p.provider,
    codexDir: p.codex_dir,
    claudeDir: p.claude_dir,
    opencodeDir: p.opencode_dir,
    id: p.id,
    rolloutPath: p.rollout_path,
    targetCwd: p.target_cwd,
    preserveClaudePathCase: p.preserve_claude_path_case ?? false,
  }),
  deleteSession: (
    provider: SessionProvider,
    codexDir: string,
    id: string,
    claudeDir?: string,
    target?: DeleteTarget,
    opencodeDir?: string,
    cursorDir?: string,
  ) => invokeCommand<DeleteResult>("delete_session", { provider, codexDir, claudeDir, opencodeDir, cursorDir, id, target }),
  deleteSessions: (
    provider: SessionProvider,
    codexDir: string,
    ids: string[],
    claudeDir?: string,
    targets?: DeleteTarget[],
    opencodeDir?: string,
    cursorDir?: string,
  ) =>
    invokeCommand<DeleteResult[]>("delete_sessions", {
      provider,
      codexDir,
      claudeDir,
      opencodeDir,
      cursorDir,
      ids,
      targets,
    }),

  previewHead: (provider: SessionProvider, rolloutPath: string, limit: number) =>
    invokeCommand<PreviewEvent[]>("preview_session_head", { provider, rolloutPath, limit }),
  previewRange: (provider: SessionProvider, rolloutPath: string, offset: number, limit: number) =>
    invokeCommand<PreviewEvent[]>("preview_session_range", { provider, rolloutPath, offset, limit }),
  previewPage: (provider: SessionProvider, rolloutPath: string, offset: number, limit: number, expectedRevision: string | null) =>
    invokeCommand<PreviewPage>("preview_session_page", { provider, rolloutPath, offset, limit, expectedRevision }),
  previewUserPrompts: (provider: SessionProvider, rolloutPath: string) =>
    invokeCommand<UserPromptList>("preview_session_user_prompts", { provider, rolloutPath }),
  previewMeta: (provider: SessionProvider, rolloutPath: string) =>
    invokeCommand<SessionMetaBrief>("preview_session_meta", { provider, rolloutPath }),
  listClaudeMemoryProjects: (claudeDir: string) =>
    invokeCommand<ClaudeMemoryProject[]>("list_claude_memory_projects", { claudeDir }),
  listClaudeMemoryFiles: (claudeDir: string, projectKey: string) =>
    invokeCommand<ClaudeMemoryFile[]>("list_claude_memory_files", { claudeDir, projectKey }),
  readClaudeMemoryFile: (claudeDir: string, projectKey: string, fileName: string) =>
    invokeCommand<ClaudeMemoryDocument>("read_claude_memory_file", {
      claudeDir,
      projectKey,
      fileName,
    }),
  saveClaudeMemoryFile: (p: {
    claude_dir: string;
    project_key: string;
    file_name: string;
    content: string;
    expected_sha256?: string | null;
  }) =>
    invokeCommand<ClaudeMemoryDocument>("save_claude_memory_file", {
      claudeDir: p.claude_dir,
      projectKey: p.project_key,
      fileName: p.file_name,
      content: p.content,
      expectedSha256: p.expected_sha256 ?? null,
    }),
  renameClaudeMemoryFile: (p: {
    claude_dir: string;
    project_key: string;
    file_name: string;
    new_file_name: string;
    expected_sha256: string;
  }) =>
    invokeCommand<ClaudeMemoryDocument>("rename_claude_memory_file", {
      claudeDir: p.claude_dir,
      projectKey: p.project_key,
      fileName: p.file_name,
      newFileName: p.new_file_name,
      expectedSha256: p.expected_sha256,
    }),
  deleteClaudeMemoryFile: (p: {
    claude_dir: string;
    project_key: string;
    file_name: string;
    expected_sha256: string;
  }) =>
    invokeCommand<boolean>("delete_claude_memory_file", {
      claudeDir: p.claude_dir,
      projectKey: p.project_key,
      fileName: p.file_name,
      expectedSha256: p.expected_sha256,
    }),
  readPreviewImage: (path: string) =>
    invokeCommand<PreviewImageData>("read_preview_image", { path }),

  previewSessionMarkdown: (p: {
    provider: SessionProvider;
    rollout_path: string;
    header: MarkdownExportHeader;
    options: MarkdownExportOptions;
    offset: number;
  }) =>
    invokeCommand<MarkdownPreviewPage>("preview_session_markdown", {
      provider: p.provider,
      rolloutPath: p.rollout_path,
      header: p.header,
      options: p.options,
      offset: p.offset,
    }),

  exportSessionMarkdown: (p: {
    provider: SessionProvider;
    rollout_path: string;
    out_path?: string | null;
    header: MarkdownExportHeader;
    options: MarkdownExportOptions;
  }) =>
    invokeCommand<MarkdownExportReport>("export_session_markdown", {
      provider: p.provider,
      rolloutPath: p.rollout_path,
      outPath: p.out_path ?? null,
      header: p.header,
      options: p.options,
    }),

  createBackup: (p: {
    provider: SessionProvider;
    codex_dir: string;
    claude_dir?: string;
    opencode_dir?: string;
    cursor_dir?: string;
    antigravity_dir?: string;
    antigravity_app_dir?: string;
    backup_dir: string;
    ids: string[];
    targets?: BundleExportTarget[];
    name?: string;
    note?: string;
  }) =>
    invokeCommand<BackupSummary>("create_backup", {
      provider: p.provider,
      codexDir: p.codex_dir,
      claudeDir: p.claude_dir,
      opencodeDir: p.opencode_dir,
      cursorDir: p.cursor_dir,
      ...(p.antigravity_dir !== undefined ? { antigravityDir: p.antigravity_dir } : {}),
      ...(p.antigravity_app_dir !== undefined ? { antigravityAppDir: p.antigravity_app_dir } : {}),
      backupDir: p.backup_dir,
      ids: p.ids,
      targets: p.targets,
      name: p.name,
      note: p.note,
    }),
  listBackups: (backupDir: string, provider?: SessionProvider) =>
    invokeCommand<BackupSummary[]>("list_backups", { backupDir, provider }),
  openBackup: (backupDir: string, backupPath: string) =>
    invokeCommand<BackupDetail>("open_backup", { backupDir, backupPath }),
  restoreSession: (p: {
    provider: SessionProvider;
    backup_dir: string;
    backup_path: string;
    codex_dir: string;
    claude_dir?: string;
    opencode_dir?: string;
    cursor_dir?: string;
    antigravity_dir?: string;
    antigravity_app_dir?: string;
    id: string;
    backup_rollout_relpath?: string;
    overwrite: boolean;
  }) =>
    invokeCommand<RestoreResult>("restore_session", {
      provider: p.provider,
      backupDir: p.backup_dir,
      backupPath: p.backup_path,
      codexDir: p.codex_dir,
      claudeDir: p.claude_dir,
      opencodeDir: p.opencode_dir,
      cursorDir: p.cursor_dir,
      ...(p.antigravity_dir !== undefined ? { antigravityDir: p.antigravity_dir } : {}),
      ...(p.antigravity_app_dir !== undefined ? { antigravityAppDir: p.antigravity_app_dir } : {}),
      id: p.id,
      backupRolloutRelpath: p.backup_rollout_relpath,
      overwrite: p.overwrite,
    }),
  restoreAll: (p: {
    provider: SessionProvider;
    backup_dir: string;
    backup_path: string;
    codex_dir: string;
    claude_dir?: string;
    opencode_dir?: string;
    cursor_dir?: string;
    antigravity_dir?: string;
    antigravity_app_dir?: string;
    targets?: BackupRestoreTarget[];
    overwrite: boolean;
  }) =>
    invokeCommand<RestoreResult[]>("restore_all", {
      provider: p.provider,
      backupDir: p.backup_dir,
      backupPath: p.backup_path,
      codexDir: p.codex_dir,
      claudeDir: p.claude_dir,
      opencodeDir: p.opencode_dir,
      cursorDir: p.cursor_dir,
      ...(p.antigravity_dir !== undefined ? { antigravityDir: p.antigravity_dir } : {}),
      ...(p.antigravity_app_dir !== undefined ? { antigravityAppDir: p.antigravity_app_dir } : {}),
      targets: p.targets,
      overwrite: p.overwrite,
    }),
  deleteBackup: (backupDir: string, backupPath: string) =>
    invokeCommand<void>("delete_backup", { backupDir, backupPath }),
  verifyBackup: (backupDir: string, backupPath: string) =>
    invokeCommand<VerifyReport>("verify_backup", { backupDir, backupPath }),

  statsSnapshot: (p: {
    provider: StatsProvider;
    codex_dir: string;
    claude_dir?: string;
    opencode_dir?: string;
    cursor_dir?: string;
    antigravity_dir?: string;
    antigravity_app_dir?: string;
    from_ts: number | null;
    to_ts: number | null;
    bucket: "day" | "week";
    project_limit: number;
    cwd_filter: string[];
    include_archived: boolean;
  }) =>
    invokeCommand<StatsSnapshot>("stats_snapshot", {
      provider: p.provider,
      codexDir: p.codex_dir,
      claudeDir: p.claude_dir,
      opencodeDir: p.opencode_dir,
      cursorDir: p.cursor_dir,
      antigravityDir: p.antigravity_dir,
      ...(p.antigravity_app_dir !== undefined ? { antigravityAppDir: p.antigravity_app_dir } : {}),
      fromTs: p.from_ts,
      toTs: p.to_ts,
      bucket: p.bucket,
      projectLimit: p.project_limit,
      cwdFilter: p.cwd_filter,
      includeArchived: p.include_archived,
    }),

  revealCwd: (cwd: string) => invokeCommand<void>("reveal_cwd", { cwd }),
  /**
   * 复制续聊命令。
   *
   * `precomputed` 是后端随会话给出的命令：Cursor 只有 cursor-agent 会话能续聊，
   * 光靠 provider 推不出来，必须用会话自己带的那一条。
   */
  copyResumeCommand: async (
    provider: SessionProvider,
    sessionId: string,
    cwd?: string,
    precomputed?: string,
  ) => {
    const explicit = precomputed?.trim();
    if (explicit) {
      await copyText(explicit);
      return explicit;
    }
    if (isWebRuntime()) {
      const text = await invokeCommand<string>("copy_resume_command", { provider, sessionId, cwd });
      if (!text) throw new Error("该会话没有可续聊的命令行入口");
      await copyText(text);
      return text;
    }
    const text = await invokeCommand<string>("copy_resume_command", { provider, sessionId, cwd });
    if (!text) throw new Error("该会话没有可续聊的命令行入口");
    return text;
  },

  // ========================= 修复 =========================
  getProviderInfo: (codexDir: string) => invokeCommand<ProviderInfo>("get_provider_info", { codexDir }),
  diagnoseProjectConfigs: (codexDir: string) =>
    invokeCommand<ProjectConfigReport>("diagnose_project_configs", { codexDir }),
  repairProjectConfigs: (codexDir: string, dryRun: boolean) =>
    invokeCommand<ProjectConfigRepairReport>("repair_project_configs", { codexDir, dryRun }),
  diagnoseCodexState: (codexDir: string) =>
    invokeCommand<DiagnosticReport>("diagnose_codex_state", { codexDir }),
  repairSessionIndex: (codexDir: string, dryRun: boolean) =>
    invokeCommand<IndexRepairReport>("repair_session_index", { codexDir, dryRun }),
  rebuildThreadsTable: (codexDir: string, dryRun: boolean) =>
    invokeCommand<ThreadsRebuildReport>("rebuild_threads_table", { codexDir, dryRun }),
  pruneOrphanEntries: (p: {
    codex_dir: string;
    prune_index: boolean;
    prune_threads: boolean;
    prune_family: boolean;
    prune_subagents: boolean;
    dry_run: boolean;
  }) =>
    invokeCommand<OrphanPruneReport>("prune_orphan_entries", {
      codexDir: p.codex_dir,
      pruneIndex: p.prune_index,
      pruneThreads: p.prune_threads,
      pruneFamily: p.prune_family,
      pruneSubagents: p.prune_subagents,
      dryRun: p.dry_run,
    }),
  backfillArchiveOrigins: (codexDir: string, dryRun: boolean) =>
    invokeCommand<ArchiveOriginBackfillReport>("backfill_archive_origins", {
      codexDir,
      dryRun,
    }),
  getArchiveLedger: (codexDir: string) =>
    invokeCommand<ArchiveLedgerEntry[]>("get_archive_ledger", { codexDir }),
  setArchiveOrigin: (codexDir: string, sessionId: string, origin: ArchiveOrigin) =>
    invokeCommand<SetArchiveOriginReport>("set_archive_origin", {
      codexDir,
      sessionId,
      origin,
    }),
  diagnoseClaudeHistoryOrphans: (claudeDir: string) =>
    invokeCommand<HistoryOrphanReport>("diagnose_claude_history_orphans", { claudeDir }),
  pruneClaudeHistoryOrphans: (claudeDir: string, dryRun: boolean) =>
    invokeCommand<HistoryPruneReport>("prune_claude_history_orphans", { claudeDir, dryRun }),
  diagnoseClaudeGuiVisibility: (claudeDir: string) =>
    invokeCommand<GuiVisibilityReport>("diagnose_claude_gui_visibility", { claudeDir }),
  repairClaudeGuiVisibility: (claudeDir: string, dryRun: boolean, sessionIds?: string[]) =>
    invokeCommand<GuiVisibilityFixReport>("repair_claude_gui_visibility", {
      claudeDir,
      dryRun,
      sessionIds: sessionIds ?? null,
    }),
  convertSessionProvider: (p: {
    codex_dir: string;
    claude_dir: string;
    cursor_dir?: string;
    antigravity_dir?: string;
    antigravity_app_dir?: string;
    source_provider: SessionProvider;
    /** Cursor / Antigravity 两个方向都能去，必须显式指定；Codex 与 Claude 各自只有一个目标。 */
    target_provider?: CoreSessionProvider;
    rollout_path: string;
    conversion_mode?: SessionConversionMode;
  }) =>
    invokeCommand<ConvertReport>("convert_session_provider", {
      codexDir: p.codex_dir,
      claudeDir: p.claude_dir,
      cursorDir: p.cursor_dir,
      ...(p.antigravity_dir !== undefined ? { antigravityDir: p.antigravity_dir } : {}),
      ...(p.antigravity_app_dir !== undefined ? { antigravityAppDir: p.antigravity_app_dir } : {}),
      sourceProvider: p.source_provider,
      targetProvider: p.target_provider ?? null,
      rolloutPath: p.rollout_path,
      conversionMode: p.conversion_mode ?? null,
    }),
  cloneSessionForProvider: (p: {
    codex_dir: string;
    session_id: string;
    target_provider?: string;
    strategy: SwitchStrategy;
    dry_run: boolean;
  }) =>
    invokeCommand<CloneReport>("clone_session_for_provider", {
      codexDir: p.codex_dir,
      sessionId: p.session_id,
      targetProvider: p.target_provider,
      strategy: p.strategy,
      dryRun: p.dry_run,
    }),
  forkSessionAtEvent: (p: {
    codex_dir: string;
    session_id: string;
    rollout_path: string;
    event_index: number;
  }) =>
    invokeCommand<ForkSessionReport>("fork_session_at_event", {
      codexDir: p.codex_dir,
      sessionId: p.session_id,
      rolloutPath: p.rollout_path,
      eventIndex: p.event_index,
    }),
  duplicateSession: (p: {
    codex_dir: string;
    session_id: string;
    rollout_path: string;
  }) =>
    invokeCommand<DuplicateSessionReport>("duplicate_session", {
      codexDir: p.codex_dir,
      sessionId: p.session_id,
      rolloutPath: p.rollout_path,
    }),
  forkClaudeSessionAtEvent: (p: {
    claude_dir: string;
    session_id: string;
    rollout_path: string;
    event_index: number;
    message_uuid: string;
  }) =>
    invokeCommand<ForkSessionReport>("fork_claude_session_at_event", {
      claudeDir: p.claude_dir,
      sessionId: p.session_id,
      rolloutPath: p.rollout_path,
      eventIndex: p.event_index,
      messageUuid: p.message_uuid,
    }),
  copyOpenCodeSession: (p: {
    opencode_dir: string;
    session_id: string;
    rollout_path: string;
    cutoff?: OpenCodeForkPoint;
  }) => invokeCommand<OpenCodeCopyReport>("copy_opencode_session", {
    opencodeDir: p.opencode_dir,
    sessionId: p.session_id,
    rolloutPath: p.rollout_path,
    cutoff: p.cutoff ?? null,
  }),
  duplicateClaudeSession: (p: {
    claude_dir: string;
    session_id: string;
    rollout_path: string;
  }) =>
    invokeCommand<DuplicateSessionReport>("duplicate_claude_session", {
      claudeDir: p.claude_dir,
      sessionId: p.session_id,
      rolloutPath: p.rollout_path,
    }),
  planSessionEventDeletion: (provider: string, rolloutPath: string, lineNos: number[], expectedRevision: string | null, targets?: SessionEventTarget[]) =>
    invokeCommand<DeletePlan>("plan_session_event_deletion", {
      provider,
      rolloutPath,
      lineNos,
      expectedRevision,
      targets,
    }),
  editSessionEventText: (p: {
    text_blocks?: TextBlockEdit[];
    targets?: SessionEventTarget[];
    provider: string;
    expected_revision: string | null;
    rollout_path: string;
    session_id: string;
    backup_dir: string;
    line_no: number;
    new_text: string;
  }) =>
    invokeCommand<EditApplyReport>("edit_session_event_text", {
      provider: p.provider,
      expectedRevision: p.expected_revision,
      rolloutPath: p.rollout_path,
      sessionId: p.session_id,
      backupDir: p.backup_dir,
      lineNo: p.line_no,
      newText: p.new_text,
      textBlocks: p.text_blocks,
      targets: p.targets,
    }),
  deleteSessionEvents: (p: {
    targets?: SessionEventTarget[];
    provider: string;
    expected_revision: string | null;
    rollout_path: string;
    session_id: string;
    backup_dir: string;
    line_nos: number[];
  }) =>
    invokeCommand<EditApplyReport>("delete_session_events", {
      provider: p.provider,
      expectedRevision: p.expected_revision,
      rolloutPath: p.rollout_path,
      sessionId: p.session_id,
      backupDir: p.backup_dir,
      lineNos: p.line_nos,
      targets: p.targets,
    }),
  undoLastSessionEdit: (p: {
    provider: string;
    expected_revision: string | null;
    rollout_path: string;
    session_id: string;
    backup_dir: string;
  }) =>
    invokeCommand<EditApplyReport>("undo_last_session_edit", {
      provider: p.provider,
      expectedRevision: p.expected_revision,
      rolloutPath: p.rollout_path,
      sessionId: p.session_id,
      backupDir: p.backup_dir,
    }),
  restoreSessionEditSnapshot: (p: {
    provider: string;
    expected_revision: string | null;
    rollout_path: string;
    session_id: string;
    backup_dir: string;
    snapshot_name: string;
  }) =>
    invokeCommand<EditApplyReport>("restore_session_edit_snapshot", {
      provider: p.provider,
      expectedRevision: p.expected_revision,
      rolloutPath: p.rollout_path,
      sessionId: p.session_id,
      backupDir: p.backup_dir,
      snapshotName: p.snapshot_name,
    }),
  reconcileSessionEdit: (p: { provider: string; rollout_path: string; session_id: string; backup_dir: string; expected_revision: string | null }) =>
    invokeCommand<void>("reconcile_session_edit", {
      provider: p.provider, rolloutPath: p.rollout_path, sessionId: p.session_id,
      backupDir: p.backup_dir, expectedRevision: p.expected_revision,
    }),
  dismissSessionEditConflict: (p: { provider: string; rollout_path: string; session_id: string; backup_dir: string; op_id: string; expected_revision: string | null }) =>
    invokeCommand<void>("dismiss_session_edit_conflict", {
      provider: p.provider, rolloutPath: p.rollout_path, sessionId: p.session_id,
      backupDir: p.backup_dir, opId: p.op_id, expectedRevision: p.expected_revision,
    }),
  sessionEditHistory: (p: {
    provider: string;
    rollout_path: string;
    session_id: string;
    backup_dir: string;
  }) =>
    invokeCommand<EditHistory>("session_edit_history", {
      provider: p.provider,
      rolloutPath: p.rollout_path,
      sessionId: p.session_id,
      backupDir: p.backup_dir,
    }),
  getProviderSyncPlan: (codexDir: string) =>
    invokeCommand<string[]>("get_provider_sync_plan", { codexDir }),
  batchCloneForCurrentProvider: (p: {
    codex_dir: string;
    strategy: SwitchStrategy;
    dry_run: boolean;
  }) =>
    invokeCommand<CloneReport[]>("batch_clone_for_current_provider", {
      codexDir: p.codex_dir,
      strategy: p.strategy,
      dryRun: p.dry_run,
    }),
  startProviderSync: (p: {
    codex_dir: string;
    strategy: SwitchStrategy;
    dry_run: boolean;
  }) => invokeCommand<{ job_id: number }>("start_provider_sync", {
    codexDir: p.codex_dir,
    strategy: p.strategy,
    dryRun: p.dry_run,
  }),
  providerSyncStatus: (jobId: number) =>
    invokeCommand<ProviderSyncStatus>("provider_sync_status", { jobId }),
  activeProviderSync: () =>
    invokeCommand<{ job_id: number } | null>("active_provider_sync"),
  runProviderSync: async (
    p: {
      codex_dir: string;
      strategy: SwitchStrategy;
      dry_run: boolean;
    },
    onProgress?: (status: ProviderSyncStatus) => void,
  ) => {
    const active = await invokeCommand<{ job_id: number } | null>("active_provider_sync");
    const started = active ?? await invokeCommand<{ job_id: number }>("start_provider_sync", {
        codexDir: p.codex_dir,
        strategy: p.strategy,
        dryRun: p.dry_run,
      });
    while (true) {
      const status = await invokeCommand<ProviderSyncStatus>("provider_sync_status", {
        jobId: started.job_id,
      });
      onProgress?.(status);
      if (status.state === "completed") return status.reports;
      if (status.state === "failed") {
        throw new Error(status.error ?? "provider 批量同步失败");
      }
      await new Promise((resolve) => window.setTimeout(resolve, 250));
    }
  },
  rollbackFamilyActive: (codexDir: string, familyId: string, targetBranchId: string) =>
    invokeCommand<void>("rollback_family_active", { codexDir, familyId, targetBranchId }),
  deleteFamilyBranch: (codexDir: string, familyId: string, branchId: string) =>
    invokeCommand<DeleteResult>("delete_family_branch", { codexDir, familyId, branchId }),
  getFamilyBranchSyncStates: (codexDir: string, familyId: string) =>
    invokeCommand<BranchSyncState[]>("get_family_branch_sync_states", { codexDir, familyId }),
  syncBranchIntoActive: (codexDir: string, familyId: string, sourceBranchId: string) =>
    invokeCommand<SyncBranchReport>("sync_branch_into_active", {
      codexDir,
      familyId,
      sourceBranchId,
    }),
  syncActiveIntoBranch: (codexDir: string, familyId: string, targetBranchId: string) =>
    invokeCommand<BranchSyncReport>("sync_active_into_branch", {
      codexDir,
      familyId,
      targetBranchId,
    }),

  // ========================= 家族 =========================
  getFamilyStore: (codexDir: string) => invokeCommand<FamilyStore>("get_family_store", { codexDir }),
  verifyFamilyIntegrity: (codexDir: string) =>
    invokeCommand<FamilyIntegrityReport>("verify_family_integrity", { codexDir }),
  getSessionFamilyOverlay: (codexDir: string) =>
    invokeCommand<FamilyOverlay[]>("get_session_family_overlay", { codexDir }),

  // ========================= Bundle 导出 / 导入 =========================
  exportSessionBundles: (p: {
    provider: SessionProvider;
    codex_dir: string;
    claude_dir?: string;
    opencode_dir?: string;
    cursor_dir?: string;
    antigravity_dir?: string;
    antigravity_app_dir?: string;
    out_dir: string;
    ids: string[];
    targets?: BundleExportTarget[];
    machine_label?: string;
    export_group?: string;
  }) =>
    invokeCommand<ExportReport[]>("export_session_bundles", {
      provider: p.provider,
      codexDir: p.codex_dir,
      claudeDir: p.claude_dir,
      opencodeDir: p.opencode_dir,
      cursorDir: p.cursor_dir,
      ...(p.antigravity_dir !== undefined ? { antigravityDir: p.antigravity_dir } : {}),
      ...(p.antigravity_app_dir !== undefined ? { antigravityAppDir: p.antigravity_app_dir } : {}),
      outDir: p.out_dir,
      ids: p.ids,
      targets: p.targets,
      machineLabel: p.machine_label,
      exportGroup: p.export_group,
    }),
  exportAllBundles: (p: {
    provider: SessionProvider;
    codex_dir: string;
    claude_dir?: string;
    opencode_dir?: string;
    cursor_dir?: string;
    antigravity_dir?: string;
    antigravity_app_dir?: string;
    out_dir: string;
    machine_label?: string;
    export_group?: string;
    active_only: boolean;
    from_updated_at?: number;
    to_updated_at?: number;
  }) =>
    invokeCommand<ExportReport[]>("export_all_bundles", {
      provider: p.provider,
      codexDir: p.codex_dir,
      claudeDir: p.claude_dir,
      opencodeDir: p.opencode_dir,
      cursorDir: p.cursor_dir,
      ...(p.antigravity_dir !== undefined ? { antigravityDir: p.antigravity_dir } : {}),
      ...(p.antigravity_app_dir !== undefined ? { antigravityAppDir: p.antigravity_app_dir } : {}),
      outDir: p.out_dir,
      machineLabel: p.machine_label,
      exportGroup: p.export_group,
      activeOnly: p.active_only,
      fromUpdatedAt: p.from_updated_at,
      toUpdatedAt: p.to_updated_at,
    }),
  listBundles: (srcDir: string, provider?: SessionProvider) =>
    invokeCommand<BundleListItem[]>("list_bundles", { srcDir, provider }),
  verifyBundlesCmd: (srcDir: string, provider?: SessionProvider) =>
    invokeCommand<BundleListItem[]>("verify_bundles", { srcDir, provider }),
  importSessionBundles: (p: {
    provider: SessionProvider;
    src_dir: string;
    codex_dir: string;
    claude_dir?: string;
    opencode_dir?: string;
    cursor_dir?: string;
    antigravity_dir?: string;
    antigravity_app_dir?: string;
    mode: ImportMode;
    make_visible: boolean;
    strict: boolean;
    project_mappings: ProjectPathMapping[];
    bundle_dirs?: string[] | null;
  }) =>
    invokeCommand<ImportReport[]>("import_session_bundles", {
      provider: p.provider,
      srcDir: p.src_dir,
      codexDir: p.codex_dir,
      claudeDir: p.claude_dir,
      opencodeDir: p.opencode_dir,
      cursorDir: p.cursor_dir,
      ...(p.antigravity_dir !== undefined ? { antigravityDir: p.antigravity_dir } : {}),
      ...(p.antigravity_app_dir !== undefined ? { antigravityAppDir: p.antigravity_app_dir } : {}),
      mode: p.mode,
      makeVisible: p.make_visible,
      strict: p.strict,
      projectMappings: p.project_mappings,
      bundleDirs: p.bundle_dirs ?? null,
    }),
  packBundlesZip: (srcDir: string, zipPath: string) =>
    invokeCommand<ZipReport>("pack_bundles_zip", { srcDir, zipPath }),
  unpackZip: (zipPath: string, dstDir: string) =>
    invokeCommand<ZipReport>("unpack_zip", { zipPath, dstDir }),
  unpackZipToTemp: (zipPath: string) =>
    invokeCommand<ZipReport>("unpack_zip_to_temp", { zipPath }),
};
