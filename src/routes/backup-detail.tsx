import { useEffect, useMemo, useRef, useState } from "react";
import { useLocation, useNavigate, useParams } from "react-router-dom";
import { AlertTriangle, ArrowLeft, Copy, Eye, Loader2, RotateCcw, ShieldCheck } from "lucide-react";
import { toast } from "sonner";

import { TopBar } from "@/components/TopBar";
import { Card, CardContent } from "@/components/ui/card";
import { Button } from "@/components/ui/button";
import { Badge } from "@/components/ui/badge";
import { Checkbox } from "@/components/ui/checkbox";
import { ScrollArea } from "@/components/ui/scroll-area";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog";
import { PreviewDialog } from "@/components/PreviewDialog";
import { EmptyState } from "@/components/EmptyState";
import {
  RadioGroup,
  RadioGroupItem,
} from "@/components/ui/radio-group";
import { Label } from "@/components/ui/label";
import {
  api,
  type BackupDetail,
  type ManifestSession,
  type SessionProvider,
  type SessionSummary,
} from "@/lib/api";
import { useSettings } from "@/stores/settings";
import { humanBytes, humanTokens, relativeTime } from "@/lib/format";
import { accentBadgeFor } from "@/lib/providerTheme";
import { basename } from "@/lib/cwd";
import { cn } from "@/lib/utils";

type RequestScope = {
  backupDir: string;
  backupPath: string;
  reloadKey: number;
};

type LoadState = RequestScope & {
  detail: BackupDetail | null;
  loading: boolean;
  error: string | null;
};

type VerifyResult = Record<string, "ok" | "fail" | "missing">;

type VerificationState = RequestScope & {
  result: VerifyResult;
};

