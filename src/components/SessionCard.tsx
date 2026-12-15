import { memo } from "react";
import {
  Archive,
  ArrowLeftRight,
  Copy,
  Eye,
  FileText,
  FolderOpen,
  Folders,
  GitBranch,
  Inbox,
  Loader2,
  MoreHorizontal,
  Network,
  Pencil,
  RotateCw,
  ShieldCheck,
  Trash2,
  Undo2,
} from "lucide-react";
import { Checkbox } from "@/components/ui/checkbox";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Tooltip, TooltipContent, TooltipTrigger } from "@/components/ui/tooltip";
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuSeparator,
  DropdownMenuTrigger,
} from "@/components/ui/dropdown-menu";
import type {
  ArchiveOrigin,
  FamilyOverlay,
  SessionConversionOrigin,
  SessionSummary,
} from "@/lib/api";
import {
  absoluteTime,
  highlight,
  humanBytes,
  humanTokens,
  relativeTime,
  shortId,
} from "@/lib/format";
import { ArchiveOriginBadge } from "@/components/ArchiveOriginBadge";
import { antigravityParentId, antigravityStoreKind } from "@/lib/antigravity";
import { isSubagentSession } from "@/lib/sessionSource";
import { accentBadgeFor, providerLabel } from "@/lib/providerTheme";
import { sessionDisplayPreview, sessionDisplayTitle } from "@/lib/sessionText";
import { sessionActivitySeconds } from "@/lib/sessionActivity";
import { cn } from "@/lib/utils";

type Props = {
  s: SessionSummary;
  selected: boolean;
  selectable?: boolean;
  onToggleSelect: () => void;
  onPreview: (s: SessionSummary) => void;
  onCopyResume: (s: SessionSummary) => void;
  onRevealCwd: (s: SessionSummary) => void;
  onArchiveToggle?: (s: SessionSummary) => void;
  onBackup?: (s: SessionSummary) => void;
  onDelete?: (s: SessionSummary) => void;
  onClone?: (s: SessionSummary) => void;
  onDuplicate?: (s: SessionSummary) => void;
  onOpenFamily?: (s: SessionSummary) => void;
  onOpenForkSource?: (sourceId: string) => void;
  onExportMarkdown?: (s: SessionSummary) => void;
  onConvert?: (s: SessionSummary) => void;
  onRename?: (s: SessionSummary) => void;
  onMoveCwd?: (s: SessionSummary) => void;
  onSetArchiveOrigin?: (s: SessionSummary, origin: ArchiveOrigin) => Promise<void> | void;
  query?: string;
  showProject?: boolean;
  showProviderBadge?: boolean;
  overlay?: FamilyOverlay;
  currentProvider?: string | null;
  syncing?: boolean;
  syncDisabled?: boolean;
  duplicating?: boolean;
};

