import { useEffect, useState, type ReactNode } from "react";
import {
  AlertTriangle,
  CheckCircle2,
  FolderOpen,
  Loader2,
  RefreshCw,
  RotateCcw,
  Settings as SettingsIcon,
} from "lucide-react";
import {
  Sheet,
  SheetContent,
  SheetHeader,
  SheetTitle,
  SheetTrigger,
  SheetDescription,
  SheetFooter,
} from "@/components/ui/sheet";
import { Button } from "@/components/ui/button";
import { DangerDialog } from "@/components/DangerDialog";
import { UpdateDialog } from "@/components/UpdateDialog";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Badge } from "@/components/ui/badge";
import { Separator } from "@/components/ui/separator";
import { Tooltip, TooltipContent, TooltipTrigger } from "@/components/ui/tooltip";
import {
  api,
  type CodexSqliteStatus,
  type DirValidation,
  type UpdateCheckResult,
} from "@/lib/api";
import { pickDirectoryPath } from "@/lib/dialog";
import { absoluteTime } from "@/lib/format";
import { isTauriRuntime } from "@/lib/runtime";
import { useSettings } from "@/stores/settings";
import { useMemoryDraft } from "@/stores/memoryDraft";
import { toast } from "sonner";

type Props = {
  trigger?: ReactNode | null;
  open?: boolean;
  onOpenChange?: (open: boolean) => void;
};

type UpdateNetworkMode = "mirror" | "proxy" | "direct";

const DEFAULT_DOWNLOAD_MIRROR = "https://ghproxy.net/";