export default function BackupDetailRoute({ provider = "codex" }: { provider?: SessionProvider }) {
  const { name } = useParams();
  const loc = useLocation();
  const nav = useNavigate();
  const settings = useSettings((s) => s.settings);
  const [reloadKey, setReloadKey] = useState(0);
  const [loadState, setLoadState] = useState<LoadState | null>(null);
  const [verification, setVerification] = useState<VerificationState | null>(null);
  const loadGeneration = useRef(0);
  const verifyGeneration = useRef(0);
  const [preview, setPreview] = useState<{ session: SessionSummary; rollout: string } | null>(null);
  const [restoreTarget, setRestoreTarget] = useState<ManifestSession | null>(null);
  const [selectedRestoreKeys, setSelectedRestoreKeys] = useState<Set<string>>(new Set());
  const [restoreSelectionOpen, setRestoreSelectionOpen] = useState(false);
  const [overwrite, setOverwrite] = useState<"skip" | "overwrite">("skip");
  const [restoring, setRestoring] = useState(false);

  const backupPath = useMemo(() => {
    const fromState = (loc.state as any)?.path as string | undefined;
    if (fromState) return fromState;
    if (!settings?.backup_dir || !name) return undefined;
    return joinPath(settings.backup_dir, name);
  }, [loc.state, name, settings?.backup_dir]);

  const currentScope: RequestScope | null = backupPath && settings?.backup_dir
    ? { backupDir: settings.backup_dir, backupPath, reloadKey }
    : null;
  const currentScopeRef = useRef<RequestScope | null>(currentScope);
  currentScopeRef.current = currentScope;

  const visibleLoadState = loadState && sameRequestScope(loadState, currentScope)
    ? loadState
    : null;
  const detail = visibleLoadState?.detail ?? null;
  const loading = currentScope !== null && (visibleLoadState?.loading ?? true);
  const loadError = visibleLoadState?.error ?? null;
  const verifyResult = verification && sameRequestScope(verification, currentScope)
    ? verification.result
    : null;

  useEffect(() => {
    const requestScope = currentScopeRef.current;
    const generation = ++loadGeneration.current;
    ++verifyGeneration.current;
    setVerification(null);
    setSelectedRestoreKeys(new Set());
    setRestoreSelectionOpen(false);
    setRestoreTarget(null);

    if (!requestScope) {
      setLoadState(null);
      return;
    }

    setLoadState({ ...requestScope, detail: null, loading: true, error: null });
    void api.openBackup(requestScope.backupDir, requestScope.backupPath)
      .then((next) => {
        if (!isCurrentRequest(loadGeneration, generation, currentScopeRef, requestScope)) return;
        setLoadState({ ...requestScope, detail: next, loading: false, error: null });
      })
      .catch((error) => {
        if (!isCurrentRequest(loadGeneration, generation, currentScopeRef, requestScope)) return;
        setLoadState({
          ...requestScope,
          detail: null,
          loading: false,
          error: String((error as Error)?.message ?? error),
        });
      });

    return () => {
      if (loadGeneration.current === generation) ++loadGeneration.current;
      ++verifyGeneration.current;
    };
  }, [backupPath, reloadKey, settings?.backup_dir]);

  const items = useMemo(() => detail?.manifest.sessions ?? [], [detail]);
  const selectedItems = useMemo(
    () => items.filter((item) => selectedRestoreKeys.has(manifestSessionIdentity(item))),
    [items, selectedRestoreKeys],
  );
  const allItemsSelected =
    items.length > 0 && items.every((item) => selectedRestoreKeys.has(manifestSessionIdentity(item)));
  const someItemsSelected =
    !allItemsSelected && items.some((item) => selectedRestoreKeys.has(manifestSessionIdentity(item)));
  const toggleAllItems = () => {
    setSelectedRestoreKeys(
      allItemsSelected ? new Set() : new Set(items.map((item) => manifestSessionIdentity(item))),
    );
  };
  const toggleRestoreItem = (item: ManifestSession) => {
    const identity = manifestSessionIdentity(item);
    setSelectedRestoreKeys((current) => {
      const next = new Set(current);
      if (next.has(identity)) next.delete(identity);
      else next.add(identity);
      return next;
    });
  };

  const onVerify = async () => {
    const requestScope = currentScopeRef.current;
    if (!requestScope) return;
    const generation = ++verifyGeneration.current;
    setVerification(null);

    try {
      const r = await api.verifyBackup(requestScope.backupDir, requestScope.backupPath);
      if (!isCurrentRequest(verifyGeneration, generation, currentScopeRef, requestScope)) return;

      const map: VerifyResult = {};
      for (const [index, it] of r.items.entries()) {
        const manifestItem = detail?.manifest.sessions[index];
        if (!manifestItem) continue;
        map[manifestSessionIdentity(manifestItem)] = it.missing ? "missing" : it.ok ? "ok" : "fail";
      }
      setVerification({ ...requestScope, result: map });
      if (r.all_ok) toast.success("校验通过");
      else toast.warning("存在损坏或缺失项，请查看标记");
    } catch (error) {
      if (!isCurrentRequest(verifyGeneration, generation, currentScopeRef, requestScope)) return;
      toast.error("校验失败：" + String((error as Error)?.message ?? error));
    }
  };

  if (!backupPath) {
    return (
      <>
        <TopBar title="备份详情" stats={name} showListTools={false} />
        <EmptyState title="缺少备份路径" description="请从备份列表进入" />
      </>
    );
  }

  return (
    <>
      <TopBar title="备份详情" stats={name} showListTools={false} />
      <ScrollArea className="flex-1" viewportClassName="[&>div]:!block">
      <div className="space-y-4 p-6">
        <div className="flex items-center gap-2">
          <Button variant="ghost" size="sm" onClick={() => nav(`/${provider}/backups`)} className="gap-1.5">
            <ArrowLeft className="h-4 w-4" />
            返回
          </Button>
          <ShieldCheck className="h-4 w-4 text-emerald-500" />
          <div className="text-sm font-semibold">{name}</div>
          {detail && (
            <Badge variant="secondary" className="h-5 font-normal">
              {detail.manifest.sessions.length} 条
            </Badge>
          )}
          <Button variant="outline" size="sm" onClick={onVerify} className="ml-auto">
            校验完整性
          </Button>
        </div>

        {loading ? (
          <EmptyState title="加载中…" />
        ) : loadError ? (
          <EmptyState
            title="读取备份详情失败"
            description={loadError}
            action={
              <Button variant="outline" onClick={() => setReloadKey((value) => value + 1)}>
                重试
              </Button>
            }
          />
        ) : items.length === 0 ? (
          <EmptyState title="备份为空" />
        ) : (
          <div className="space-y-3">
            <div className="flex flex-wrap items-center gap-2 rounded-lg border bg-muted/25 px-3 py-2.5">
              <Checkbox
                checked={allItemsSelected ? true : someItemsSelected ? "indeterminate" : false}
                onCheckedChange={toggleAllItems}
                aria-label="全选备份中的会话"
              />
              <button
                type="button"
                onClick={toggleAllItems}
                className="text-xs text-muted-foreground hover:text-foreground"
              >
                {allItemsSelected ? "取消全选" : "全选"}
              </button>
              <span className="text-xs text-muted-foreground">
                已选 {selectedItems.length}/{items.length}
              </span>
              <Button
                size="sm"
                className="ml-auto gap-1.5"
                disabled={selectedItems.length === 0}
                onClick={() => {
                  setOverwrite("skip");
                  setRestoreSelectionOpen(true);
                }}
              >
                <RotateCcw className="h-3.5 w-3.5" />
                还原所选（{selectedItems.length}）
              </Button>
            </div>
            {items.map((s) => {
              const itemProvider = manifestSessionProvider(s, detail?.manifest.provider, provider);
              const providerBadge = accentBadgeFor(itemProvider);
              const sess = toSessionSummary(s, backupPath, itemProvider);
              const identity = manifestSessionIdentity(s);
              const v = verifyResult?.[identity];
              return (
                <Card
                  key={identity}
                  className="p-0 shadow-sm transition-all hover:shadow-md"
                >
                  <CardContent className="flex items-center gap-4 p-4">
                    <Checkbox
                      checked={selectedRestoreKeys.has(identity)}
                      onCheckedChange={() => toggleRestoreItem(s)}
                      aria-label={`选择会话 ${s.id}`}
                    />
                    <div className="min-w-0 flex-1 space-y-1.5">
                      <div className="flex flex-wrap items-center gap-2 text-xs text-muted-foreground">
                        <span className="font-mono">{s.id.slice(0, 8)}</span>
                        {s.model && (
                          <Badge variant="secondary" className="h-5 px-1.5 font-normal">
                            {s.model}
                          </Badge>
                        )}
                        <Badge variant="outline" className={cn("h-5 px-1.5 font-normal", providerBadge.className)}>
                          {providerBadge.label}
                        </Badge>
                        <Badge variant="outline" className="h-5 px-1.5 font-normal">
                          {basename(s.cwd)}
                        </Badge>
                        {v === "ok" && (
                          <Badge
                            variant="outline"
                            className="h-5 border-emerald-500/40 bg-emerald-500/10 px-1.5 font-normal text-emerald-600 dark:text-emerald-400"
                          >
                            校验通过
                          </Badge>
                        )}
                        {v === "fail" && (
                          <Badge variant="destructive" className="h-5 px-1.5 font-normal">
                            损坏
                          </Badge>
                        )}
                        {v === "missing" && (
                          <Badge variant="destructive" className="h-5 px-1.5 font-normal">
                            缺失
                          </Badge>
                        )}
                      </div>
                      <div className="truncate text-sm font-semibold" title={s.title || "(无标题)"}>
                        {s.title || "(无标题)"}
                      </div>
                      <div className="text-xs text-muted-foreground">
                        {relativeTime(s.updated_at)} · {humanBytes(s.bytes_rollout)} ·{" "}
                        {humanTokens(s.tokens_used)} token · {s.logs_count} 条日志
                      </div>
                    </div>
                    <div className="flex shrink-0 items-center gap-1.5">
                      <Button
                        variant="outline"
                        size="sm"
                        className="gap-1.5"
                        disabled={itemProvider === "opencode"}
                        title={itemProvider === "opencode" ? "OpenCode 备份是数据库快照，请还原后预览" : undefined}
                        onClick={() =>
                          setPreview({
                            session: sess,
                            rollout: rolloutAbs(backupPath, s.rollout_relpath || s.source_relpath || ""),
                          })
                        }
                      >
                        <Eye className="h-3.5 w-3.5" />
                        预览
                      </Button>
                      {sess.resume_command && (
                        <Button
                          variant="ghost"
                          size="sm"
                          className="gap-1.5"
                          onClick={async () => {
                            try {
                              const text = await api.copyResumeCommand(itemProvider, s.id, s.cwd);
                              toast.success("已复制：" + text);
                            } catch (e: any) {
                              toast.error("复制失败：" + String(e?.message ?? e));
                            }
                          }}
                        >
                          <Copy className="h-3.5 w-3.5" />
                          复制续聊
                        </Button>
                      )}
                      <Button
                        variant="outline"
                        size="sm"
                        className="gap-1.5"
                        onClick={() => {
                          setOverwrite("skip");
                          setRestoreTarget(s);
                        }}
                      >
                        <RotateCcw className="h-3.5 w-3.5" />
                        还原
                      </Button>
                    </div>
                  </CardContent>
                </Card>
              );
            })}
          </div>
        )}
      </div>
      </ScrollArea>

      <PreviewDialog
        open={!!preview}
        onOpenChange={(v) => !v && setPreview(null)}
        session={preview?.session ?? null}
        customRolloutPath={preview?.rollout}
      />

      <Dialog
        open={!!restoreTarget}
        onOpenChange={(v) => {
          if (restoring) return;
          if (!v) {
            setRestoreTarget(null);
            setOverwrite("skip");
          }
        }}
      >
        <DialogContent
          onKeyDown={(e) => {
            if (overwrite === "overwrite" && e.key === "Enter") e.preventDefault();
          }}
        >
          <DialogHeader>
            <DialogTitle className="flex min-w-0 items-center gap-2 pr-6">
              {overwrite === "overwrite" ? (
                <AlertTriangle className="h-5 w-5 shrink-0 text-destructive" />
              ) : (
                <RotateCcw className="h-5 w-5 shrink-0 text-muted-foreground" />
              )}
              <span className="min-w-0 wrap-anywhere">还原会话</span>
            </DialogTitle>
            <DialogDescription asChild>
              <div className="space-y-2 text-sm text-muted-foreground">
                <div className="min-w-0">
                  会话 <code className="font-mono">{restoreTarget?.id.slice(0, 8)}</code>
                  —— <span className="break-all">{restoreTarget?.title || "(无标题)"}</span>
                </div>
                {(detail?.manifest.provider ?? provider) === "antigravity" && (
                  <p>请先关闭对应的 Antigravity 客户端，会话将按来源还原到 CLI 或桌面端目录。</p>
                )}
                <div>若目标已存在，如何处理：</div>
                <RadioGroup value={overwrite} onValueChange={(v) => setOverwrite(v as "skip" | "overwrite")} className="gap-1.5">
                  <div className="flex items-center gap-2">
                    <RadioGroupItem id="skip" value="skip" disabled={restoring} />
                    <Label htmlFor="skip" className="cursor-pointer font-normal text-foreground">
                      跳过（保留当前数据）
                    </Label>
                  </div>
                  <div className="flex items-center gap-2">
                    <RadioGroupItem id="overwrite" value="overwrite" disabled={restoring} />
                    <Label htmlFor="overwrite" className="cursor-pointer font-normal text-foreground">
                      覆盖（不可撤销）
                    </Label>
                  </div>
                </RadioGroup>
                {overwrite === "overwrite" && (
                  <p className="text-xs text-destructive">覆盖将替换本地同 ID 会话，不可撤销且不会自动备份。</p>
                )}
              </div>
            </DialogDescription>
          </DialogHeader>
          <DialogFooter>
            <Button variant="outline" disabled={restoring} onClick={() => setRestoreTarget(null)}>
              取消
            </Button>
            <Button
              disabled={restoring}
              variant={overwrite === "overwrite" ? "destructive" : "default"}
              onClick={async () => {
                if (!restoreTarget || !settings || !backupPath || restoring) return;
                setRestoring(true);
                try {
                  const itemProvider = manifestSessionProvider(restoreTarget, detail?.manifest.provider, provider);
                  const r = await api.restoreSession({
                    provider: itemProvider,
                    backup_dir: settings.backup_dir,
                    backup_path: backupPath,
                    codex_dir: settings.codex_dir,
                    claude_dir: settings.claude_dir,
                    opencode_dir: settings.opencode_dir,
                    cursor_dir: settings.cursor_dir,
                    antigravity_dir: settings.antigravity_dir,
                    antigravity_app_dir: settings.antigravity_app_dir || undefined,
                    id: restoreTarget.id,
                    backup_rollout_relpath: restoreTarget.rollout_relpath,
                    overwrite: overwrite === "overwrite",
                  });
                  if (r.conflict) {
                    toast.warning("目标会话文件已存在，如需替换请选择「覆盖」后继续");
                    return;
                  }
                  if (r.ok) {
                    toast.success("已还原");
                    if (r.desktop_restart_required) {
                      toast.info(
                        itemProvider === "antigravity"
                          ? "重启 Antigravity 后刷新会话列表"
                          : "重启 Codex App 后刷新列表；Codex App 侧栏项目分组未同步",
                      );
                    }
                    setRestoreTarget(null);
                    setOverwrite("skip");
                  } else {
                    console.error("[backup-detail] restoreSession incomplete", r);
                    toast.error("还原未完整完成");
                  }
                } catch (e) {
                  console.error("[backup-detail] restoreSession error", e);
                  toast.error("还原会话失败");
                } finally {
                  setRestoring(false);
                }
              }}
            >
              {restoring && <Loader2 className="h-4 w-4 animate-spin" />}
              {overwrite === "overwrite" ? "覆盖还原" : "还原"}
            </Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>

      <Dialog
        open={restoreSelectionOpen}
        onOpenChange={(open) => {
          if (restoring) return;
          setRestoreSelectionOpen(open);
          if (!open) setOverwrite("skip");
        }}
      >
        <DialogContent
          onKeyDown={(e) => {
            if (overwrite === "overwrite" && e.key === "Enter") e.preventDefault();
          }}
        >
          <DialogHeader>
            <DialogTitle className="flex min-w-0 items-center gap-2 pr-6">
              {overwrite === "overwrite" ? (
                <AlertTriangle className="h-5 w-5 shrink-0 text-destructive" />
              ) : (
                <RotateCcw className="h-5 w-5 shrink-0 text-muted-foreground" />
              )}
              <span className="min-w-0 wrap-anywhere">还原所选 {selectedItems.length} 条会话</span>
            </DialogTitle>
            <DialogDescription asChild>
              <div className="space-y-3 text-sm text-muted-foreground">
                <p>只会还原当前勾选的会话，未勾选条目不会被还原或修改。</p>
                {(detail?.manifest.provider ?? provider) === "antigravity" && (
                  <p>请先关闭对应的 Antigravity 客户端，会话将按来源还原到 CLI 或桌面端目录。</p>
                )}
                <div>若目标已存在，如何处理：</div>
                <RadioGroup
                  value={overwrite}
                  onValueChange={(value) => setOverwrite(value as "skip" | "overwrite")}
                  className="gap-1.5"
                >
                  <div className="flex items-center gap-2">
                    <RadioGroupItem id="bulk-skip" value="skip" disabled={restoring} />
                    <Label htmlFor="bulk-skip" className="cursor-pointer font-normal text-foreground">
                      跳过（保留当前数据）
                    </Label>
                  </div>
                  <div className="flex items-center gap-2">
                    <RadioGroupItem id="bulk-overwrite" value="overwrite" disabled={restoring} />
                    <Label htmlFor="bulk-overwrite" className="cursor-pointer font-normal text-foreground">
                      覆盖（不可撤销）
                    </Label>
                  </div>
                </RadioGroup>
                {overwrite === "overwrite" && (
                  <p className="text-xs text-destructive">覆盖将替换本地同 ID 会话，不可撤销且不会自动备份。</p>
                )}
              </div>
            </DialogDescription>
          </DialogHeader>
          <DialogFooter>
            <Button variant="outline" disabled={restoring} onClick={() => setRestoreSelectionOpen(false)}>
              取消
            </Button>
            <Button
              disabled={restoring}
              variant={overwrite === "overwrite" ? "destructive" : "default"}
              onClick={async () => {
                if (!settings || !backupPath || selectedItems.length === 0 || restoring) return;
                setRestoring(true);
                try {
                  const results = await api.restoreAll({
                    provider,
                    backup_dir: settings.backup_dir,
                    backup_path: backupPath,
                    codex_dir: settings.codex_dir,
                    claude_dir: settings.claude_dir,
                    opencode_dir: settings.opencode_dir,
                    cursor_dir: settings.cursor_dir,
                    antigravity_dir: settings.antigravity_dir,
                    antigravity_app_dir: settings.antigravity_app_dir || undefined,
                    targets: selectedItems.map((item) => ({
                      id: item.id,
                      backup_rollout_relpath: item.rollout_relpath,
                    })),
                    overwrite: overwrite === "overwrite",
                  });
                  if (results.some((item) => item.ok && item.desktop_restart_required)) {
                    const effectiveProvider = detail?.manifest.provider ?? provider;
                    toast.info(
                      effectiveProvider === "antigravity"
                        ? "重启 Antigravity 后刷新会话列表"
                        : "重启 Codex App 后刷新列表；Codex App 侧栏项目分组未同步",
                    );
                  }
                  const succeeded = results.filter((result) => result.ok).length;
                  const conflicts = results.filter((result) => result.conflict).length;
                  const failed = results.length - succeeded;
                  setSelectedRestoreKeys(new Set());
                  if (failed === 0) {
                    toast.success(`已还原 ${succeeded} 条会话`);
                  } else {
                    if (results.some((result) => !result.ok && result.error)) {
                      console.error("[backup-detail] restoreAll partial errors", results);
                    }
                    toast.warning(
                      `已还原 ${succeeded}/${results.length} 条${conflicts ? `，${conflicts} 条冲突跳过` : ""}`,
                    );
                  }
                  setRestoreSelectionOpen(false);
                  setOverwrite("skip");
                } catch (e) {
                  console.error("[backup-detail] restoreAll error", e);
                  toast.error("批量还原失败");
                } finally {
                  setRestoring(false);
                }
              }}
            >
              {restoring && <Loader2 className="h-4 w-4 animate-spin" />}
              {overwrite === "overwrite"
                ? `覆盖还原所选（${selectedItems.length}）`
                : `还原所选（${selectedItems.length}）`}
            </Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>
    </>
  );
}

