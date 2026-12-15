import { useEffect, useMemo, useState } from "react";
import { FolderOpen, Loader2 } from "lucide-react";
import { Button } from "@/components/ui/button";
import { Checkbox } from "@/components/ui/checkbox";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { ScrollArea } from "@/components/ui/scroll-area";
import type { SessionSummary } from "@/lib/api";
import { pickDirectoryPath } from "@/lib/dialog";
import { cn } from "@/lib/utils";

export type ProjectDirectoryOption = {
  cwd: string;
  label: string;
  count: number;
};

type Props = {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  session: SessionSummary | null;
  existingProjects?: readonly ProjectDirectoryOption[];
  /** 成功时 resolve；抛错则保持弹窗打开（调用方负责错误提示）。 */
  onSubmit: (targetCwd: string, preserveClaudePathCase: boolean) => Promise<void>;
};

export function MoveSessionCwdDialog({
  open,
  onOpenChange,
  session,
  existingProjects = [],
  onSubmit,
}: Props) {
  const [targetCwd, setTargetCwd] = useState("");
  const [saving, setSaving] = useState(false);
  const [picking, setPicking] = useState(false);
  const [preserveClaudePathCase, setPreserveClaudePathCase] = useState(false);

  const currentCwd = session?.cwd.trim() ?? "";
  const trimmedTarget = targetCwd.trim();
  const isUnchanged = Boolean(currentCwd) && trimmedTarget === currentCwd;

  const projectSuggestions = useMemo(
    () => existingProjects.filter((project) => project.cwd.trim() && project.cwd.trim() !== currentCwd),
    [currentCwd, existingProjects],
  );

  useEffect(() => {
    if (open && session) {
      setTargetCwd(session.cwd);
      setPreserveClaudePathCase(false);
    }
  }, [open, session]);

  const submit = async () => {
    if (!trimmedTarget || isUnchanged || saving || picking) return;
    setSaving(true);
    try {
      await onSubmit(trimmedTarget, session?.provider === "claude" && preserveClaudePathCase);
      onOpenChange(false);
    } catch {
      // 错误已由调用方 toast，弹窗保持打开供修改重试
    } finally {
      setSaving(false);
    }
  };

  const pickTarget = async () => {
    if (saving || picking) return;
    setPicking(true);
    try {
      const picked = await pickDirectoryPath({
        defaultPath: targetCwd.trim() || session?.cwd || undefined,
        title: "选择会话的新项目目录",
        webPrompt: "请输入运行 cc-sessions webui 的环境可访问的新项目目录路径。",
      });
      if (picked) setTargetCwd(picked);
    } finally {
      setPicking(false);
    }
  };

  return (
    <Dialog
      open={open}
      onOpenChange={(value) => !saving && !picking && onOpenChange(value)}
    >
      <DialogContent className="sm:max-w-md">
        <DialogHeader>
          <DialogTitle>移动会话到其他项目</DialogTitle>
          <DialogDescription className="sr-only">选择新的项目目录。
          </DialogDescription>
        </DialogHeader>
        <div className="grid gap-3">
          <div className="grid gap-2">
            <Label htmlFor="cwd">工作目录路径</Label>
            <div className="flex gap-2">
              <Input
                id="cwd"
                value={targetCwd}
                onChange={(e) => setTargetCwd(e.target.value)}
                onKeyDown={(e) => {
                  if (e.key === "Enter" && !e.nativeEvent.isComposing) void submit();
                }}
                maxLength={1024}
                placeholder="输入新的工作目录路径"
                autoFocus
              />
              <Button
                type="button"
                variant="outline"
                size="icon"
                onClick={() => void pickTarget()}
                disabled={saving || picking}
                title="选择目录"
                aria-label="选择目录"
              >
                {picking ? (
                  <Loader2 className="h-4 w-4 animate-spin" />
                ) : (
                  <FolderOpen className="h-4 w-4" />
                )}
              </Button>
            </div>
            {currentCwd && (
              <p className="truncate font-mono text-[11px] text-muted-foreground" title={currentCwd}>
                当前目录：{currentCwd}
              </p>
            )}
          </div>
          {projectSuggestions.length > 0 && (
            <div className="grid gap-1.5">
              <span className="text-xs font-medium text-muted-foreground">已有项目（点选填充）</span>
              <ScrollArea className="max-h-36 rounded-md border bg-muted/20">
                <div className="divide-y divide-border/50 p-1">
                  {projectSuggestions.map((project) => {
                    const active = trimmedTarget === project.cwd;
                    return (
                      <button
                        key={project.cwd}
                        type="button"
                        disabled={saving || picking}
                        onClick={() => setTargetCwd(project.cwd)}
                        className={cn(
                          "flex w-full min-w-0 items-center justify-between gap-2 rounded px-2 py-1.5 text-left text-xs transition-colors",
                          active
                            ? "bg-primary/10 text-primary"
                            : "hover:bg-muted/60",
                        )}
                        title={project.cwd}
                      >
                        <span className="min-w-0 flex-1">
                          <span className="block truncate font-medium">{project.label}</span>
                          <span className="block truncate font-mono text-[10.5px] text-muted-foreground">
                            {project.cwd}
                          </span>
                        </span>
                        <span className="shrink-0 tabular-nums text-[10.5px] text-muted-foreground">
                          {project.count} 条
                        </span>
                      </button>
                    );
                  })}
                </div>
              </ScrollArea>
            </div>
          )}
          {session?.provider === "claude" && (
            <div className="flex items-start gap-2 rounded-md border bg-muted/30 p-3">
              <Checkbox
                id="preserve-claude-path-case"
                checked={preserveClaudePathCase}
                onCheckedChange={(checked) => setPreserveClaudePathCase(checked === true)}
                disabled={saving || picking}
                className="mt-0.5"
              />
              <div className="grid gap-1">
                <Label htmlFor="preserve-claude-path-case" className="cursor-pointer leading-4">
                  保留输入路径大小写（高级）
                </Label>
                <p className="text-xs leading-5 text-muted-foreground">
                  匹配已有 Windows 路径时使用。
                </p>
                {preserveClaudePathCase && (
                  <p className="text-xs leading-5 text-amber-600 dark:text-amber-400">
                    可能保留重复的项目条目。
                  </p>
                )}
              </div>
            </div>
          )}
        </div>
        <DialogFooter>
          <Button
            variant="outline"
            onClick={() => onOpenChange(false)}
            disabled={saving || picking}
          >
            取消
          </Button>
          <Button
            onClick={() => void submit()}
            disabled={saving || picking || !trimmedTarget || isUnchanged}
          >
            {saving && <Loader2 className="h-4 w-4 animate-spin" />}
            移动到此项目
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}