export function SettingsSheet({ trigger, open: controlledOpen, onOpenChange }: Props) {
  const [uncontrolledOpen, setUncontrolledOpen] = useState(false);
  const sheetOpen = controlledOpen ?? uncontrolledOpen;
  const handleOpenChange = (next: boolean) => {
    if (controlledOpen === undefined) setUncontrolledOpen(next);
    onOpenChange?.(next);
  };
  const settings = useSettings((s) => s.settings);
  const save = useSettings((s) => s.save);
  const load = useSettings((s) => s.load);
  const memoryDirty = useMemoryDraft((state) => state.dirty);
  const [codex, setCodex] = useState("");
  const [codexSqliteDir, setCodexSqliteDir] = useState("");
  const [claude, setClaude] = useState("");
  const [opencode, setOpenCode] = useState("");
  const [cursor, setCursor] = useState("");
  const [antigravity, setAntigravity] = useState("");
  const [antigravityApp, setAntigravityApp] = useState("");
  const [backup, setBackup] = useState("");
  const [updateNetworkMode, setUpdateNetworkMode] = useState<UpdateNetworkMode>("mirror");
  const [updateProxy, setUpdateProxy] = useState("");
  const [updateMirror, setUpdateMirror] = useState(DEFAULT_DOWNLOAD_MIRROR);
  const [codexValidation, setCodexValidation] = useState<DirValidation | null>(null);
  const [codexSqliteStatus, setCodexSqliteStatus] = useState<CodexSqliteStatus | null>(null);
  const [claudeValidation, setClaudeValidation] = useState<DirValidation | null>(null);
  const [opencodeValidation, setOpenCodeValidation] = useState<DirValidation | null>(null);
  const [cursorValidation, setCursorValidation] = useState<DirValidation | null>(null);
  const [antigravityValidation, setAntigravityValidation] = useState<DirValidation | null>(null);
  const [antigravityAppValidation, setAntigravityAppValidation] = useState<DirValidation | null>(null);
  const [updateState, setUpdateState] = useState<UpdateCheckResult>({ state: "idle" });
  const [updateDialogOpen, setUpdateDialogOpen] = useState(false);
  const [currentVersion, setCurrentVersion] = useState("");
  const [currentVersionError, setCurrentVersionError] = useState("");
  const [confirmClaudeDirChange, setConfirmClaudeDirChange] = useState(false);
  const updating = updateState.state === "checking" || updateState.state === "installing";
  const missingUpdateAddress = isTauriRuntime() && (
    (updateNetworkMode === "proxy" && !updateProxy.trim()) ||
    (updateNetworkMode === "mirror" && !updateMirror.trim())
  );
  const updateNetwork = () => {
    if (updateNetworkMode === "proxy") {
      return { proxy_url: updateProxy.trim(), download_mirror: "" };
    }
    if (updateNetworkMode === "direct") {
      return { proxy_url: "", download_mirror: "" };
    }
    return { proxy_url: "", download_mirror: updateMirror.trim() };
  };
  const selectNetworkMode = (mode: UpdateNetworkMode) => {
    if (updating || !settings) return;
    setUpdateNetworkMode(mode);
    setUpdateState({ state: "idle" });
    setUpdateDialogOpen(false);
  };

  useEffect(() => {
    if (!settings) return;
    setCodex(settings.codex_dir);
    setCodexSqliteDir(settings.codex_sqlite_dir ?? "");
    setClaude(settings.claude_dir);
    setOpenCode(settings.opencode_dir);
    setCursor(settings.cursor_dir);
    setAntigravity(settings.antigravity_dir ?? "");
    setAntigravityApp(settings.antigravity_app_dir ?? "");
    setBackup(settings.backup_dir);
    const savedNetwork = settings.update_network;
    if (!savedNetwork) {
      setUpdateNetworkMode("mirror");
      setUpdateMirror(DEFAULT_DOWNLOAD_MIRROR);
      setUpdateProxy("");
    } else if (savedNetwork.proxy_url?.trim()) {
      setUpdateNetworkMode("proxy");
      setUpdateProxy(savedNetwork.proxy_url);
      setUpdateMirror(
        savedNetwork.download_mirror?.trim() ? savedNetwork.download_mirror : DEFAULT_DOWNLOAD_MIRROR,
      );
    } else if (savedNetwork.download_mirror?.trim()) {
      setUpdateNetworkMode("mirror");
      setUpdateMirror(savedNetwork.download_mirror);
      setUpdateProxy("");
    } else {
      setUpdateNetworkMode("direct");
      setUpdateProxy("");
      setUpdateMirror(DEFAULT_DOWNLOAD_MIRROR);
    }
  }, [settings]);

  useEffect(() => {
    if (!sheetOpen) return;
    let cancelled = false;
    api.appVersion()
      .then((version) => {
        if (cancelled) return;
        setCurrentVersion(version);
        setCurrentVersionError("");
      })
      .catch((e: any) => {
        if (cancelled) return;
        setCurrentVersion("");
        setCurrentVersionError(String(e?.message ?? e));
      });
    return () => {
      cancelled = true;
    };
  }, [sheetOpen]);

  useEffect(() => {
    if (!sheetOpen) return;
    if (!codex.trim()) {
      setCodexValidation(null);
      setCodexSqliteStatus(null);
      return;
    }
    let cancelled = false;
    const id = window.setTimeout(async () => {
      const [validationResult, statusResult] = await Promise.allSettled([
        api.validateCodexDir(codex, codexSqliteDir),
        api.inspectCodexSqliteStatus(codex, codexSqliteDir),
      ]);
      if (cancelled) return;
      setCodexValidation(
        validationResult.status === "fulfilled" ? validationResult.value : null,
      );
      setCodexSqliteStatus(
        statusResult.status === "fulfilled" ? statusResult.value : null,
      );
    }, 200);
    return () => {
      cancelled = true;
      window.clearTimeout(id);
    };
  }, [sheetOpen, codex, codexSqliteDir]);

  useEffect(() => {
    if (!sheetOpen) return;
    if (!claude.trim()) {
      setClaudeValidation(null);
      return;
    }
    let cancelled = false;
    const id = window.setTimeout(async () => {
      try {
        const v = await api.validateClaudeDir(claude);
        if (!cancelled) setClaudeValidation(v);
      } catch {
        if (!cancelled) setClaudeValidation(null);
      }
    }, 200);
    return () => {
      cancelled = true;
      window.clearTimeout(id);
    };
  }, [sheetOpen, claude]);

  useEffect(() => {
    if (!sheetOpen) return;
    if (!opencode.trim()) {
      setOpenCodeValidation(null);
      return;
    }
    let cancelled = false;
    const id = window.setTimeout(async () => {
      try {
        const v = await api.validateOpenCodeDir(opencode);
        if (!cancelled) setOpenCodeValidation(v);
      } catch {
        if (!cancelled) setOpenCodeValidation(null);
      }
    }, 200);
    return () => {
      cancelled = true;
      window.clearTimeout(id);
    };
  }, [sheetOpen, opencode]);

  useEffect(() => {
    if (!sheetOpen) return;
    if (!cursor.trim()) {
      setCursorValidation(null);
      return;
    }
    let cancelled = false;
    const id = window.setTimeout(async () => {
      try {
        const v = await api.validateCursorDir(cursor);
        if (!cancelled) setCursorValidation(v);
      } catch {
        if (!cancelled) setCursorValidation(null);
      }
    }, 200);
    return () => {
      cancelled = true;
      window.clearTimeout(id);
    };
  }, [sheetOpen, cursor]);

  useEffect(() => {
    if (!sheetOpen) return;
    if (!antigravity.trim()) {
      setAntigravityValidation(null);
      return;
    }
    let cancelled = false;
    const id = window.setTimeout(async () => {
      try {
        const v = await api.validateAntigravityDir(antigravity);
        if (!cancelled) setAntigravityValidation(v);
      } catch {
        if (!cancelled) setAntigravityValidation(null);
      }
    }, 200);
    return () => {
      cancelled = true;
      window.clearTimeout(id);
    };
  }, [sheetOpen, antigravity]);

  useEffect(() => {
    if (!sheetOpen) return;
    if (!antigravityApp.trim()) {
      setAntigravityAppValidation(null);
      return;
    }
    let cancelled = false;
    const id = window.setTimeout(async () => {
      try {
        const v = await api.validateAntigravityDir(antigravityApp.trim());
        if (!cancelled) setAntigravityAppValidation(v);
      } catch {
        if (!cancelled) setAntigravityAppValidation(null);
      }
    }, 200);
    return () => {
      cancelled = true;
      window.clearTimeout(id);
    };
  }, [sheetOpen, antigravityApp]);

  const pick = async (setter: (s: string) => void, cur: string) => {
    const picked = await pickDirectoryPath({ defaultPath: cur });
    if (picked) setter(picked);
  };

  const restoreCodexDefault = async () => {
    setCodex(await api.defaultCodexDir());
    setCodexSqliteDir("");
  };

  const restoreClaudeDefault = async () => {
    setClaude(await api.defaultClaudeDir());
  };

  const restoreOpenCodeDefault = async () => {
    setOpenCode(await api.defaultOpenCodeDir());
  };

  const restoreCursorDefault = async () => {
    setCursor(await api.defaultCursorDir());
  };

  const restoreAntigravityDefault = async () => {
    setAntigravity(await api.defaultAntigravityDir());
  };

  const restoreAntigravityAppDefault = () => {
    setAntigravityApp("");
  };

  const persistSettings = async () => {
    await save({
      codex_dir: codex,
      codex_sqlite_dir: codexSqliteDir.trim(),
      claude_dir: claude,
      opencode_dir: opencode,
      cursor_dir: cursor,
      antigravity_dir: antigravity,
      antigravity_app_dir: antigravityApp.trim(),
      backup_dir: backup,
      ...(isTauriRuntime() ? { update_network: updateNetwork() } : {}),
    });
    toast.success("设置已保存");
    await load();
  };

  const onSave = () => {
    if (memoryDirty && settings && claude !== settings.claude_dir) {
      setConfirmClaudeDirChange(true);
      return;
    }
    void persistSettings().catch((e: any) => {
      toast.error("保存失败: " + String(e?.message ?? e));
    });
  };

  const checkUpdate = async () => {
    if (updating) return;
    setUpdateState({ state: "checking" });
    setUpdateDialogOpen(false);
    try {
      const update = await api.checkAppUpdate(updateNetwork());
      setCurrentVersion(update.current_version);
      setCurrentVersionError("");
      setUpdateState({
        ...update,
        state: update.available ? "available" : "current",
      });
      if (update.available) {
        setUpdateDialogOpen(true);
      }
    } catch (e: any) {
      console.error("[settings] checkAppUpdate failed", e);
      setUpdateState({ state: "error", message: String(e?.message ?? e) });
    }
  };

  const installUpdate = async () => {
    if (updateState.state !== "available" || !updateState.can_auto_install) return;
    const update = updateState;
    setUpdateState({ ...update, state: "installing" });
    try {
      await api.installAppUpdate(updateNetwork());
      toast.success("更新安装已开始");
      setUpdateDialogOpen(false);
    } catch (e: any) {
      console.error("[settings] installAppUpdate failed", e);
      setUpdateState({ ...update, state: "available" });
      toast.error("安装更新失败");
    }
  };

  const openReleasePage = async () => {
    try {
      await api.openLatestReleasePage();
    } catch (e: any) {
      console.error("[settings] openLatestReleasePage failed", e);
      toast.error("打开下载页面失败");
    }
  };

  const defaultTrigger = (
    <Tooltip>
      <TooltipTrigger asChild>
        <SheetTrigger asChild>
          <Button variant="ghost" size="icon" aria-label="设置">
            <SettingsIcon className="h-4 w-4" />
          </Button>
        </SheetTrigger>
      </TooltipTrigger>
      <TooltipContent>设置 (Ctrl + ,)</TooltipContent>
    </Tooltip>
  );

  return (
    <>
    <Sheet open={sheetOpen} onOpenChange={handleOpenChange}>
      {trigger === null ? null : trigger ? <SheetTrigger asChild>{trigger}</SheetTrigger> : defaultTrigger}
      <SheetContent
        side="right"
        className="flex h-full w-[440px] flex-col gap-0 overflow-hidden p-0 sm:max-w-[440px]"
      >
        <SheetHeader className="shrink-0 space-y-1 border-b px-6 pb-4 pt-6 pr-12">
          <SheetTitle>设置</SheetTitle>
          <SheetDescription>
            本地运行，手动更新时按网络设置联网；路径配置以当前运行环境为准。
          </SheetDescription>
        </SheetHeader>

        <div className="thin-scrollbar min-h-0 flex-1 overflow-y-auto overflow-x-hidden overscroll-contain px-6">
          <div className="space-y-6 py-6">
          <DirField
            label="Codex 目录"
            value={codex}
            onChange={setCodex}
            placeholder={"C:\\Users\\<me>\\.codex"}
            onPick={() => pick(setCodex, codex)}
            onRestoreDefault={restoreCodexDefault}
          >
            {codexValidation === null && codexSqliteStatus?.ambiguous ? (
              <Badge variant="outline" className="gap-1 border-amber-500/40 bg-amber-500/10 text-amber-600 dark:text-amber-400">
                <AlertTriangle className="h-3 w-3" />
                检测到多个 state_5.sqlite · 请在下方选择数据库
              </Badge>
            ) : (
              <ValidationBadge v={codexValidation} provider="codex" />
            )}
          </DirField>

          {(codexSqliteStatus?.dual_detected || codexSqliteDir.trim().length > 0) && (
            <div className="space-y-2 rounded-md border bg-muted/20 p-3 text-xs">
              <div className="flex items-center justify-between gap-2">
                <span className="font-medium text-foreground">Codex SQLite 数据库位置（可选）</span>
                {codexSqliteDir.trim() && (
                  <button
                    type="button"
                    className="text-muted-foreground underline hover:text-foreground"
                    onClick={() => setCodexSqliteDir("")}
                  >
                    恢复自动识别
                  </button>
                )}
              </div>
              {codexSqliteStatus && codexSqliteStatus.candidates.length > 0 && (
                <div className="space-y-1.5">
                  {codexSqliteStatus.candidates.map((candidate) => {
                    const selected =
                      codexSqliteDir.trim()
                        ? codexSqliteDir.trim().toLowerCase() === candidate.dir.toLowerCase()
                        : candidate.active;
                    const isNested =
                      candidate.dir.toLowerCase().endsWith("\\sqlite") ||
                      candidate.dir.toLowerCase().endsWith("/sqlite");
                    return (
                      <button
                        key={candidate.db_path}
                        type="button"
                        onClick={() => setCodexSqliteDir(candidate.dir)}
                        className={`flex w-full items-start justify-between gap-2 rounded border px-2.5 py-1.5 text-left transition-colors ${
                          selected
                            ? "border-emerald-500/50 bg-emerald-500/10"
                            : "border-border bg-background hover:bg-muted/40"
                        }`}
                      >
                        <div className="min-w-0 flex-1 space-y-0.5">
                          <div className="flex items-center gap-1.5 font-medium">
                            <span>{isNested ? "sqlite/ 子目录" : "根目录"}</span>
                            {selected && (
                              <Badge variant="outline" className="h-4 border-emerald-500/40 px-1 text-[10px] text-emerald-600 dark:text-emerald-400">
                                当前选择
                              </Badge>
                            )}
                          </div>
                          <div className="truncate font-mono text-[10.5px] text-muted-foreground" title={candidate.db_path}>
                            {candidate.db_path}
                          </div>
                        </div>
                        <div className="shrink-0 text-right text-[10.5px] text-muted-foreground">
                          <div>{candidate.threads_count !== null ? `${candidate.threads_count} 条` : "读取失败"}</div>
                          <div>{candidate.modified_at > 0 ? absoluteTime(candidate.modified_at) : "—"}</div>
                        </div>
                      </button>
                    );
                  })}
                </div>
              )}
              <div className="flex gap-2">
                <Input
                  value={codexSqliteDir}
                  onChange={(e) => setCodexSqliteDir(e.target.value)}
                  placeholder="留空自动识别（检测到双库冲突时可在此指定）"
                  aria-label="Codex SQLite 目录"
                  className="h-8 font-mono text-xs"
                />
                <Button
                  type="button"
                  variant="outline"
                  size="icon"
                  className="h-8 w-8 shrink-0"
                  onClick={() => pick(setCodexSqliteDir, codexSqliteDir || codex)}
                  aria-label="浏览 Codex SQLite 目录"
                >
                  <FolderOpen className="h-3.5 w-3.5" />
                </Button>
              </div>
              {codexSqliteStatus && (codexSqliteStatus.source === "config" || codexSqliteStatus.source === "env") && (
                <div className="text-[11px] text-amber-600 dark:text-amber-400">
                  当前由 {codexSqliteStatus.source === "config" ? "config.toml (sqlite_home)" : "环境变量 CODEX_SQLITE_HOME"} 优先决定。
                </div>
              )}
            </div>
          )}

          <Separator />

          <DirField
            label="Claude 目录"
            value={claude}
            onChange={setClaude}
            placeholder={"C:\\Users\\<me>\\.claude"}
            onPick={() => pick(setClaude, claude)}
            onRestoreDefault={restoreClaudeDefault}
          >
            <ValidationBadge v={claudeValidation} provider="claude" />
          </DirField>

          <Separator />

          <DirField
            label="OpenCode 数据目录"
            value={opencode}
            onChange={setOpenCode}
            placeholder={"C:\\Users\\<me>\\.local\\share\\opencode"}
            onPick={() => pick(setOpenCode, opencode)}
            onRestoreDefault={restoreOpenCodeDefault}
          >
            <ValidationBadge v={opencodeValidation} provider="opencode" />
          </DirField>

          <Separator />

          <DirField
            label="Cursor 用户数据目录"
            value={cursor}
            onChange={setCursor}
            placeholder={"C:\\Users\\<me>\\AppData\\Roaming\\Cursor\\User"}
            onPick={() => pick(setCursor, cursor)}
            onRestoreDefault={restoreCursorDefault}
          >
            <ValidationBadge v={cursorValidation} provider="cursor" />
          </DirField>

          <Separator />

          <div className="space-y-4">
            <DirField
              label="Antigravity CLI 目录"
              value={antigravity}
              onChange={setAntigravity}
              placeholder={"C:\\Users\\<me>\\.gemini\\antigravity-cli"}
              onPick={() => pick(setAntigravity, antigravity)}
              onRestoreDefault={restoreAntigravityDefault}
            >
              <ValidationBadge v={antigravityValidation} provider="antigravity" />
            </DirField>

            <DirField
              label="Antigravity 桌面端目录（可选）"
              value={antigravityApp}
              onChange={setAntigravityApp}
              placeholder={"留空自动检测 ~/.gemini/antigravity"}
              onPick={() => pick(setAntigravityApp, antigravityApp || antigravity)}
              onRestoreDefault={antigravityApp ? restoreAntigravityAppDefault : undefined}
            >
              {antigravityApp.trim() ? (
                <ValidationBadge v={antigravityAppValidation} provider="antigravity" />
              ) : (
                <p className="text-xs text-muted-foreground">
                  留空时自动检测本机默认桌面端目录（<code>~/.gemini/antigravity</code>）。
                </p>
              )}
            </DirField>
          </div>

          <Separator />

          <DirField
            label="备份目录"
            value={backup}
            onChange={setBackup}
            onPick={() => pick(setBackup, backup)}
          >
            <p className="text-xs text-muted-foreground">
              推荐放在各 Agent 数据目录之外，避免把备份目录再次纳入备份。
            </p>
          </DirField>

          <Separator />

          <div className="space-y-3">
            <div className="flex items-center justify-between gap-3">
              <div className="min-w-0">
                <Label className="text-sm font-medium">版本更新</Label>
                <p className="mt-1 text-xs text-muted-foreground">
                  检查 GitHub Release 更新。
                </p>
              </div>
              <Button
                variant="outline"
                size="sm"
                className="h-8 shrink-0 gap-1.5"
                disabled={updating || !settings || missingUpdateAddress}
                onClick={checkUpdate}
              >
                <RefreshCw className={updateState.state === "checking" ? "h-3.5 w-3.5 animate-spin" : "h-3.5 w-3.5"} />
                检查更新
              </Button>
            </div>
            {isTauriRuntime() ? (
              <div className="space-y-3 rounded-md border bg-muted/20 p-3">
                <div className="space-y-1.5">
                  <Label className="text-xs">连接方式（三选一）</Label>
                  <div
                    role="radiogroup"
                    aria-label="更新网络方式"
                    className="grid grid-cols-3 gap-1 rounded-md border bg-background p-1"
                  >
                    {(
                      [
                        { value: "mirror", label: "下载加速" },
                        { value: "proxy", label: "代理服务器" },
                        { value: "direct", label: "直连 GitHub" },
                      ] as const
                    ).map((option) => {
                      const active = updateNetworkMode === option.value;
                      return (
                        <button
                          key={option.value}
                          type="button"
                          role="radio"
                          aria-checked={active}
                          disabled={updating || !settings}
                          onClick={() => selectNetworkMode(option.value)}
                          className={
                            active
                              ? "rounded bg-secondary px-2 py-1.5 text-xs font-medium text-foreground shadow-sm transition-colors disabled:opacity-50"
                              : "rounded px-2 py-1.5 text-xs text-muted-foreground transition-colors hover:text-foreground disabled:opacity-50"
                          }
                        >
                          {option.label}
                        </button>
                      );
                    })}
                  </div>
                </div>

                {updateNetworkMode === "mirror" && (
                  <div className="space-y-1.5">
                    <Label htmlFor="update-mirror" className="text-xs">下载加速地址</Label>
                    <Input
                      id="update-mirror"
                      aria-label="下载加速地址"
                      aria-describedby="update-mirror-help"
                      aria-invalid={missingUpdateAddress}
                      value={updateMirror}
                      onChange={(event) => {
                        setUpdateMirror(event.target.value);
                        setUpdateState({ state: "idle" });
                        setUpdateDialogOpen(false);
                      }}
                      placeholder="https://ghproxy.net/"
                      className="font-mono text-xs"
                      disabled={updating || !settings}
                      spellCheck={false}
                    />
                    <p id="update-mirror-help" className="text-xs leading-5 text-muted-foreground">
                      仅加速安装包下载，版本信息仍直接获取自 GitHub。
                    </p>
                  </div>
                )}

                {updateNetworkMode === "proxy" && (
                  <div className="space-y-1.5">
                    <Label htmlFor="update-proxy" className="text-xs">更新代理地址</Label>
                    <Input
                      id="update-proxy"
                      aria-label="更新代理地址"
                      aria-describedby="update-proxy-help"
                      aria-invalid={missingUpdateAddress}
                      value={updateProxy}
                      onChange={(event) => {
                        setUpdateProxy(event.target.value);
                        setUpdateState({ state: "idle" });
                        setUpdateDialogOpen(false);
                      }}
                      placeholder="http://127.0.0.1:7890"
                      className="font-mono text-xs"
                      disabled={updating || !settings}
                      spellCheck={false}
                    />
                    <p id="update-proxy-help" className="text-xs leading-5 text-muted-foreground">
                      用于检查版本与下载，支持 HTTP、HTTPS、SOCKS5（含 socks5h）。
                    </p>
                  </div>
                )}

                {updateNetworkMode === "direct" && (
                  <p className="text-xs leading-5 text-muted-foreground">
                    直接连接 GitHub 检查并下载更新，不使用代理或下载加速。
                  </p>
                )}

                {missingUpdateAddress && (
                  <p className="text-xs text-destructive" role="alert">
                    请填写{updateNetworkMode === "proxy" ? "代理" : "加速"}地址，或选择直连 GitHub。
                  </p>
                )}
              </div>
            ) : (
              <p className="text-xs text-muted-foreground">网页版使用浏览器的网络和代理设置。</p>
            )}
            <UpdateStatus
              state={updateState}
              currentVersion={currentVersion}
              currentVersionError={currentVersionError}
              onOpenDialog={() => setUpdateDialogOpen(true)}
            />
          </div>
          </div>
        </div>

        <SheetFooter className="shrink-0 border-t bg-background px-6 py-4">
          <Button onClick={onSave} className="w-full" disabled={updating || !settings || missingUpdateAddress}>
            保存设置
          </Button>
        </SheetFooter>
      </SheetContent>
    </Sheet>
    <UpdateDialog
      open={updateDialogOpen && (updateState.state === "available" || updateState.state === "installing")}
      onOpenChange={setUpdateDialogOpen}
      update={updateState.state === "available" || updateState.state === "installing" ? updateState : null}
      installing={updateState.state === "installing"}
      onInstall={installUpdate}
      onOpenRelease={openReleasePage}
    />
    <DangerDialog
      open={confirmClaudeDirChange}
      onOpenChange={setConfirmClaudeDirChange}
      title="更改 Claude 目录"
      confirmText="放弃修改并保存设置"
      onConfirm={persistSettings}
    >
      <div className="min-w-0 whitespace-normal">
        Claude Memory 当前有尚未保存的内容。更改 Claude 目录会重新载入项目并丢弃这些修改；
        取消后先保存 Memory 即可保留。
      </div>
    </DangerDialog>
    </>
  );
}

