import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { useNavigate } from "react-router-dom";
import { toast } from "sonner";
import {
  AlertTriangle,
  Archive,
  ChevronDown,
  ListChecks,
  ListFilter,
  Loader2,
  MessageSquare,
  Network,
  RotateCw,
} from "lucide-react";
import { TopBar } from "@/components/TopBar";
import { SessionList } from "@/components/SessionList";
import { PreviewDialog } from "@/components/PreviewDialog";
import type { PreviewJump } from "@/components/PreviewDialog";
import { ContentSearchDialog } from "@/components/ContentSearchDialog";
import { MarkdownExportDialog } from "@/components/MarkdownExportDialog";
import { BackupCreateDialog } from "@/components/BackupCreateDialog";
import { ConvertSessionDialog } from "@/components/ConvertSessionDialog";
import { DangerDialog } from "@/components/DangerDialog";
import { RenameSessionDialog } from "@/components/RenameSessionDialog";
import { MoveSessionCwdDialog, type ProjectDirectoryOption } from "@/components/MoveSessionCwdDialog";
import { EmptyState } from "@/components/EmptyState";
import { FamilyHistorySheet } from "@/components/FamilyHistorySheet";
import { ScrollArea } from "@/components/ui/scroll-area";
import { Button } from "@/components/ui/button";
import { FilterTabs } from "@/components/ui/filter-tabs";
import {
  DropdownMenu,
  DropdownMenuCheckboxItem,
  DropdownMenuContent,
  DropdownMenuSeparator,
  DropdownMenuTrigger,
} from "@/components/ui/dropdown-menu";
import { useSessions } from "@/hooks/useSessions";
import { useBackupIndex } from "@/hooks/useBackups";
import { useSettings } from "@/stores/settings";
import { useSelection } from "@/stores/selection";
import { useView } from "@/stores/view";
import { useHotkeys } from "@/hooks/useHotkeys";
import {
  api,
  type ArchiveLedgerEntry,
  type ArchiveOrigin,
  type CodexSqliteStatus,
  type ContentSearchMatch,
  type DeleteResult,
  type FamilyOverlay,
  type ProviderSyncStatus,
  type SessionProvider,
  type SessionSummary,
} from "@/lib/api";
import { absoluteTime, humanBytes } from "@/lib/format";
import { basename } from "@/lib/cwd";
import { sessionIdentity } from "@/lib/sessionIdentity";
import { sessionDisplayTitle } from "@/lib/sessionText";
import { providerLabel } from "@/lib/providerTheme";
import { cn } from "@/lib/utils";
import {
  ProviderSyncRegistry,
  type ProviderSyncSnapshot,
} from "@/lib/providerSyncRegistry";
import { SessionActionRegistry } from "@/lib/sessionActionRegistry";
import { DESKTOP_DELETE_RESTART_NOTICE } from "@/lib/desktopRestart";
import {
  mergeLedgerIntoOverlay,
  resolveArchiveOrigins,
  selectSessionsForView,
  type ArchivedOriginGroupKey,
} from "@/lib/sessionVisibility";

// 归档视图来源筛选 chips：单选互斥，"all" 表示不过滤
// 无来源标识的归档归入"我的归档"（方案 A），不再有"未知来源"筛选项
const archiveOriginFilters: { key: ArchivedOriginGroupKey | "all"; label: string }[] = [
  { key: "all", label: "全部" },
  { key: "mine", label: "我的归档" },
  { key: "auto", label: "同步归档" },
  { key: "migrated", label: "迁移记录" },
];

