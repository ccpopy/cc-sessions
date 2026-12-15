import { useMemo } from "react";
import ReactMarkdown from "react-markdown";
import remarkGfm from "remark-gfm";
import { Download, ExternalLink, Loader2, Sparkles } from "lucide-react";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog";
import { ScrollArea } from "@/components/ui/scroll-area";
import type { AppUpdateInfo } from "@/lib/api";

function formatPublishedDate(raw: string | null | undefined): string | null {
  if (!raw?.trim()) return null;
  const parsed = new Date(raw);
  if (Number.isNaN(parsed.getTime())) return null;
  return parsed.toLocaleDateString("zh-CN", {
    year: "numeric",
    month: "2-digit",
    day: "2-digit",
  });
}

export function UpdateDialog({
  open,
  onOpenChange,
  update,
  installing,
  onInstall,
  onOpenRelease,
}: {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  update: AppUpdateInfo | null;
  installing: boolean;
  onInstall: () => void;
  onOpenRelease: () => void;
}) {
  const publishedDate = useMemo(
    () => formatPublishedDate(update?.published_at),
    [update?.published_at],
  );

  if (!update) return null;

  const releaseNotes = update.release_notes?.trim() ?? "";

  return (
    <Dialog
      open={open}
      onOpenChange={(next) => {
        if (!installing) onOpenChange(next);
      }}
    >
      <DialogContent
        className="max-w-lg"
        onInteractOutside={(event) => {
          if (installing) event.preventDefault();
        }}
        onEscapeKeyDown={(event) => {
          if (installing) event.preventDefault();
        }}
      >
        <DialogHeader className="pr-6 text-left">
          <DialogTitle className="flex flex-wrap items-center gap-2">
            <Sparkles className="h-4 w-4 text-sky-500" />
            <span>发现新版本</span>
            <Badge
              variant="outline"
              className="border-sky-500/40 bg-sky-500/10 font-mono text-xs text-sky-600 dark:text-sky-400"
            >
              v{update.current_version} → v{update.latest_version}
            </Badge>
          </DialogTitle>
          <DialogDescription className="flex flex-wrap items-center gap-2 text-xs text-muted-foreground">
            <span>GitHub Release 更新说明</span>
            {publishedDate && <span>· 发布于 {publishedDate}</span>}
          </DialogDescription>
        </DialogHeader>

        <div className="space-y-3 min-w-0">
          <ScrollArea
            className="rounded-md border bg-muted/20"
            viewportClassName="max-h-[44vh]"
          >
            <div className="p-3.5">
              {releaseNotes ? (
                <article className="memory-md text-[13px] leading-6 [&_h1]:mt-0 [&_h1]:pb-2 [&_h1]:text-base [&_h2]:mt-4 [&_h2]:pb-1.5 [&_h2]:text-sm [&_h3]:mt-3 [&_h3]:text-[13px] [&_p]:my-2 [&_ul]:my-2 [&_ol]:my-2">
                  <ReactMarkdown
                    remarkPlugins={[remarkGfm]}
                    skipHtml
                    components={{
                      a: ({ href, children }) => (
                        <a href={href} target="_blank" rel="noopener noreferrer">
                          {children}
                        </a>
                      ),
                    }}
                  >
                    {releaseNotes}
                  </ReactMarkdown>
                </article>
              ) : (
                <p className="py-4 text-center text-xs text-muted-foreground">
                  本次发布未提供更新说明。
                </p>
              )}
            </div>
          </ScrollArea>

          {update.can_auto_install && update.install_dir && (
            <div className="rounded-md border bg-muted/25 px-3 py-2 text-xs leading-5 text-muted-foreground">
              更新位置：
              <span className="break-all font-mono text-[11px] text-foreground/85">
                {update.install_dir}
              </span>
            </div>
          )}

          {update.message && (
            <p className="text-xs leading-5 text-amber-600 dark:text-amber-400">
              {update.message}
            </p>
          )}
        </div>

        <DialogFooter className="gap-2 sm:justify-between sm:space-x-0">
          <div>
            {update.can_auto_install && (
              <Button
                type="button"
                variant="ghost"
                size="sm"
                className="gap-1.5 px-2.5 text-muted-foreground"
                disabled={installing}
                onClick={onOpenRelease}
              >
                <ExternalLink className="h-3.5 w-3.5" />
                查看发布页
              </Button>
            )}
          </div>
          <div className="flex flex-col-reverse gap-2 sm:flex-row sm:items-center">
            <Button
              type="button"
              variant="outline"
              disabled={installing}
              onClick={() => onOpenChange(false)}
            >
              取消
            </Button>
            {update.can_auto_install ? (
              <Button
                type="button"
                className="gap-1.5"
                disabled={installing}
                onClick={onInstall}
              >
                {installing ? (
                  <>
                    <Loader2 className="h-3.5 w-3.5 animate-spin" />
                    正在下载安装…
                  </>
                ) : (
                  <>
                    <Download className="h-3.5 w-3.5" />
                    下载并安装
                  </>
                )}
              </Button>
            ) : (
              <Button
                type="button"
                className="gap-1.5"
                onClick={onOpenRelease}
              >
                <ExternalLink className="h-3.5 w-3.5" />
                打开下载页面
              </Button>
            )}
          </div>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}