function DirField({
  label,
  value,
  onChange,
  placeholder,
  onPick,
  onRestoreDefault,
  children,
}: {
  label: string;
  value: string;
  onChange: (value: string) => void;
  placeholder?: string;
  onPick: () => void;
  onRestoreDefault?: () => void;
  children?: ReactNode;
}) {
  return (
    <div className="space-y-2">
      <Label className="text-sm font-medium">{label}</Label>
      <div className="flex gap-2">
        <Input
          value={value}
          onChange={(e) => onChange(e.target.value)}
          placeholder={placeholder}
          className="font-mono text-xs"
          aria-label={label}
        />
        <Tooltip>
          <TooltipTrigger asChild>
            <Button variant="outline" size="icon" onClick={onPick} aria-label={`选择 ${label}`}>
              <FolderOpen className="h-4 w-4" />
            </Button>
          </TooltipTrigger>
          <TooltipContent>选择目录</TooltipContent>
        </Tooltip>
        {onRestoreDefault && (
          <Tooltip>
            <TooltipTrigger asChild>
              <Button
                variant="outline"
                size="icon"
                onClick={onRestoreDefault}
                aria-label={`恢复默认 ${label}`}
              >
                <RotateCcw className="h-4 w-4" />
              </Button>
            </TooltipTrigger>
            <TooltipContent>恢复默认</TooltipContent>
          </Tooltip>
        )}
      </div>
      {children}
    </div>
  );
}