export default function SessionsRoute({ provider = "codex" }: { provider?: SessionProvider }) {
  const navigate = useNavigate();
  const settings = useSettings((s) => s.settings);
  const saveSettings = useSettings((s) => s.save);
  const query = useView((s) => s.query);
  const { sessions, allSessions, loading, error, refresh } = useSessions(provider, query);
  const isCodex = provider === "codex";
  const isOpenCode = provider === "opencode";
  const isCursor = provider === "cursor";
  const isAntigravity = provider === "antigravity";
  const supportsArchiveView = isCodex || isOpenCode || isCursor || isAntigravity;
  // Cursor 的子会话只随父会话管理，没有独立视图。
  const supportsSubagentView = !isCursor;
  const { index: backupIndex, error: backupIndexError } = useBackupIndex(
    provider,
    true,
  );
  const selected = useSelection((s) => s.selected);
  const setSelection = useSelection((s) => s.set);
  const clearSelection = useSelection((s) => s.clear);
  const prefillCwd = useView((s) => s.prefillCwd);
  const setPrefill = useView((s) => s.setPrefillCwd);
  const showSubagentSessions = useView((s) => s.showSubagentSessions);
  const setShowSubagentSessions = useView((s) => s.setShowSubagentSessions);
  const showArchivedSessions = useView((s) => s.showArchivedSessions);
  const setShowArchivedSessions = useView((s) => s.setShowArchivedSessions);

  const setSubagentView = useCallback(
    (enabled: boolean) => {
      if (enabled) setShowArchivedSessions(false);
      setShowSubagentSessions(enabled);
    },
    [setShowArchivedSessions, setShowSubagentSessions],
  );
  const setArchivedView = useCallback(
    (enabled: boolean) => {
      if (enabled) setShowSubagentSessions(false);
      setShowArchivedSessions(enabled);
    },
    [setShowArchivedSessions, setShowSubagentSessions],
  );

  const [preview, setPreview] = useState<SessionSummary | null>(null);
  const [previewJump, setPreviewJump] = useState<PreviewJump | null>(null);
  const [contentSearchOpen, setContentSearchOpen] = useState(false);
  const [exportTarget, setExportTarget] = useState<SessionSummary | null>(null);
  const [renameTarget, setRenameTarget] = useState<SessionSummary | null>(null);
  const [moveTarget, setMoveTarget] = useState<SessionSummary | null>(null);
  const [convertTarget, setConvertTarget] = useState<SessionSummary | null>(null);
  const [backupTargets, setBackupTargets] = useState<SessionSummary[]>([]);
  const [deleteTargets, setDeleteTargets] = useState<SessionSummary[]>([]);
  const [overlay, setOverlay] = useState<Map<string, FamilyOverlay>>(new Map());
  const [providerSyncPlan, setProviderSyncPlan] = useState<string[]>([]);
  const [currentProvider, setCurrentProvider] = useState<string | null>(null);
  const [maintenanceError, setMaintenanceError] = useState<string | null>(null);
  const [codexSqliteStatus, setCodexSqliteStatus] = useState<CodexSqliteStatus | null>(null);
  const [dismissedDualSqliteNotice, setDismissedDualSqliteNotice] = useState(false);
  const [selectingSqliteDir, setSelectingSqliteDir] = useState(false);
  const [providerSyncProgress, setProviderSyncProgress] = useState<ProviderSyncStatus | null>(null);
  const [familySheetId, setFamilySheetId] = useState<string | null>(null);
  // 归档来源 ledger：归档视图按来源分组的前置数据；读取失败时回退 family 字段，
  // 两者都缺失才归入“我的归档”。
  const [ledgerBySession, setLedgerBySession] = useState<Map<string, ArchiveOrigin>>(new Map());
  const [archiveLedgerError, setArchiveLedgerError] = useState<string | null>(null);
  // 归档视图来源筛选 chips：单选互斥，"all" 表示不过滤
  const [originFilter, setOriginFilter] = useState<ArchivedOriginGroupKey | "all">("all");
  const providerSyncRegistry = useRef(new ProviderSyncRegistry());
  const duplicateRegistry = useRef(new SessionActionRegistry());
  const [providerSyncState, setProviderSyncState] = useState<ProviderSyncSnapshot>(() =>
    providerSyncRegistry.current.snapshot(),
  );
  const [duplicatingSessionIds, setDuplicatingSessionIds] = useState<ReadonlySet<string>>(
    () => duplicateRegistry.current.snapshot(),
  );
  const sessionScrollRef = useRef<HTMLDivElement>(null);
  const publishProviderSyncState = useCallback(() => {
    setProviderSyncState(providerSyncRegistry.current.snapshot());
  }, []);
  const publishDuplicateState = useCallback(() => {
    setDuplicatingSessionIds(duplicateRegistry.current.snapshot());
  }, []);
  const cloning =
    providerSyncState.batchActive || providerSyncState.sessionIds.size > 0;
  const showHiddenRecords = useMemo(() => isExplicitHiddenRecordQuery(query), [query]);
  const hasActiveVisibilityFilter = showSubagentSessions || (supportsArchiveView && showArchivedSessions);
  const overlayScope = JSON.stringify([
    provider,
    settings?.codex_dir ?? "",
    settings?.codex_sqlite_dir ?? "",
  ]);
  const refreshScope = JSON.stringify([
    provider,
    settings?.codex_dir ?? "",
    settings?.codex_sqlite_dir ?? "",
    settings?.claude_dir ?? "",
    settings?.opencode_dir ?? "",
    settings?.cursor_dir ?? "",
    settings?.antigravity_dir ?? "",
    settings?.antigravity_app_dir ?? "",
    query,
  ]);
  const overlayScopeRef = useRef(overlayScope);
  const refreshScopeRef = useRef(refreshScope);
  const overlayRequestSeq = useRef(0);

  useEffect(() => {
    if (!supportsSubagentView && showSubagentSessions) {
      setSubagentView(false);
    }
  }, [setSubagentView, showSubagentSessions, supportsSubagentView]);

  // 两种视图互斥；同时为 true 只可能来自热更新前的旧状态。
  useEffect(() => {
    if (showSubagentSessions && showArchivedSessions) {
      setShowArchivedSessions(false);
    }
  }, [setShowArchivedSessions, showArchivedSessions, showSubagentSessions]);
  const refreshAllRequestSeq = useRef(0);
  const overlayFlight = useRef<{
    scope: string;
    requestId: number;
    promise: Promise<void>;
  } | null>(null);
  const refreshAllFlight = useRef<{
    scope: string;
    requestId: number;
    promise: Promise<void>;
  } | null>(null);
  overlayScopeRef.current = overlayScope;
  refreshScopeRef.current = refreshScope;

  useEffect(() => {
    clearSelection();
    setPreview(null);
    setPreviewJump(null);
    setContentSearchOpen(false);
    setExportTarget(null);
    setRenameTarget(null);
    setMoveTarget(null);
    setBackupTargets([]);
    setDeleteTargets([]);
    setFamilySheetId(null);
  }, [provider, clearSelection]);

  const refreshOverlay = useCallback((afterMutation = false): Promise<void> => {
    const codexDir = settings?.codex_dir;
    if (!codexDir || !isCodex) return Promise.resolve();

    const active = overlayFlight.current;
    if (!afterMutation && active?.scope === overlayScope) return active.promise;

    const requestId = ++overlayRequestSeq.current;
    // ledger 单独捕获失败：来源分组是展示层增强，读取失败时回退 family 字段，
    // 不能连带 overlay/provider 状态一起失败（计划 §F3 失败降级要求）。
    const ledgerPromise = api
      .getArchiveLedger(codexDir)
      .then((ledger) => {
        if (overlayScopeRef.current !== overlayScope || overlayRequestSeq.current !== requestId) return undefined;
        setLedgerBySession(new Map(ledger.map((entry) => [entry.session_id, entry.origin])));
        setArchiveLedgerError(null);
        return ledger;
      })
      .catch((error) => {
        if (overlayScopeRef.current !== overlayScope || overlayRequestSeq.current !== requestId) return undefined;
        setLedgerBySession(new Map());
        setArchiveLedgerError(String((error as Error)?.message ?? error));
        return undefined;
      });
    const promise: Promise<void> = Promise.all([
      api.getSessionFamilyOverlay(codexDir),
      api.getProviderInfo(codexDir),
      api.getProviderSyncPlan(codexDir),
      ledgerPromise,
    ])
      .then(([ov, info, syncPlan, ledgerEntries]) => {
        if (overlayScopeRef.current !== overlayScope || overlayRequestSeq.current !== requestId) return;
        // 徽标显示与来源筛选共用同一数据源：ledger 优先。历史版本或不属于
        // family 的会话可能只有 ledger 记录；family 分支字段仅在 ledger 缺失时兜底。
        const ledgerOriginBySession = new Map(
          (ledgerEntries ?? []).map((entry) => [entry.session_id, entry.origin]),
        );
        const resolvedOrigins = resolveArchiveOrigins(ov, ledgerOriginBySession);
        setLedgerBySession(resolvedOrigins);
        setOverlay(
          new Map(
            mergeLedgerIntoOverlay(ov, resolvedOrigins).map((o) => [o.session_id, o]),
          ),
        );
        setCurrentProvider(info.current);
        setProviderSyncPlan(syncPlan);
        setMaintenanceError(null);
      })
      .catch((error) => {
        if (overlayScopeRef.current !== overlayScope || overlayRequestSeq.current !== requestId) return;
        setOverlay(new Map());
        setCurrentProvider(null);
        setProviderSyncPlan([]);
        setMaintenanceError(String((error as Error)?.message ?? error));
      })
      .finally(() => {
        const current = overlayFlight.current;
        if (current?.scope === overlayScope && current.requestId === requestId) {
          overlayFlight.current = null;
        }
      });
    overlayFlight.current = { scope: overlayScope, requestId, promise };
    return promise;
  }, [isCodex, overlayScope, settings?.codex_dir]);

  useEffect(() => {
    void refreshOverlay();
  }, [refreshOverlay]);

  useEffect(() => {
    setDismissedDualSqliteNotice(false);
  }, [settings?.codex_dir, settings?.codex_sqlite_dir]);

  useEffect(() => {
    if (!isCodex || !settings?.codex_dir) {
      setCodexSqliteStatus(null);
      return;
    }
    let cancelled = false;
    api
      .inspectCodexSqliteStatus(settings.codex_dir, settings.codex_sqlite_dir)
      .then((status) => {
        if (!cancelled) setCodexSqliteStatus(status);
      })
      .catch(() => {
        if (!cancelled) setCodexSqliteStatus(null);
      });
    return () => {
      cancelled = true;
    };
  }, [isCodex, settings?.codex_dir, settings?.codex_sqlite_dir, error, maintenanceError]);

  const refreshAll = useCallback((afterMutation = false): Promise<void> => {
    if (afterMutation) return Promise.all([refresh({ afterMutation: true }), refreshOverlay(true)]).then(() => {});
    const active = refreshAllFlight.current;
    if (active?.scope === refreshScope) return active.promise;

    const requestId = ++refreshAllRequestSeq.current;
    const promise: Promise<void> = Promise.resolve()
      .then(async () => {
        await refresh();
        if (refreshScopeRef.current !== refreshScope) return;
        await refreshOverlay();
      })
      .finally(() => {
        const current = refreshAllFlight.current;
        if (current?.scope === refreshScope && current.requestId === requestId) {
          refreshAllFlight.current = null;
        }
      });
    refreshAllFlight.current = { scope: refreshScope, requestId, promise };
    return promise;
  }, [refresh, refreshOverlay, refreshScope]);

  const selectCodexSqliteDir = useCallback(
    async (dir: string) => {
      if (selectingSqliteDir) return;
      setSelectingSqliteDir(true);
      try {
        await saveSettings({ codex_sqlite_dir: dir });
        toast.success(dir ? "已切换 Codex 数据库目录" : "已恢复 Codex 数据库自动识别");
        await refreshAll(true);
      } catch (err) {
        toast.error("切换 Codex 数据库失败", {
          description: String((err as Error)?.message ?? err),
        });
      } finally {
        setSelectingSqliteDir(false);
      }
    },
    [refreshAll, saveSettings, selectingSqliteDir],
  );

  useEffect(() => {
    // Codex 通常在另一个窗口持续写入会话；用户切回列表时单次刷新。
    // 不轮询，避免再次引入大目录重复扫描和高资源占用。
    const refreshOnWindowFocus = () => {
      void refreshAll();
    };
    window.addEventListener("focus", refreshOnWindowFocus);
    return () => window.removeEventListener("focus", refreshOnWindowFocus);
  }, [refreshAll]);

  const providerMaintenanceItems = useMemo(() => {
    const items = new Map<string, FamilyOverlay>();
    for (const item of overlay.values()) {
      if (!isProviderMaintenanceState(item.clone_state)) continue;
      if (item.family_id && !item.is_active_branch) continue;
      const key = item.family_id ? `family:${item.family_id}` : `session:${item.session_id}`;
      items.set(key, item);
    }
    return Array.from(items.values());
  }, [overlay]);
  const clonableCount = providerSyncPlan.length;

  const providerMaintenanceLabel = useMemo(() => {
    let providerSync = 0;
    let indexRepair = 0;
    for (const o of providerMaintenanceItems) {
      if (o.clone_state === "clonable") providerSync++;
      if (o.clone_state === "resync") indexRepair++;
    }
    if (providerSync > 0 && indexRepair > 0) {
      return "需要同步到当前 provider 或修复本地索引";
    }
    if (indexRepair > 0) {
      return "需要修复本地索引可见性";
    }
    return "需要同步到当前 provider";
  }, [providerMaintenanceItems]);

  const visibleSessions = useMemo(() => {
    return selectSessionsForView(sessions, overlay, currentProvider, {
      provider,
      showSubagentSessions,
      showArchivedSessions,
      includeHiddenRecords: showHiddenRecords,
    });
  }, [
    sessions,
    overlay,
    showHiddenRecords,
    isCodex,
    showSubagentSessions,
    showArchivedSessions,
    currentProvider,
  ]);

  const searchResultIds = useMemo(
    () => visibleSessions.map(sessionIdentity),
    [visibleSessions],
  );
  const selectedSearchResultCount = useMemo(
    () => searchResultIds.filter((id) => selected.has(id)).length,
    [searchResultIds, selected],
  );
  const canSelectSearchResults =
    query.trim().length > 0 && !loading && searchResultIds.length > 0;
  const allSearchResultsSelected =
    canSelectSearchResults && selectedSearchResultCount === searchResultIds.length;
  const toggleSearchResultSelection = useCallback(() => {
    if (allSearchResultsSelected) clearSelection();
    else setSelection(searchResultIds);
  }, [allSearchResultsSelected, clearSelection, searchResultIds, setSelection]);

  const existingProjects = useMemo<ProjectDirectoryOption[]>(() => {
    const byCwd = new Map<string, ProjectDirectoryOption>();
    for (const session of allSessions) {
      const cwd = session.cwd.trim();
      if (!cwd) continue;
      const existing = byCwd.get(cwd);
      if (existing) {
        existing.count += 1;
      } else {
        byCwd.set(cwd, {
          cwd,
          label: session.cwd_display || basename(cwd) || cwd,
          count: 1,
        });
      }
    }
    return Array.from(byCwd.values()).sort(
      (left, right) => right.count - left.count || left.label.localeCompare(right.label),
    );
  }, [allSessions]);

  const activeVisibilityFilterLabel = showSubagentSessions
    ? isOpenCode || isAntigravity
      ? "子会话"
      : "子代理"
    : supportsArchiveView && showArchivedSessions
      ? "已归档"
      : null;

  const contentSearchRolloutPaths = useMemo(() => {
    return selectSessionsForView(allSessions, overlay, currentProvider, {
      provider,
      showSubagentSessions,
      showArchivedSessions,
    })
      .map((session) => session.rollout_path)
      .sort((left, right) => left.localeCompare(right));
  }, [
    allSessions,
    currentProvider,
    overlay,
    provider,
    showArchivedSessions,
    showSubagentSessions,
  ]);

  useEffect(() => {
    if (selected.size === 0) return;
    const visibleIds = new Set(visibleSessions.map(sessionIdentity));
    const next = Array.from(selected).filter((id) => visibleIds.has(id));
    if (next.length !== selected.size) setSelection(next);
  }, [selected, setSelection, visibleSessions]);

  const onDuplicate = useCallback(
    async (s: SessionSummary) => {
      if (!settings) return;
      if (!duplicateRegistry.current.tryBegin(s.id)) return;
      publishDuplicateState();
      try {
        const target = {
          session_id: s.id,
          rollout_path: s.rollout_path,
        };
        const report = s.provider === "opencode"
          ? await api.copyOpenCodeSession({ ...target, opencode_dir: settings.opencode_dir })
          : s.provider === "claude"
            ? await api.duplicateClaudeSession({ ...target, claude_dir: settings.claude_dir })
            : await api.duplicateSession({ ...target, codex_dir: settings.codex_dir });
        const count = "message_count" in report
          ? `${report.message_count} 条消息、${report.part_count} 个内容块`
          : `${report.total_lines} 行`;
        toast.success(s.provider === "codex" ? "已完整 Fork 会话" : "已复制会话", {
          description: `新会话 ${report.new_id.slice(0, 8)}，共 ${count}`,
        });
        if ("desktop_restart_required" in report && report.desktop_restart_required) {
          toast.warning("Fork 已完成，重启 Codex App 后刷新会话列表");
        }
        await refresh({ afterMutation: true });
        await refreshOverlay(true);
      } catch (e: any) {
        toast.error(s.provider === "codex" ? "Fork 会话失败" : "复制会话失败", {
          description: String(e?.message ?? e),
        });
      } finally {
        duplicateRegistry.current.finish(s.id);
        publishDuplicateState();
      }
    },
    [settings, publishDuplicateState, refresh, refreshOverlay],
  );

  const onCloneOne = useCallback(
    async (s: SessionSummary) => {
      if (!settings || !currentProvider) return;
      if (!providerSyncRegistry.current.tryBeginSession(s.id)) return;
      publishProviderSyncState();
      try {
        const r = await api.cloneSessionForProvider({
          codex_dir: settings.codex_dir,
          session_id: s.id,
          strategy: "follow",
          dry_run: false,
        });
        if (r.ok) {
          toast.success(
            r.skipped_reason
              ? `已跳过：${r.skipped_reason}`
              : `已迁移到 ${r.new_provider}，会话 ID 保持不变`,
            { description: r.backup_path ? "迁移前已自动备份；已在 Codex App 打开的会话请关闭后重新打开。" : undefined },
          );
          if (r.desktop_restart_required) {
            toast.warning("同步已完成，重启 Codex App 后刷新会话列表");
          }
          await refresh({ afterMutation: true });
          await refreshOverlay(true);
        } else {
          toast.error(r.error ?? "迁移失败");
        }
      } catch (e) {
        toast.error(String((e as Error)?.message ?? e));
      } finally {
        providerSyncRegistry.current.finishSession(s.id);
        publishProviderSyncState();
      }
    },
    [settings, currentProvider, publishProviderSyncState, refresh, refreshOverlay],
  );

  const onBatchClone = useCallback(async () => {
    if (!settings || !currentProvider || !isCodex) return;
    if (!providerSyncRegistry.current.tryBeginBatch()) return;
    publishProviderSyncState();
    try {
      setProviderSyncProgress(null);
      const r = await api.runProviderSync({
        codex_dir: settings.codex_dir,
        strategy: "follow",
        dry_run: false,
      }, setProviderSyncProgress);
      const ok = r.filter((x) => x.ok).length;
      const failed = r.filter((x) => !x.ok);
      await refresh({ afterMutation: true });
      await refreshOverlay(true);
      if (r.length === 0) {
        toast.info("当前没有需要同步的会话");
      } else if (ok > 0) {
        toast.success(`已处理 ${ok}/${r.length}`);
      }
      if (r.some((item) => item.ok && item.desktop_restart_required)) {
        toast.warning("同步已完成，重启 Codex App 后刷新会话列表");
      }
      if (failed.length > 0) {
        const description = failed
          .map((item) => item.error ?? `${item.source_id} 未处理`)
          .slice(0, 3)
          .join("\n");
        if (failed.length === r.length) {
          throw new Error(description || "所有会话同步均失败");
        }
        toast.error(`${failed.length} 条会话同步失败`, { description });
      }
    } catch (e) {
      toast.error(String((e as Error)?.message ?? e));
    } finally {
      setProviderSyncProgress(null);
      providerSyncRegistry.current.finishBatch();
      publishProviderSyncState();
    }
  }, [settings, currentProvider, isCodex, publishProviderSyncState, refresh, refreshOverlay]);

  useHotkeys([
    {
      combo: "mod+k",
      handler: (e) => {
        e.preventDefault();
        (document.querySelector('input[placeholder*="搜索"]') as HTMLInputElement | null)?.focus();
      },
    },
    {
      combo: "delete",
      handler: () => {
        if (isAntigravity || selected.size === 0) return;
        setDeleteTargets(sessions.filter((s) => selected.has(sessionIdentity(s))));
      },
    },
  ]);

  const selectedItems = useMemo(
    () => visibleSessions.filter((s) => selected.has(sessionIdentity(s))),
    [visibleSessions, selected],
  );

  const onPreview = useCallback((session: SessionSummary) => {
    setPreviewJump(null);
    setPreview(session);
  }, []);

  const onOpenForkSource = useCallback((sourceId: string) => {
    // Use the unfiltered list so archived sources and sources hidden by search remain reachable.
    const source = allSessions.find((session) => session.provider === "codex" && session.id === sourceId);
    if (!source) {
      toast.info("未找到源会话", { description: `源 ID：${sourceId}，可能已删除或不在当前数据目录中。` });
      return;
    }
    onPreview(source);
  }, [allSessions, onPreview]);

  const onBackup = useCallback((session: SessionSummary) => {
    setBackupTargets([session]);
  }, []);

  const onDelete = useCallback((session: SessionSummary) => {
    setDeleteTargets([session]);
  }, []);

  const onOpenFamily = useCallback((session: SessionSummary) => {
    setFamilySheetId(session.id);
  }, []);

  const onCopyResume = useCallback(async (s: SessionSummary) => {
    try {
      const text = await api.copyResumeCommand(s.provider, s.id, s.cwd, s.resume_command);
      toast.success("已复制：" + text);
    } catch (e: any) {
      toast.error("复制失败：" + String(e?.message ?? e));
    }
  }, []);

  const onReveal = useCallback(async (s: SessionSummary) => {
    try {
      await api.revealCwd(s.cwd);
    } catch (e: any) {
      toast.error("打开失败：" + String(e?.message ?? e));
    }
  }, []);

  const onArchiveToggle = useCallback(async (s: SessionSummary) => {
    if (!settings) return;
    try {
      await api.setArchived({
        provider,
        codexDir: settings.codex_dir,
        id: s.id,
        rolloutPath: s.rollout_path,
        v: !s.archived,
        opencodeDir: settings.opencode_dir,
        cursorDir: settings.cursor_dir,
        antigravityDir: settings.antigravity_dir,
        antigravityAppDir: settings.antigravity_app_dir,
      });
      toast.success(s.archived ? "已取消归档" : "已归档");
      await refreshAll(true);
    } catch (e: any) {
      toast.error(String(e?.message ?? e));
    }
  }, [provider, refreshAll, settings]);

  const onSetArchiveOrigin = useCallback(
    async (s: SessionSummary, origin: ArchiveOrigin) => {
      if (!settings || !isCodex) return;
      try {
        const report = await api.setArchiveOrigin(settings.codex_dir, s.id, origin);
        toast.success(
          report.family_synced
            ? "已更新归档来源"
            : "已更新归档来源（该会话没有分支组记录）",
        );
        await refreshAll(true);
      } catch (e: any) {
        toast.error("更新归档来源失败：" + String(e?.message ?? e));
      }
    },
    [isCodex, refreshAll, settings],
  );

  const onBulkBackup = () => {
    if (selectedItems.length === 0) return;
    setBackupTargets(selectedItems);
  };
  const onBulkDelete = () => {
    if (selectedItems.length === 0) return;
    setDeleteTargets(selectedItems);
  };

  useEffect(() => {
    return () => clearSelection();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  if (!settings) {
    return (
      <div className="flex h-full items-center justify-center">
        <Loader2 className="h-6 w-6 animate-spin text-muted-foreground" />
      </div>
    );
  }

  return (
    <>
      <TopBar
        title={`${providerLabel(provider)} 会话`}
        stats={loading ? "加载中…" : `${visibleSessions.length} 条`}
        onRefresh={() => refreshAll()}
        refreshing={loading}
        onBulkBackup={onBulkBackup}
        onBulkDelete={isAntigravity ? undefined : onBulkDelete}
        onContentSearch={() => setContentSearchOpen(true)}
        showListTools
      >
        <DropdownMenu>
          <DropdownMenuTrigger asChild>
            <Button
              variant="outline"
              size="sm"
              className={cn(
                "relative h-8 shrink-0 gap-1.5 px-2 text-xs shadow-none xl:px-2.5",
                hasActiveVisibilityFilter
                  ? "border-primary/45 bg-primary/10 font-medium text-primary hover:bg-primary/15 data-[state=open]:bg-primary/15"
                  : "border-border/70 bg-muted/30 font-normal text-muted-foreground data-[state=open]:bg-accent data-[state=open]:text-accent-foreground",
              )}
              aria-label={
                activeVisibilityFilterLabel
                  ? `显示更多，当前筛选：${activeVisibilityFilterLabel}`
                  : "显示更多"
              }
              title={activeVisibilityFilterLabel ? `当前筛选：${activeVisibilityFilterLabel}` : "显示更多"}
            >
              <ListFilter className="h-3.5 w-3.5" />
              {hasActiveVisibilityFilter && (
                <span
                  aria-hidden="true"
                  className="h-1.5 w-1.5 rounded-full bg-primary xl:hidden"
                />
              )}
              <span className="hidden xl:inline">
                {activeVisibilityFilterLabel ?? "显示更多"}
              </span>
              <ChevronDown className="hidden h-3.5 w-3.5 opacity-60 xl:block" />
            </Button>
          </DropdownMenuTrigger>
          <DropdownMenuContent align="end" className="min-w-44">
            {canSelectSearchResults && (
              <>
                <DropdownMenuCheckboxItem
                  checked={allSearchResultsSelected}
                  onCheckedChange={toggleSearchResultSelection}
                  className="gap-1.5 px-2 [&>span:first-child]:hidden"
                >
                  <ListChecks className="h-3.5 w-3.5 text-muted-foreground" />
                  <span className="whitespace-nowrap">
                    {allSearchResultsSelected ? "取消全选" : "全选搜索结果"}
                  </span>
                  <span className="ml-auto text-[10px] tabular-nums text-muted-foreground">
                    {searchResultIds.length}
                  </span>
                </DropdownMenuCheckboxItem>
                <DropdownMenuSeparator />
              </>
            )}
            {/* Cursor 的子会话记在父会话上，只随父会话一起管理，不提供单独视图。 */}
            {supportsSubagentView && (
              <DropdownMenuCheckboxItem
                checked={showSubagentSessions}
                onCheckedChange={(checked) => setSubagentView(checked === true)}
                className="gap-1.5 px-2 [&>span:first-child]:hidden"
              >
                <Network className="h-3.5 w-3.5 text-muted-foreground" />
                <span className="whitespace-nowrap">{isOpenCode || isAntigravity ? "子会话" : "子代理"}</span>
                <span
                  aria-hidden="true"
                  data-state={showSubagentSessions ? "checked" : "unchecked"}
                  className="ml-auto inline-flex h-3.5 w-6 shrink-0 items-center rounded-full bg-input p-0.5 transition-colors data-[state=checked]:bg-primary"
                >
                  <span
                    className={`block h-2.5 w-2.5 rounded-full bg-background shadow-sm transition-transform ${
                      showSubagentSessions ? "translate-x-2.5" : "translate-x-0"
                    }`}
                  />
                </span>
              </DropdownMenuCheckboxItem>
            )}
            {supportsArchiveView && (
              <DropdownMenuCheckboxItem
                checked={showArchivedSessions}
                onCheckedChange={(checked) => setArchivedView(checked === true)}
                className="gap-1.5 px-2 [&>span:first-child]:hidden"
              >
                <Archive className="h-3.5 w-3.5 text-muted-foreground" />
                <span className="whitespace-nowrap">已归档</span>
                <span
                  aria-hidden="true"
                  data-state={showArchivedSessions ? "checked" : "unchecked"}
                  className="ml-auto inline-flex h-3.5 w-6 shrink-0 items-center rounded-full bg-input p-0.5 transition-colors data-[state=checked]:bg-primary"
                >
                  <span
                    className={`block h-2.5 w-2.5 rounded-full bg-background shadow-sm transition-transform ${
                      showArchivedSessions ? "translate-x-2.5" : "translate-x-0"
                    }`}
                  />
                </span>
              </DropdownMenuCheckboxItem>
            )}
          </DropdownMenuContent>
        </DropdownMenu>
      </TopBar>

      {activeVisibilityFilterLabel && (
        <div className="flex shrink-0 items-center gap-2 border-b border-primary/20 bg-primary/5 px-6 py-1.5 text-xs">
          <span className="font-medium text-primary">
            当前视图：{activeVisibilityFilterLabel}
          </span>
          <span className="text-muted-foreground">主会话已隐藏</span>
          <button
            type="button"
            className="ml-auto font-medium text-primary hover:underline"
            onClick={() => {
              setShowSubagentSessions(false);
              setShowArchivedSessions(false);
            }}
          >
            返回主会话
          </button>
        </div>
      )}

      {prefillCwd && (
        <div className="flex shrink-0 items-center gap-2 border-b bg-muted/40 px-6 py-2 text-xs">
          <span className="text-muted-foreground">已过滤项目：</span>
          <code className="rounded bg-background px-1.5 py-0.5 font-mono">{prefillCwd}</code>
          <button
            className="ml-auto text-muted-foreground hover:text-foreground"
            onClick={() => setPrefill(null)}
          >
            清除过滤
          </button>
        </div>
      )}

      {isCodex && maintenanceError && !(error && codexSqliteStatus?.ambiguous) && (
        <div className="flex shrink-0 items-start gap-2 border-b border-amber-500/30 bg-amber-500/10 px-6 py-2 text-xs text-amber-800 dark:text-amber-300">
          <AlertTriangle className="mt-0.5 h-3.5 w-3.5 shrink-0" />
          <span className="min-w-0 break-words">
            Provider 与分支状态读取失败，相关同步操作已停用：{maintenanceError}
          </span>
        </div>
      )}

      {isCodex &&
        !error &&
        codexSqliteStatus?.dual_detected &&
        (codexSqliteStatus.source === "auto_default_root" || codexSqliteStatus.source === "auto_nested") &&
        !dismissedDualSqliteNotice && (
          <div className="flex shrink-0 flex-wrap items-center gap-2 border-b border-amber-500/30 bg-amber-500/10 px-6 py-2 text-xs text-amber-900 dark:text-amber-200">
            <AlertTriangle className="h-3.5 w-3.5 shrink-0" />
            <span className="min-w-0 flex-1 break-words">
              检测到两份 <code>state_5.sqlite</code>，已自动使用{codexSqliteStatus.source === "auto_nested" ? " sqlite/ 子目录" : "根目录"}数据库。
              {codexSqliteStatus.candidates.length >= 2 && (
                <>
                  {" "}
                  （根目录：
                  {codexSqliteStatus.candidates.find((c) => !isNestedSqliteDir(c.dir))?.threads_count ?? "?"} 条 /{" "}
                  <code>sqlite/</code>：
                  {codexSqliteStatus.candidates.find((c) => isNestedSqliteDir(c.dir))?.threads_count ?? "?"} 条）
                </>
              )}
            </span>
            <div className="flex items-center gap-1.5">
              {codexSqliteStatus.candidates
                .filter((c) => !c.active)
                .map((c) => (
                  <Button
                    key={c.db_path}
                    size="sm"
                    variant="outline"
                    disabled={selectingSqliteDir}
                    onClick={() => void selectCodexSqliteDir(c.dir)}
                    className="h-6 px-2 text-[11px]"
                  >
                    改用 {isNestedSqliteDir(c.dir) ? "sqlite/" : "根目录"}
                  </Button>
                ))}
              {codexSqliteStatus.active_dir && (
                <Button
                  size="sm"
                  variant="outline"
                  disabled={selectingSqliteDir}
                  onClick={() => void selectCodexSqliteDir(codexSqliteStatus.active_dir!)}
                  className="h-6 px-2 text-[11px]"
                >
                  {codexSqliteStatus.source === "auto_nested" ? "固定 sqlite/" : "固定根目录"}
                </Button>
              )}
              <Button
                size="sm"
                variant="ghost"
                onClick={() => setDismissedDualSqliteNotice(true)}
                className="h-6 px-2 text-[11px]"
              >
                关闭提示
              </Button>
            </div>
          </div>
        )}

      {backupIndexError && (
        <div className="flex shrink-0 items-start gap-2 border-b border-amber-500/30 bg-amber-500/10 px-6 py-2 text-xs text-amber-800 dark:text-amber-300">
          <AlertTriangle className="mt-0.5 h-3.5 w-3.5 shrink-0" />
          <span className="min-w-0 break-words">部分备份索引读取失败：{backupIndexError}</span>
        </div>
      )}

      {isCodex && clonableCount > 0 && currentProvider && (
        <div className="flex shrink-0 items-center gap-2 border-b bg-blue-500/5 px-6 py-2 text-xs">
          <RotateCw className="h-3.5 w-3.5 text-blue-600" />
          <span className="text-foreground">
            有 <b>{clonableCount}</b> 条会话{providerMaintenanceLabel}
            {providerMaintenanceLabel !== "需要修复本地索引可见性" && (
              <>
                {" "}
                <code className="rounded bg-background px-1.5 py-0.5 font-mono">{currentProvider}</code>
              </>
            )}
          </span>
          <Button
            size="sm"
            variant="outline"
            disabled={cloning}
            onClick={onBatchClone}
            className="ml-auto h-7 gap-1.5"
          >
            <RotateCw className={cloning ? "h-3.5 w-3.5 animate-spin" : "h-3.5 w-3.5"} />
            {providerSyncProgress
              ? providerSyncProgress.total > 0
                ? `处理中 ${providerSyncProgress.completed}/${providerSyncProgress.total}`
                : "正在扫描…"
              : providerSyncState.batchActive
                ? "正在准备…"
              : "一键处理"}
          </Button>
        </div>
      )}

      {isCodex && showArchivedSessions && (
        <>
          {archiveLedgerError && (
            <div className="flex shrink-0 items-start gap-2 border-b border-amber-500/30 bg-amber-500/10 px-6 py-2 text-xs text-amber-800 dark:text-amber-300">
              <AlertTriangle className="mt-0.5 h-3.5 w-3.5 shrink-0" />
              <span className="min-w-0 break-words">
                归档来源读取失败，会话已全部归入"我的归档"分组：{archiveLedgerError}
              </span>
            </div>
          )}
          <div className="flex shrink-0 flex-wrap items-center gap-1.5 border-b bg-muted/20 px-6 py-2">
            <FilterTabs
              label="归档来源"
              value={originFilter}
              options={archiveOriginFilters.map((filter) => ({
                value: filter.key,
                label: filter.label,
              }))}
              onChange={setOriginFilter}
            />
          </div>
        </>
      )}

      <ScrollArea className="flex-1" viewportRef={sessionScrollRef}>
        {error && isCodex && codexSqliteStatus?.ambiguous && codexSqliteStatus.candidates.length > 0 ? (
          <div className="mx-auto my-12 max-w-xl px-6">
            <div className="space-y-4 rounded-lg border border-amber-500/40 bg-card p-6 shadow-sm">
              <div className="flex items-start gap-3">
                <AlertTriangle className="mt-0.5 h-5 w-5 shrink-0 text-amber-600 dark:text-amber-400" />
                <div className="space-y-1">
                  <h2 className="text-base font-semibold text-foreground">
                    检测到多个 Codex 数据库（state_5.sqlite）
                  </h2>
                  <p className="text-xs leading-relaxed text-muted-foreground">
                    当前无法自动判断哪一个是你正在使用的主库。请直接选择下面要读取的数据库（写入设置后仅在 CC Sessions 内生效，也可以在 Codex 的 <code>config.toml</code> 中设置 <code>sqlite_home</code>）。
                  </p>
                </div>
              </div>
              <div className="space-y-2">
                {codexSqliteStatus.candidates.map((candidate) => {
                  const isNested = isNestedSqliteDir(candidate.dir);
                  return (
                    <div
                      key={candidate.db_path}
                      className="flex items-center justify-between gap-3 rounded-md border bg-muted/20 p-3 text-xs"
                    >
                      <div className="min-w-0 flex-1 space-y-1">
                        <div className="flex items-center gap-2 font-medium text-foreground">
                          <span>{isNested ? "sqlite/ 子目录数据库" : "根目录数据库"}</span>
                          <span className="text-muted-foreground">
                            {candidate.threads_count !== null ? `${candidate.threads_count} 条会话` : "无法读取会话数"}
                          </span>
                          <span className="text-muted-foreground">
                            · 更新于 {candidate.modified_at > 0 ? absoluteTime(candidate.modified_at) : "—"}
                          </span>
                        </div>
                        <div className="truncate font-mono text-[11px] text-muted-foreground" title={candidate.db_path}>
                          {candidate.db_path}
                        </div>
                      </div>
                      <Button
                        size="sm"
                        disabled={selectingSqliteDir}
                        onClick={() => void selectCodexSqliteDir(candidate.dir)}
                      >
                        使用此数据库
                      </Button>
                    </div>
                  );
                })}
              </div>
              <div className="rounded border bg-muted/30 px-3 py-2 text-[11px] text-muted-foreground">
                {error}
              </div>
            </div>
          </div>
        ) : error ? (
          <EmptyState
            title="读取失败"
            description={error}
            icon={<MessageSquare className="h-10 w-10" />}
          />
        ) : loading && visibleSessions.length === 0 ? (
          <div className="flex h-[60vh] items-center justify-center">
            <Loader2 className="h-6 w-6 animate-spin text-muted-foreground" />
          </div>
        ) : visibleSessions.length === 0 ? (
          <EmptyState
            title={
              query
                ? "无匹配结果"
                : showSubagentSessions
                  ? isOpenCode || isAntigravity
                    ? "尚无子会话"
                    : "尚无子代理会话"
                  : "尚无会话"
            }
            description={
              query
                ? "尝试清除搜索或换个关键字"
                : showSubagentSessions
                  ? isOpenCode || isAntigravity
                    ? `${providerLabel(provider)} 产生子会话后会自动出现在此`
                    : "产生子代理后会自动出现在此"
                : provider === "codex"
                  ? "打开 Codex 后会自动出现在此"
                  : provider === "claude"
                    ? "打开 Claude Code 后会自动出现在此"
                    : provider === "cursor"
                      ? "在 Cursor 中创建会话后会自动出现在此"
                      : provider === "antigravity"
                        ? "使用 Antigravity CLI 或 Antigravity 创建会话后会自动出现在此"
                        : "在 OpenCode 中创建会话后会自动出现在此"
            }
            icon={<MessageSquare className="h-10 w-10" />}
          />
        ) : (
          <SessionList
            sessions={visibleSessions}
            scrollElementRef={sessionScrollRef}
            selectable
            backupIndex={backupIndex}
            overlay={overlay}
            currentProvider={currentProvider}
            syncingSessionIds={providerSyncState.sessionIds}
            syncActionsDisabled={providerSyncState.batchActive}
            duplicatingSessionIds={duplicatingSessionIds}
            archivedGrouping={
              isCodex && showArchivedSessions ? { ledgerBySession, originFilter } : undefined
            }
            onPreview={onPreview}
            onCopyResume={onCopyResume}
            onRevealCwd={onReveal}
            onArchiveToggle={supportsArchiveView ? onArchiveToggle : undefined}
            onBackup={onBackup}
            onDelete={isAntigravity ? undefined : onDelete}
            onClone={isCodex ? onCloneOne : undefined}
            onDuplicate={isCodex || provider === "claude" || provider === "opencode" ? onDuplicate : undefined}
            onOpenFamily={isCodex ? onOpenFamily : undefined}
            onOpenForkSource={isCodex ? onOpenForkSource : undefined}
            onExportMarkdown={setExportTarget}
            onConvert={isOpenCode ? undefined : setConvertTarget}
            onRename={setRenameTarget}
            onMoveCwd={isCursor || isAntigravity ? undefined : setMoveTarget}
            onSetArchiveOrigin={isCodex ? onSetArchiveOrigin : undefined}
          />
        )}
      </ScrollArea>

      <ContentSearchDialog
        open={contentSearchOpen}
        onOpenChange={setContentSearchOpen}
        provider={provider}
        codexDir={settings.codex_dir}
        claudeDir={settings.claude_dir}
        opencodeDir={settings.opencode_dir}
        cursorDir={settings.cursor_dir}
        antigravityDir={settings.antigravity_dir}
        antigravityAppDir={settings.antigravity_app_dir}
        showSubagentSessions={showSubagentSessions}
        showArchivedSessions={showArchivedSessions}
        rolloutPaths={contentSearchRolloutPaths}
        onOpenResult={(session, match: ContentSearchMatch, searchQuery) => {
          setPreviewJump({
            eventIndex: match.event_index,
            eventOffset: match.event_offset,
            eventKey: match.event_key,
            rawEvent: match.raw_event,
            query: searchQuery,
          });
          setContentSearchOpen(false);
          setPreview(session);
        }}
      />

      <PreviewDialog
        open={!!preview}
        onOpenChange={(v) => {
          if (!v) {
            setPreview(null);
            setPreviewJump(null);
          }
        }}
        session={preview}
        initialJump={previewJump}
        allSessions={allSessions}
        codexDir={settings.codex_dir}
        backupDir={settings.backup_dir}
        onForked={async () => {
          setPreview(null);
          await refresh({ afterMutation: true });
          await refreshOverlay(true);
        }}
        onEdited={async () => {
          await refresh({ afterMutation: true });
          await refreshOverlay(true);
        }}
      />

      <MarkdownExportDialog
        open={!!exportTarget}
        onOpenChange={(v) => !v && setExportTarget(null)}
        session={exportTarget}
      />

      <RenameSessionDialog
        open={!!renameTarget}
        onOpenChange={(v) => !v && setRenameTarget(null)}
        session={renameTarget}
        onSubmit={async (title) => {
          if (!settings || !renameTarget) return;
          try {
            const renamed = await api.renameSession({
              provider,
              codex_dir: settings.codex_dir,
              claude_dir: settings.claude_dir,
              opencode_dir: settings.opencode_dir,
              cursor_dir: settings.cursor_dir,
              antigravity_dir: settings.antigravity_dir,
              antigravity_app_dir: settings.antigravity_app_dir,
              id: renameTarget.id,
              rollout_path: renameTarget.rollout_path,
              title,
            });
            toast.success(renamed > 1 ? `已重命名（同步 ${renamed} 个分支）` : "已重命名");
            await refresh({ afterMutation: true });
          } catch (e: any) {
            toast.error("重命名失败：" + String(e?.message ?? e));
            throw e;
          }
        }}
      />

      <MoveSessionCwdDialog
        open={!!moveTarget}
        onOpenChange={(v) => !v && setMoveTarget(null)}
        session={moveTarget}
        existingProjects={existingProjects}
        onSubmit={async (targetCwd, preserveClaudePathCase) => {
          if (!settings || !moveTarget) return;
          try {
            const r = await api.moveSessionCwd({
              provider,
              codex_dir: settings.codex_dir,
              claude_dir: settings.claude_dir,
              opencode_dir: settings.opencode_dir,
              id: moveTarget.id,
              rollout_path: moveTarget.rollout_path,
              target_cwd: targetCwd,
              preserve_claude_path_case: preserveClaudePathCase,
            });
            toast.success(
              `已移动到新项目：${basename(r.new_cwd)}` +
              (provider === "codex" && r.threads_updated > 1
                ? `（同步 ${r.threads_updated} 个分支）`
                : provider === "opencode" && r.threads_updated > 1
                  ? `（包含 ${r.threads_updated - 1} 个子会话）`
                  : provider === "claude" && r.artifacts_moved > 1
                    ? `（移动 ${r.artifacts_moved} 项会话资产）`
                    : ""),
            );
            if (r.recovery_manifest) {
              toast.info("迁移源副本已保留", { description: `请确认原生会话已停止写入。恢复清单：${r.recovery_manifest}` });
            }
            if (r.desktop_restart_required) {
              toast.info("工作目录已更新，重启 Codex App 后刷新列表；Codex App 侧栏项目分组未同步");
            } else if (provider === "codex" && !r.desktop_project_synced) {
              toast.warning("工作目录已更新，但 Codex App 全局状态未初始化，侧栏项目分组未同步");
            }
            if (r.requires_project_open) {
              toast.info("首次在目标目录启动 OpenCode 时，会由 OpenCode 自动登记真实项目 ID");
            }
            await refresh({ afterMutation: true });
          } catch (e: any) {
            toast.error("移动失败：" + String(e?.message ?? e));
            throw e;
          }
        }}
      />

      <FamilyHistorySheet
        open={!!familySheetId}
        onOpenChange={(v) => !v && setFamilySheetId(null)}
        sessionId={familySheetId}
        codexDir={settings.codex_dir}
        currentProvider={currentProvider}
        onChanged={async () => {
          await refresh({ afterMutation: true });
          await refreshOverlay(true);
        }}
      />

      <ConvertSessionDialog
        target={convertTarget}
        onOpenChange={(v) => !v && setConvertTarget(null)}
        onDone={() => {
          void refresh({ afterMutation: true });
        }}
      />

      <BackupCreateDialog
        open={backupTargets.length > 0}
        onOpenChange={(v) => !v && setBackupTargets([])}
        provider={provider}
        sessions={backupTargets}
        onDone={(backupPath) => {
          clearSelection();
          void refresh({ afterMutation: true });
          const backupName = basename(backupPath);
          navigate(`/${provider}/backups/${encodeURIComponent(backupName)}`, {
            state: { path: backupPath },
          });
        }}
      />

      <DangerDialog
        open={deleteTargets.length > 0}
        onOpenChange={(v) => !v && setDeleteTargets([])}
        title={deleteTargets.length === 1 ? "删除会话" : `删除 ${deleteTargets.length} 条会话`}
        confirmText={deleteTargets.length === 1 ? "删除" : "全部删除"}
        onConfirm={async () => {
          if (!settings) return;
          const ids = deleteTargets.map((s) => s.id);
          const r = await api.deleteSessions(
            provider,
            settings.codex_dir,
            ids,
            settings.claude_dir,
            deleteTargets.map((session) => ({
              id: session.id,
              rollout_path: session.rollout_path,
            })),
            settings.opencode_dir,
            settings.cursor_dir,
          );
          const okCount = r.filter((x) => x.ok).length;
          const desktopRestartRequired = r.some(
            (x) => x.ok && x.desktop_restart_required,
          );
          const failed = r.filter((x) => !x.ok);
          const partiallyDeleted = failed.filter(deleteResultHasMutation);
          const rolloutMissing = r.filter((x) => x.ok && x.rollout_missing);
          const sharedPreserved = rolloutMissing.filter((x) => x.shared_data_preserved);
          const missingCleaned = rolloutMissing.filter((x) => !x.shared_data_preserved);
          clearSelection();
          await refreshAll(true);
          if (okCount > 0) toast.success(`已删除 ${okCount}/${r.length}`);
          if (desktopRestartRequired) {
            toast.warning("删除已完成，但 Codex App 列表尚未刷新", {
              description: DESKTOP_DELETE_RESTART_NOTICE,
            });
          }
          if (sharedPreserved.length) {
            toast.info(
              `${sharedPreserved.length} 个会话文件原本不存在，但同 ID 副本仍在，共享历史与附属数据已保留`,
            );
          }
          if (missingCleaned.length) {
            toast.info(
              provider === "codex"
                ? `${missingCleaned.length} 条会话文件原本不存在，数据库和索引残留已清理`
                : `${missingCleaned.length} 个会话文件原本不存在，会话级历史与附属残留已清理`,
            );
          }
          if (failed.length) {
            const details = failed
              .map((x) => x.error ?? x.id)
              .slice(0, 3)
              .join("\n");
            const partialNotice = partiallyDeleted.length > 0
              ? `${partiallyDeleted.length} 条已经删除了部分文件或索引；列表已按当前磁盘状态刷新。`
              : "";
            const desc = [partialNotice, details].filter(Boolean).join("\n");
            if (failed.length === r.length) {
              throw new Error(
                ["没有会话被完整删除。", desc || "列表已刷新，未发现已完成的删除。"]
                  .filter(Boolean)
                  .join("\n"),
              );
            }
            toast.error(`${failed.length} 条会话未删除干净`, { description: desc });
          }
        }}
      >
        <DeleteSummary targets={deleteTargets} provider={provider} overlay={overlay} />
      </DangerDialog>
    </>
  );
}

function isNestedSqliteDir(dir: string): boolean {
  const lower = dir.toLowerCase();
  return lower.endsWith("\\sqlite") || lower.endsWith("/sqlite");
}

function deleteResultHasMutation(result: DeleteResult): boolean {
  return result.rollout_deleted
    || result.sidecar_deleted
    || result.tasks_deleted
    || result.file_history_deleted
    || result.threads_rows_deleted > 0
    || result.logs_rows_deleted > 0
    || result.history_rows_deleted > 0;
}

function isExplicitHiddenRecordQuery(query: string): boolean {
  const q = query.trim().toLowerCase();
  return q.startsWith("id:") || q.startsWith("archived:");
}

function isProviderMaintenanceState(cloneState: string): boolean {
  return cloneState === "clonable" || cloneState === "resync";
}

function DeleteSummary({
  targets,
  provider,
  overlay,
}: {
  targets: SessionSummary[];
  provider: SessionProvider;
  overlay: Map<string, FamilyOverlay>;
}) {
  const totalBytes = targets.reduce((a, b) => a + b.rollout_bytes, 0);
  const familiesToDelete = new Map<string, number>();
  for (const target of targets) {
    const item = overlay.get(target.id);
    if (!item?.family_id || !item.is_active_branch) continue;
    familiesToDelete.set(
      item.family_id,
      Math.max(familiesToDelete.get(item.family_id) ?? 0, item.branch_count || 1),
    );
  }
  const totalFamilyBranches = Array.from(familiesToDelete.values()).reduce(
    (sum, count) => sum + count,
    0,
  );
  const scopedTargets = targets.filter((target) => {
    const familyId = overlay.get(target.id)?.family_id;
    return !familyId || !familiesToDelete.has(familyId);
  }).length;
  const deletesFamily = provider === "codex" && familiesToDelete.size > 0;
  return (
    <div className="min-w-0 max-w-full space-y-2 wrap-anywhere">
      <div className="min-w-0 whitespace-normal">
        {deletesFamily ? (
          <>
            删除 <b>{familiesToDelete.size}</b> 组会话及其全部 <b>{totalFamilyBranches}</b> 个历史分支
            {scopedTargets > 0 && <>，另含 <b>{scopedTargets}</b> 个所选会话或分支</>}。
          </>
        ) : (
          <>删除 <b>{targets.length}</b> 条会话及关联记录（{humanBytes(totalBytes)}）{provider === "cursor" ? "，包括子会话。" : "。"}</>
        )}
      </div>
      <div className="text-destructive">不可撤销，不会自动备份。</div>
      {provider === "cursor" && (
        <div className="text-amber-600 dark:text-amber-400">请先完全退出 Cursor。</div>
      )}
      {targets.length > 0 && (
        <ul className="max-h-36 min-w-0 max-w-full space-y-0.5 overflow-y-auto overflow-x-hidden rounded-md border bg-muted/30 p-2 text-xs">
          {targets.slice(0, 5).map((t) => {
            const label = sessionDisplayTitle(t.title, t.first_user_message);
            return (
              <li key={sessionIdentity(t)} className="grid min-w-0 grid-cols-[max-content_minmax(0,1fr)] items-center gap-2">
                <code className="shrink-0 font-mono text-[10px]">{t.id.slice(0, 8)}</code>
                <span className="min-w-0 truncate" title={label}>
                  {label}
                </span>
              </li>
            );
          })}
          {targets.length > 5 && (
            <li className="text-muted-foreground">…还有 {targets.length - 5} 条</li>
          )}
        </ul>
      )}
    </div>
  );
}