export const SessionCard = memo(function SessionCard({
  s,
  selected,
  selectable = true,
  onToggleSelect,
  onPreview,
  onCopyResume,
  onRevealCwd,
  onArchiveToggle,
  onBackup,
  onDelete,
  onClone,
  onDuplicate,
  onOpenFamily,
  onOpenForkSource,
  onExportMarkdown,
  onConvert,
  onRename,
  onMoveCwd,
  onSetArchiveOrigin,
  query = "",
  showProject = true,
  showProviderBadge = false,
  overlay,
  currentProvider,
  syncing = false,
  syncDisabled = false,
  duplicating = false,
}: Props) {
  const displayTitle = sessionDisplayTitle(s.title, s.first_user_message);
  const activityTime = sessionActivitySeconds(s);
  const timeLabel = s.provider === "codex" ? "最近活动" : "更新";
  const displayFirstUserMessage = sessionDisplayPreview(s.first_user_message);
  const syncAction = syncActionLabel(overlay?.clone_state, currentProvider);
  const syncBlocked = syncing || syncDisabled;
  const isSubagent = isSubagentSession(s, overlay);
  const subagent = subagentLabel(s, isSubagent);
  const agStoreKind = !isSubagent ? antigravityStoreKind(s) : null;
  const forkSourceId = overlay?.forked_from_id;
  const forkCount = overlay?.fork_count ?? 0;
  const isUsableCurrentProviderBranch =
    !s.archived && overlay?.clone_state === "matches";
  const requiresActivation = Boolean(
    overlay?.family_id && !overlay.is_active_branch && !isUsableCurrentProviderBranch,
  );
  const canCopyResume =
    !(s.provider === "claude" && isSubagent) &&
    (s.provider !== "antigravity" || Boolean(s.resume_command?.trim())) &&
    !requiresActivation;

  return (
    <div
      className={cn(
        "group relative w-full min-w-0 overflow-hidden rounded-lg border border-border/60 bg-card text-card-foreground shadow-[0_1px_2px_rgb(0_0_0/0.03)] transition-all duration-200",
        "before:pointer-events-none before:absolute before:bottom-3 before:left-0 before:top-3 before:w-[3px] before:rounded-r-full before:bg-emerald-500 before:opacity-0 before:transition-opacity before:duration-200",
        "hover:-translate-y-px hover:border-foreground/15 hover:shadow-[0_3px_10px_-3px_rgb(0_0_0/0.09)] motion-reduce:transition-none motion-reduce:hover:translate-y-0",
        s.archived && "opacity-60",
        selected &&
          "border-emerald-500/45 bg-emerald-500/[0.035] before:opacity-100 dark:border-emerald-500/35 dark:bg-emerald-500/[0.07]",
      )}
    >
      <div
        className={cn(
          "min-w-0 p-4",
          selectable ? "grid grid-cols-[auto_minmax(0,1fr)] gap-x-3" : "block",
        )}
      >
        {selectable && (
          <Checkbox
            checked={selected}
            onCheckedChange={onToggleSelect}
            className="mt-0.5"
            aria-label="选择会话"
          />
        )}

        <div className="min-w-0 flex-1">
          {/* 标题 + 最近活动时间 */}
          <div className="flex min-w-0 items-start gap-3">
            <button
              type="button"
              onClick={() => onPreview(s)}
              className="line-clamp-1 min-w-0 flex-1 rounded-sm text-left text-sm font-semibold leading-snug wrap-anywhere transition-colors hover:text-primary focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
              title={displayTitle}
            >
              <Hl text={displayTitle} q={query} />
            </button>
            <Tooltip>
              <TooltipTrigger asChild>
                <span
                  className="shrink-0 cursor-default whitespace-nowrap text-[11.5px] tabular-nums text-muted-foreground"
                  aria-label={`${timeLabel} ${absoluteTime(activityTime)}`}
                >
                  {relativeTime(activityTime)}
                </span>
              </TooltipTrigger>
              <TooltipContent align="end">
                <div>{timeLabel} {absoluteTime(activityTime)}</div>
                {s.provider === "codex" && Math.floor(activityTime) !== s.updated_at && (
                  <div>记录更新 {absoluteTime(s.updated_at)}</div>
                )}
              </TooltipContent>
            </Tooltip>
          </div>

          {/* 元信息：项目名（可选） + id + 模型 + 状态徽章 */}
          <div className="mt-1.5 flex min-w-0 flex-wrap items-center gap-x-1.5 gap-y-1 text-[11.5px]">
            {showProject && (
              <>
                <span
                  className="min-w-0 cursor-default truncate font-medium text-foreground/70"
                  title={s.cwd}
                >
                  <Hl text={s.cwd_display || s.cwd} q={query} />
                </span>
                <MetaDot />
              </>
            )}
            <span className="shrink-0 font-mono text-[11px] text-muted-foreground">{shortId(s.id)}</span>
            {s.model && (
              <Badge
                variant="secondary"
                className="h-5 max-w-44 truncate px-1.5 text-[11px] font-normal text-muted-foreground"
              >
                {s.model}
                {s.reasoning_effort ? ` · ${s.reasoning_effort}` : ""}
              </Badge>
            )}
            {s.archived && (
              <Badge variant="outline" className="h-5 px-1.5 text-[11px] font-normal">
                已归档
              </Badge>
            )}
            {s.archived && (
              <ArchiveOriginBadge
                origin={overlay?.archive_origin ?? null}
                onSetOrigin={onSetArchiveOrigin ? (origin) => onSetArchiveOrigin(s, origin) : undefined}
              />
            )}
            {showProviderBadge && <ProviderBadge provider={s.provider} />}
            {agStoreKind && (
              <Badge
                variant="outline"
                className="h-5 px-1.5 text-[11px] font-normal text-muted-foreground"
              >
                {agStoreKind === "cli" ? "CLI" : "桌面端"}
              </Badge>
            )}
            {s.conversion_origin && <ConversionOriginBadge origin={s.conversion_origin} />}
            {forkSourceId && (
              <Tooltip>
                <TooltipTrigger asChild>
                  <button
                    type="button"
                    aria-label={`查看源会话 ${forkSourceId}`}
                    disabled={!onOpenForkSource}
                    onClick={(event) => {
                      event.stopPropagation();
                      onOpenForkSource?.(forkSourceId);
                    }}
                    className="inline-flex h-5 items-center gap-1 rounded-md border border-blue-500/30 bg-blue-500/5 px-1.5 text-[11px] font-medium text-blue-600 transition-colors hover:bg-blue-500/15 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring disabled:cursor-default dark:text-blue-400"
                  >
                    <GitBranch className="h-3 w-3" />
                    Fork · 来自 <span className="font-mono">{shortId(forkSourceId)}</span>
                  </button>
                </TooltipTrigger>
                <TooltipContent className="space-y-1">
                  <div>点击查看源会话</div>
                  <div className="font-mono text-[11px]">{forkSourceId}</div>
                </TooltipContent>
              </Tooltip>
            )}
            {forkCount > 0 && (
              <Badge variant="outline" className="h-5 px-1.5 text-[11px] font-normal text-muted-foreground">
                已派生 {forkCount} 个 Fork
              </Badge>
            )}
            {overlay?.provider && (
              <Tooltip>
                <TooltipTrigger asChild>
                  <Badge
                    variant="outline"
                    className={
                      overlay.clone_state === "matches"
                        ? "h-5 border-emerald-500/30 px-1.5 text-[11px] font-normal text-emerald-600"
                        : "h-5 px-1.5 text-[11px] font-normal text-muted-foreground"
                    }
                  >
                    {overlay.provider}
                  </Badge>
                </TooltipTrigger>
                <TooltipContent>
                  模型服务商：{overlay.provider}
                  {currentProvider && overlay.provider !== currentProvider
                    ? ` · 当前配置：${currentProvider}`
                    : ""}
                </TooltipContent>
              </Tooltip>
            )}
            {overlay && overlay.branch_count > 1 && (
              <Tooltip>
                <TooltipTrigger asChild>
                  <Badge
                    variant="outline"
                    className="h-5 cursor-pointer gap-1 px-1.5 text-[11px] font-normal"
                    onClick={(e) => {
                      e.stopPropagation();
                      onOpenFamily?.(s);
                    }}
                  >
                    <GitBranch className="h-3 w-3" />
                    {overlay.branch_count} 分支
                  </Badge>
                </TooltipTrigger>
                <TooltipContent>
                  共 {overlay.branch_count} 个分支
                  {overlay.is_active_branch
                    ? `（含 ${overlay.branch_count - 1} 个未在列表显示的历史分支）`
                    : ""}
                  ，点击查看 / 切换 / 恢复
                </TooltipContent>
              </Tooltip>
            )}
            {subagent && (
              <Tooltip>
                <TooltipTrigger asChild>
                  <Badge
                    variant="outline"
                    className="h-5 gap-1 border-violet-500/30 px-1.5 text-[11px] font-normal text-violet-600"
                  >
                    <Network className="h-3 w-3" />
                    {subagent.label}
                  </Badge>
                </TooltipTrigger>
                <TooltipContent>{subagent.title}</TooltipContent>
              </Tooltip>
            )}
            {syncAction && (
              <Tooltip>
                <TooltipTrigger asChild>
                  <Badge
                    variant="outline"
                    aria-disabled={syncBlocked}
                    className={cn(
                      "h-5 gap-1 border-blue-500/40 px-1.5 text-[11px] font-normal text-blue-600",
                      syncBlocked
                        ? "cursor-not-allowed opacity-60"
                        : "cursor-pointer hover:bg-blue-500/10",
                    )}
                    onClick={(e) => {
                      e.stopPropagation();
                      if (syncBlocked) return;
                      onClone?.(s);
                    }}
                  >
                    <RotateCw className={cn("h-3 w-3", syncing && "animate-spin")} />
                    {syncing ? "同步中…" : syncAction}
                  </Badge>
                </TooltipTrigger>
                <TooltipContent>
                  {overlay?.clone_state === "resync"
                    ? "点击修复此会话的本地索引记录"
                    : `点击原地迁移到 ${currentProvider}（自动备份，保留会话 ID）`}
                </TooltipContent>
              </Tooltip>
            )}
            {s.has_backup && (
              <Tooltip>
                <TooltipTrigger asChild>
                  <ShieldCheck className="h-3.5 w-3.5 shrink-0 text-emerald-500" />
                </TooltipTrigger>
                <TooltipContent>已有备份</TooltipContent>
              </Tooltip>
            )}
          </div>

          {/* 首条用户消息预览 */}
          {displayFirstUserMessage && (
            <p className="mt-1.5 line-clamp-2 min-w-0 wrap-anywhere text-[13px] leading-relaxed text-muted-foreground">
              <Hl text={displayFirstUserMessage} q={query} />
            </p>
          )}

          {/* 底部：操作按钮 + 体积信息 */}
          <div className="mt-2.5 flex min-w-0 flex-wrap items-center justify-between gap-x-3 gap-y-1.5">
            <div className="flex min-w-0 flex-wrap items-center gap-1">
              <Button
                variant="outline"
                size="sm"
                onClick={() => onPreview(s)}
                className="h-7 gap-1.5 border-border/60 px-2.5 shadow-none hover:bg-muted/50"
              >
                <Eye className="h-3.5 w-3.5" />
                预览
              </Button>
              {canCopyResume && (
                <Button
                  variant="ghost"
                  size="sm"
                  onClick={() => onCopyResume(s)}
                  title={s.resume_command || "复制续聊命令"}
                  className="h-7 gap-1.5 px-2.5 font-normal text-muted-foreground hover:text-foreground"
                >
                  <Copy className="h-3.5 w-3.5" />
                  复制续聊
                </Button>
              )}
              {requiresActivation && (
                <Button
                  variant="ghost"
                  size="sm"
                  onClick={() => onOpenFamily?.(s)}
                  className="h-7 gap-1.5 px-2.5 font-normal text-muted-foreground hover:text-foreground"
                >
                  <GitBranch className="h-3.5 w-3.5" />
                  先设为当前
                </Button>
              )}
              {onRename && (
                <Button
                  variant="ghost"
                  size="sm"
                  onClick={() => onRename(s)}
                  className="h-7 gap-1.5 px-2.5 font-normal text-muted-foreground hover:text-foreground"
                >
                  <Pencil className="h-3.5 w-3.5" />
                  重命名
                </Button>
              )}
              {onDuplicate && !(s.provider === "claude" && isSubagent) && (
                <Button
                  variant="ghost"
                  size="sm"
                  disabled={duplicating}
                  onClick={() => onDuplicate(s)}
                  className="h-7 gap-1.5 px-2.5 font-normal text-muted-foreground hover:text-foreground"
                >
                  {duplicating ? (
                    <Loader2 className="h-3.5 w-3.5 animate-spin" />
                  ) : (
                    <GitBranch className="h-3.5 w-3.5" />
                  )}
                  {s.provider === "claude" || s.provider === "opencode"
                    ? (duplicating ? "复制中…" : "复制会话")
                    : (duplicating ? "Fork 中…" : "完整 Fork")}
                </Button>
              )}
            </div>

            <div className="ml-auto flex shrink-0 items-center gap-1.5 font-mono text-[11px] tabular-nums text-muted-foreground">
              {s.provider === "antigravity" && s.logs_count > 0 && (
                <span className="whitespace-nowrap">{s.logs_count} 步</span>
              )}
              {s.provider === "antigravity" && s.logs_count > 0 && (s.tokens_used > 0 || s.rollout_bytes > 0) && (
                <MetaDot />
              )}
              {s.tokens_used > 0 && (
                <span className="whitespace-nowrap">{humanTokens(s.tokens_used)} tok</span>
              )}
              {s.tokens_used > 0 && s.rollout_bytes > 0 && <MetaDot />}
              {/* 体积为 0 表示还没算出来（Cursor 的会话体积按需补算），显示"0 B"会让人误以为会话是空的。 */}
              {s.rollout_bytes > 0 && (
                <span className="whitespace-nowrap">{humanBytes(s.rollout_bytes)}</span>
              )}

              <DropdownMenu>
                <DropdownMenuTrigger asChild>
                  <Button
                    variant="ghost"
                    size="icon"
                    aria-label="更多操作"
                    title="更多操作"
                    className="ml-0.5 h-7 w-7 text-muted-foreground hover:text-foreground"
                  >
                    <MoreHorizontal className="h-4 w-4" />
                  </Button>
                </DropdownMenuTrigger>
                <DropdownMenuContent align="end">
                  <DropdownMenuItem onClick={() => onRevealCwd(s)}>
                    <FolderOpen className="h-4 w-4" />
                    打开项目目录
                  </DropdownMenuItem>
                  {onMoveCwd && (
                    <DropdownMenuItem onClick={() => onMoveCwd(s)}>
                      <Folders className="h-4 w-4" />
                      移动会话目录
                    </DropdownMenuItem>
                  )}
                  {onBackup && (
                    <DropdownMenuItem onClick={() => onBackup(s)}>
                      <Archive className="h-4 w-4" />
                      单条备份
                    </DropdownMenuItem>
                  )}
                  {onExportMarkdown && (
                    <DropdownMenuItem onClick={() => onExportMarkdown(s)}>
                      <FileText className="h-4 w-4" />
                      导出为 Markdown
                    </DropdownMenuItem>
                  )}
                  {onConvert && !isSubagent && (
                    <DropdownMenuItem onClick={() => onConvert(s)}>
                      <ArrowLeftRight className="h-4 w-4" />
                      {convertMenuLabel(s.provider)}
                    </DropdownMenuItem>
                  )}
                  {onOpenFamily && (
                    <DropdownMenuItem onClick={() => onOpenFamily(s)}>
                      <Network className="h-4 w-4" />
                      查看分支
                    </DropdownMenuItem>
                  )}
                  {onClone && syncAction && (
                    <DropdownMenuItem disabled={syncBlocked} onClick={() => onClone(s)}>
                      <RotateCw className={cn("h-4 w-4", syncing && "animate-spin")} />
                      {syncing ? "同步中…" : syncAction}
                    </DropdownMenuItem>
                  )}
                  {onArchiveToggle && (
                    <DropdownMenuItem onClick={() => onArchiveToggle(s)}>
                      {s.archived ? <Undo2 className="h-4 w-4" /> : <Inbox className="h-4 w-4" />}
                      {s.archived ? "取消归档" : "归档"}
                    </DropdownMenuItem>
                  )}
                  {onDelete && (
                    <>
                      <DropdownMenuSeparator />
                      <DropdownMenuItem
                        onClick={() => onDelete(s)}
                        className="text-destructive focus:text-destructive"
                      >
                        <Trash2 className="h-4 w-4" />
                        删除会话
                      </DropdownMenuItem>
                    </>
                  )}
                </DropdownMenuContent>
              </DropdownMenu>
            </div>
          </div>
        </div>
      </div>
    </div>
  );
});