function UpdateStatus({
  state,
  currentVersion,
  currentVersionError,
  onOpenDialog,
}: {
  state: UpdateCheckResult;
  currentVersion: string;
  currentVersionError: string;
  onOpenDialog: () => void;
}) {
  if (state.state === "idle") {
    return (
      <div className="text-xs text-muted-foreground">
        {currentVersionError
          ? `当前版本读取失败：${currentVersionError}`
          : `当前版本：${currentVersion || "读取中…"}`}
      </div>
    );
  }
  if (state.state === "checking") {
    return <div className="text-xs text-muted-foreground">正在检查 GitHub 最新版本…</div>;
  }
  if (state.state === "error") {
    return (
      <Badge variant="outline" className="items-start gap-1 whitespace-normal break-words text-left border-amber-500/40 bg-amber-500/10 text-amber-600 dark:text-amber-400">
        <AlertTriangle className="h-3 w-3" />
        检查失败：{state.message}
      </Badge>
    );
  }
  if (state.state === "current") {
    return (
      <Badge variant="outline" className="gap-1 border-emerald-500/40 bg-emerald-500/10 text-emerald-600 dark:text-emerald-400">
        <CheckCircle2 className="h-3 w-3" />
        已是最新版本 {state.current_version}
      </Badge>
    );
  }
  if (state.state === "installing") {
    return (
      <div className="rounded-md border border-sky-500/30 bg-sky-500/5 px-3 py-2.5 text-xs">
        <div className="flex items-center gap-2 font-medium text-sky-700 dark:text-sky-300">
          <Loader2 className="h-3.5 w-3.5 animate-spin" />
          正在下载并准备安装 {state.latest_version}
        </div>
      </div>
    );
  }
  return (
    <div className="flex flex-wrap items-center justify-between gap-2 rounded-md border border-sky-500/30 bg-sky-500/5 px-3 py-2">
      <Badge variant="outline" className="gap-1 border-sky-500/40 bg-sky-500/10 text-sky-600 dark:text-sky-400">
        有新版本 {state.latest_version}（当前 {state.current_version}）
      </Badge>
      <Button
        type="button"
        variant="outline"
        size="sm"
        className="h-7 px-2.5 text-xs"
        onClick={onOpenDialog}
      >
        查看更新
      </Button>
    </div>
  );
}