export function toSessionSummary(m: ManifestSession, backupPath: string, provider: SessionProvider): SessionSummary {
  return {
    provider,
    id: m.id,
    rollout_path: rolloutAbs(backupPath, m.rollout_relpath || m.source_relpath || ""),
    cwd: m.cwd,
    cwd_display: basename(m.cwd),
    title: m.title,
    first_user_message: "",
    model: m.model,
    reasoning_effort: null,
    source: null,
    agent_nickname: null,
    agent_role: null,
    conversion_origin: null,
    tokens_used: m.tokens_used,
    created_at: m.created_at,
    updated_at: m.updated_at,
    archived: false,
    git_branch: null,
    rollout_bytes: m.bytes_rollout,
    logs_count: m.logs_count,
    has_backup: true,
    resume_command: !/^[a-zA-Z0-9][a-zA-Z0-9_-]*$/.test(m.id) ? "" : provider === "claude"
      ? `claude --resume ${m.id}`
      : provider === "opencode"
        ? `opencode --session ${m.id}`
        : provider === "codex"
          ? `codex resume ${m.id}`
          : "",
  };
}

function rolloutAbs(backupPath: string, rel: string): string {
  if (!rel) return backupPath;
  const sep = backupPath.includes("\\") ? "\\" : "/";
  return backupPath + sep + rel.replace(/\//g, sep);
}

function joinPath(dir: string, child: string): string {
  const sep = dir.includes("\\") ? "\\" : "/";
  const base = dir.endsWith("\\") || dir.endsWith("/") ? dir.slice(0, -1) : dir;
  return base + sep + child;
}

function manifestSessionProvider(
  session: ManifestSession,
  manifestProvider: SessionProvider | null | undefined,
  routeProvider: SessionProvider,
): SessionProvider {
  return session.provider ?? manifestProvider ?? routeProvider;
}

function manifestSessionIdentity(session: ManifestSession): string {
  return `${session.id}\0${session.rollout_relpath}`;
}

function sameRequestScope(left: RequestScope | null, right: RequestScope | null): boolean {
  return left !== null
    && right !== null
    && left.backupDir === right.backupDir
    && left.backupPath === right.backupPath
    && left.reloadKey === right.reloadKey;
}

function isCurrentRequest(
  generationRef: { current: number },
  generation: number,
  scopeRef: { current: RequestScope | null },
  requestScope: RequestScope,
): boolean {
  return generationRef.current === generation
    && sameRequestScope(scopeRef.current, requestScope);
}