function MetaDot() {
  return (
    <span
      aria-hidden="true"
      className="inline-block h-1 w-1 shrink-0 rounded-full bg-muted-foreground/35"
    />
  );
}

function Hl({ text, q }: { text: string; q: string }) {
  const parts = highlight(text, q);
  return (
    <>
      {parts.map((p, i) => (p.hit ? <mark key={i}>{p.t}</mark> : <span key={i}>{p.t}</span>))}
    </>
  );
}

function syncActionLabel(cloneState: string | undefined, currentProvider: string | null | undefined): string {
  if (cloneState === "resync") return "修复本地索引";
  if (cloneState === "clonable" && currentProvider) return `迁移到 ${currentProvider}`;
  return "";
}

function ProviderBadge({ provider }: { provider: string }) {
  const presentation = providerPresentation(provider);
  return (
    <Badge
      variant="outline"
      aria-label={`当前会话格式：${presentation.label}`}
      className={cn("h-5 px-1.5 text-[11px] font-normal", presentation.className)}
    >
      {presentation.label}
    </Badge>
  );
}

function ConversionOriginBadge({ origin }: { origin: SessionConversionOrigin }) {
  const source = providerPresentation(origin.source_provider);
  const mode =
    origin.conversion_mode === "native"
      ? "原生模式"
      : origin.conversion_mode === "simple"
        ? "简洁模式"
        : "转换模式未知";
  return (
    <Tooltip>
      <TooltipTrigger asChild>
        <Badge
          variant="outline"
          aria-label={`转换来源：${source.label}`}
          className={cn("h-5 gap-1 px-1.5 text-[11px] font-normal", source.className)}
        >
          <ArrowLeftRight className="h-3 w-3" />
          来自 {source.label}
        </Badge>
      </TooltipTrigger>
      <TooltipContent className="max-w-80 space-y-1">
        <div>由 CC Sessions 从 {source.label} 会话转换 · {mode}</div>
        <div className="font-mono text-[11px] opacity-80">原会话 {origin.source_id}</div>
        <div className="text-[11px] opacity-70">转换于 {formatConversionTime(origin.converted_at)}</div>
      </TooltipContent>
    </Tooltip>
  );
}