function ValidationBadge({
  v,
  provider,
}: {
  v: DirValidation | null;
  provider: "codex" | "claude" | "opencode" | "cursor" | "antigravity";
}) {
  if (!v) return null;
  if (v.valid) {
    return (
      <Badge variant="outline" className="gap-1 border-emerald-500/40 bg-emerald-500/10 text-emerald-600 dark:text-emerald-400">
        <CheckCircle2 className="h-3 w-3" />
        有效 · {v.threads_count} 个会话
      </Badge>
    );
  }
  const reasons: string[] = [];
  if (provider === "codex" && !v.has_state_db) reasons.push("缺 state_5.sqlite");
  if (provider === "opencode" && !v.has_state_db) reasons.push("缺 opencode.db");
  if (provider === "cursor" && !v.has_state_db) reasons.push("缺 state.vscdb");
  if (provider === "antigravity" && !v.has_state_db) reasons.push("缺 conversation_summaries.db");
  if (!v.has_sessions) {
    reasons.push(
      provider === "codex"
        ? "缺 sessions/"
        : provider === "claude"
          ? "缺 projects/"
          : provider === "antigravity"
            ? "未发现会话记录"
            : "数据库不可用",
    );
  }
  return (
    <Badge variant="outline" className="gap-1 border-amber-500/40 bg-amber-500/10 text-amber-600 dark:text-amber-400">
      <AlertTriangle className="h-3 w-3" />
      {reasons.join(" · ") || "无效目录"}
    </Badge>
  );
}