function providerPresentation(provider: string): { label: string; className: string } {
  return accentBadgeFor(provider);
}

function formatConversionTime(value: string): string {
  const timestamp = Date.parse(value);
  if (!Number.isFinite(timestamp)) return value;
  return new Date(timestamp).toLocaleString(undefined, { hour12: false });
}

function convertMenuLabel(provider: SessionSummary["provider"]): string {
  if (provider === "codex") return "转换为 Claude 会话";
  if (provider === "claude") return "转换为 Codex 会话";
  return "转换为其他 Agent 会话";
}

function subagentLabel(
  s: SessionSummary,
  isSubagent: boolean,
): { label: string; title: string } | null {
  if (!isSubagent) {
    return null;
  }
  const openCodeParent = s.provider === "opencode" && s.source?.trim().match(/^parent\s*:\s*(.+)$/i);
  if (openCodeParent) {
    return {
      label: "子会话",
      title: `OpenCode 子会话 · 父会话 ${openCodeParent[1]}`,
    };
  }
  const antigravityParent = s.provider === "antigravity" ? antigravityParentId(s.source) : null;
  if (antigravityParent) {
    const nickname = s.agent_nickname?.trim();
    return {
      label: nickname ? `子会话 · ${nickname}` : "子会话",
      title: nickname
        ? `Antigravity 子会话（${nickname}）· 父会话 ${antigravityParent}`
        : `Antigravity 子会话 · 父会话 ${antigravityParent}`,
    };
  }
  const role = s.agent_role?.trim();
  const nickname = s.agent_nickname?.trim();
  const agentLabel = providerLabel(s.provider);
  return {
    label: role ? `子代理 · ${role}` : "子代理",
    title: nickname
      ? `${agentLabel} 子代理线程：${nickname}${role ? `（${role}）` : ""}`
      : role
        ? `${agentLabel} 子代理线程：${role}`
        : `${agentLabel} 子代理线程`,
  };
}
