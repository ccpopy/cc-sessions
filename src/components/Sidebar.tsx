import { useEffect, useState } from "react";
import { NavLink, useLocation, useNavigate } from "react-router-dom";
import {
  Archive,
  BarChart3,
  Github,
  MessageSquare,
  NotebookText,
  Package,
  Settings,
  Terminal,
  Wrench,
} from "lucide-react";
import { toast } from "sonner";

import { SettingsSheet } from "@/components/SettingsSheet";
import { ThemeToggle } from "@/components/ThemeToggle";
import { Button } from "@/components/ui/button";
import {
  Sheet,
  SheetContent,
  SheetDescription,
  SheetHeader,
  SheetTitle,
} from "@/components/ui/sheet";
import {
  Sidebar as SidebarPrimitive,
  SidebarContent,
  SidebarFooter,
  SidebarGroup,
  SidebarHeader,
  SidebarMenu,
  SidebarMenuButton,
  SidebarMenuItem,
  useOptionalSidebar,
} from "@/components/ui/sidebar";
import { api, type SessionProvider } from "@/lib/api";
import {
  accentActiveBar,
  accentActiveIcon,
  accentActiveTint,
  accentBar,
  accentDot,
  accentMark,
  PROVIDER_ORDER,
  providerIcon,
  providerLabel,
  type AccentKey,
} from "@/lib/providerTheme";
import { cn } from "@/lib/utils";
import { useSettings } from "@/stores/settings";

type NavItem = {
  to: string;
  icon: React.ComponentType<{ className?: string }>;
  label: string;
};

type ProviderDefinition = {
  id: SessionProvider;
  label: string;
  icon: React.ComponentType<{ className?: string }>;
  items: NavItem[];
};

const providerItemsMap: Record<SessionProvider, NavItem[]> = {
  codex: [
    { to: "/codex/sessions", icon: MessageSquare, label: "会话" },
    { to: "/codex/repair", icon: Wrench, label: "修复" },
    { to: "/codex/backups", icon: Archive, label: "备份" },
    { to: "/codex/transfer", icon: Package, label: "导出 / 导入" },
  ],
  claude: [
    { to: "/claude/sessions", icon: MessageSquare, label: "会话" },
    { to: "/claude/memory", icon: NotebookText, label: "Memory" },
    { to: "/claude/repair", icon: Wrench, label: "修复" },
    { to: "/claude/backups", icon: Archive, label: "备份" },
    { to: "/claude/transfer", icon: Package, label: "导出 / 导入" },
  ],
  opencode: [
    { to: "/opencode/sessions", icon: MessageSquare, label: "会话" },
    { to: "/opencode/backups", icon: Archive, label: "备份" },
    { to: "/opencode/transfer", icon: Package, label: "导出 / 导入" },
  ],
  cursor: [
    { to: "/cursor/sessions", icon: MessageSquare, label: "会话" },
    { to: "/cursor/repair", icon: Wrench, label: "清理" },
    { to: "/cursor/backups", icon: Archive, label: "备份" },
    { to: "/cursor/transfer", icon: Package, label: "导出 / 导入" },
  ],
  antigravity: [
    { to: "/antigravity/sessions", icon: MessageSquare, label: "会话" },
    { to: "/antigravity/backups", icon: Archive, label: "备份" },
    { to: "/antigravity/transfer", icon: Package, label: "导出 / 导入" },
  ],
};

const providers: ProviderDefinition[] = PROVIDER_ORDER.map((id) => ({
  id,
  label: providerLabel(id),
  icon: providerIcon(id),
  items: providerItemsMap[id],
}));

const globalItems: NavItem[] = [{ to: "/stats", icon: BarChart3, label: "统计" }];

type SidebarProps = {
  settingsOpen?: boolean;
  onSettingsOpenChange?: (open: boolean) => void;
};

export function Sidebar({ settingsOpen, onSettingsOpenChange }: SidebarProps) {
  const settings = useSettings((state) => state.settings);
  const location = useLocation();
  const navigate = useNavigate();
  const sidebar = useOptionalSidebar();
  const pathProvider = providerFromPath(location.pathname);
  const [lastProvider, setLastProvider] = useState<SessionProvider>(pathProvider ?? "codex");
  const [internalSettingsOpen, setInternalSettingsOpen] = useState(false);
  const isSettingsOpen = settingsOpen ?? internalSettingsOpen;
  const setSettingsOpen = (next: boolean) => {
    if (settingsOpen === undefined) setInternalSettingsOpen(next);
    onSettingsOpenChange?.(next);
  };

  const activeProvider = pathProvider ?? lastProvider;
  const provider = providers.find((item) => item.id === activeProvider) ?? providers[0];
  const providerPath = providerDirectory(settings, provider.id);

  useEffect(() => {
    if (pathProvider) setLastProvider(pathProvider);
  }, [pathProvider]);

  const setOpenMobile = sidebar?.setOpenMobile;
  useEffect(() => {
    setOpenMobile?.(false);
  }, [location.pathname, setOpenMobile]);

  const switchProvider = (nextProvider: ProviderDefinition) => {
    const currentFeature = location.pathname.split("/").filter(Boolean)[1] ?? "sessions";
    const matchingFeature = nextProvider.items.find(
      (item) => item.to.split("/").filter(Boolean)[1] === currentFeature,
    );
    navigate(matchingFeature?.to ?? nextProvider.items[0].to);
    sidebar?.setOpenMobile(false);
  };

  const renderSidebarInner = (isMobileDrawer: boolean) => (
    <>
      <SidebarHeader className="relative flex h-14 flex-row items-center gap-2.5 border-b border-border/60 px-3.5 py-0 after:pointer-events-none after:absolute after:inset-x-0 after:-bottom-px after:h-px after:bg-gradient-to-r after:from-transparent after:via-border/40 after:to-transparent">
        <div className="relative flex h-8 w-8 shrink-0 items-center justify-center overflow-hidden rounded-lg bg-gradient-to-br from-foreground to-foreground/80 text-background shadow-[0_1px_2px_-1px_hsl(var(--foreground)/0.4),inset_0_1px_0_0_hsl(var(--background)/0.18)]">
          <span aria-hidden="true" className="absolute inset-0 bg-[radial-gradient(circle_at_30%_20%,hsl(var(--background)/0.18),transparent_55%)]" />
          <Terminal className="relative h-4 w-4" />
        </div>
        <div className="min-w-0 flex-1">
          <div className="truncate text-[13px] font-semibold leading-tight tracking-tight text-foreground">CC Sessions</div>
          <div className="mt-0.5 truncate text-[9.5px] font-semibold uppercase leading-tight tracking-[0.14em] text-muted-foreground/75">
            Multi-agent workspace
          </div>
        </div>
      </SidebarHeader>

      <SidebarContent className="gap-0 py-1">
        <SidebarGroup className="px-2 pb-1 pt-2.5">
          <div className="mb-1.5 flex items-center gap-2 px-2">
            <span aria-hidden="true" className={cn("h-1 w-1 shrink-0 rounded-full", accentDot[provider.id])} />
            <div className="text-[10px] font-semibold uppercase leading-none tracking-[0.14em] text-muted-foreground/75">
              Agent
            </div>
            <div aria-hidden="true" className="ml-1 h-px flex-1 bg-gradient-to-r from-border/60 via-border/30 to-transparent" />
          </div>
          <div role="tablist" aria-label="切换 Agent" className="space-y-0.5">
            {providers.map((item) => {
              const isActive = item.id === provider.id;
              const configured = item.id === "antigravity" || Boolean(providerDirectory(settings, item.id));
              return (
                <button
                  key={item.id}
                  type="button"
                  role="tab"
                  aria-selected={isActive}
                  onClick={() => switchProvider(item)}
                  className={cn(
                    "group/agent relative flex w-full items-center gap-2 rounded-md px-2 py-1.5 text-left text-[13px] transition-colors focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring",
                    isActive
                      ? cn(accentActiveTint[item.id], "font-semibold text-foreground")
                      : "font-medium text-foreground/80 hover:bg-muted/50 hover:text-foreground",
                    !configured && !isActive && "opacity-60",
                  )}
                >
                  <span
                    aria-hidden="true"
                    className={cn(
                      "absolute -left-[9px] top-1/2 h-4 w-[3px] -translate-y-1/2 rounded-r-full transition-all duration-200",
                      isActive ? cn(accentActiveBar[item.id], "scale-y-100 opacity-100") : cn(accentBar[item.id], "scale-y-50 opacity-0"),
                    )}
                  />
                  <ProviderMark provider={item} compact />
                  <span className="min-w-0 flex-1 truncate">{item.label}</span>
                  {isActive && (
                    <span
                      aria-hidden="true"
                      className={cn("h-1.5 w-1.5 shrink-0 rounded-full", accentDot[item.id])}
                    />
                  )}
                </button>
              );
            })}
          </div>
        </SidebarGroup>

        <NavGroup
          label="工具"
          accent={provider.id}
          items={provider.items}
          pathname={location.pathname}
          onNavigate={() => sidebar?.setOpenMobile(false)}
        />
        <NavGroup
          label="全局"
          accent="global"
          items={globalItems}
          pathname={location.pathname}
          onNavigate={() => sidebar?.setOpenMobile(false)}
        />
      </SidebarContent>

      <SidebarFooter className="gap-1.5 border-t border-border/60 p-2.5">
        {providerPath && <DirCard label={`${provider.label} 目录`} path={providerPath} accent={provider.id} />}
        <div className="mt-0.5 flex items-center gap-1">
          <ThemeToggle className="flex-1" />
          <Button
            variant="ghost"
            size="icon"
            aria-label="GitHub 项目主页"
            title="GitHub 项目主页"
            onClick={openRepositoryPage}
            className="h-9 w-9 shrink-0 rounded-lg border border-border/70 bg-muted/40 text-muted-foreground shadow-[inset_0_1px_0_0_hsl(var(--background)/0.6)] hover:border-border hover:bg-muted/60 hover:text-foreground dark:bg-muted/30 dark:shadow-[inset_0_1px_0_0_hsl(var(--background)/0.2)]"
          >
            <Github className="h-4 w-4" />
          </Button>
          <Button
            variant="ghost"
            size="icon"
            aria-label="设置"
            title="设置 (Ctrl + ,)"
            onClick={() => {
              if (isMobileDrawer) sidebar?.setOpenMobile(false);
              setSettingsOpen(true);
            }}
            className="h-9 w-9 shrink-0 rounded-lg border border-border/70 bg-muted/40 text-muted-foreground shadow-[inset_0_1px_0_0_hsl(var(--background)/0.6)] hover:border-border hover:bg-muted/60 hover:text-foreground dark:bg-muted/30 dark:shadow-[inset_0_1px_0_0_hsl(var(--background)/0.2)]"
          >
            <Settings className="h-4 w-4" />
          </Button>
        </div>
      </SidebarFooter>
    </>
  );

  return (
    <>
      <SidebarPrimitive
        collapsible="none"
        className="hidden w-56 shrink-0 border-r border-border/60 md:flex"
        style={{ "--sidebar-width": "14rem" } as React.CSSProperties}
      >
        {renderSidebarInner(false)}
      </SidebarPrimitive>

      {sidebar && (
        <Sheet open={sidebar.openMobile} onOpenChange={sidebar.setOpenMobile}>
          <SheetContent
            side="left"
            className="flex w-60 max-w-[82vw] flex-col gap-0 bg-sidebar p-0 text-sidebar-foreground md:hidden [&>button]:hidden"
          >
            <SheetHeader className="sr-only">
              <SheetTitle>导航菜单</SheetTitle>
              <SheetDescription>切换 Agent、功能页面与系统设置</SheetDescription>
            </SheetHeader>
            {renderSidebarInner(true)}
          </SheetContent>
        </Sheet>
      )}

      <SettingsSheet
        open={isSettingsOpen}
        onOpenChange={setSettingsOpen}
        trigger={null}
      />
    </>
  );
}

async function openRepositoryPage() {
  try {
    await api.openRepositoryPage();
  } catch (e: any) {
    toast.error("打开 GitHub 项目主页失败: " + String(e?.message ?? e));
  }
}

function ProviderMark({ provider, compact = false }: { provider: ProviderDefinition; compact?: boolean }) {
  const Icon = provider.icon;
  return (
    <span
      className={cn(
        "flex shrink-0 items-center justify-center rounded-md",
        compact ? "h-6 w-6" : "h-7 w-7",
        accentMark[provider.id],
      )}
    >
      <Icon className={compact ? "h-3.5 w-3.5" : "h-4 w-4"} />
    </span>
  );
}

function NavGroup({
  label,
  items,
  pathname,
  accent,
  onNavigate,
}: {
  label: string;
  items: NavItem[];
  pathname: string;
  accent: AccentKey;
  onNavigate?: () => void;
}) {
  return (
    <SidebarGroup className="px-2 pb-1 pt-2.5">
      <div className="mb-1.5 flex items-center gap-2 px-2">
        <span aria-hidden="true" className={cn("h-1 w-1 shrink-0 rounded-full", accentDot[accent])} />
        <div className="text-[10px] font-semibold uppercase leading-none tracking-[0.14em] text-muted-foreground/75">{label}</div>
        <div aria-hidden="true" className="ml-1 h-px flex-1 bg-gradient-to-r from-border/60 via-border/30 to-transparent" />
      </div>
      <SidebarMenu className="gap-0.5">
        {items.map((item) => {
          const isActive = item.to === "/stats" ? pathname === item.to : pathname.startsWith(item.to);
          const Icon = item.icon;
          return (
            <SidebarMenuItem key={item.to}>
              <SidebarMenuButton
                asChild
                isActive={isActive}
                className={cn(
                  "relative h-auto overflow-visible px-2.5 py-2 text-[13px] font-medium",
                  "data-[active=true]:bg-transparent data-[active=true]:hover:bg-transparent",
                )}
              >
                <NavLink to={item.to} end={false} onClick={onNavigate}>
                  <span aria-hidden="true" className={cn("absolute inset-0 rounded-md transition-opacity duration-200", accentActiveTint[accent], isActive ? "opacity-100" : "opacity-0")} />
                  <span
                    aria-hidden="true"
                    className={cn(
                      "absolute -left-[9px] top-1/2 h-5 w-[3px] -translate-y-1/2 rounded-r-full transition-all duration-200",
                      isActive ? cn(accentActiveBar[accent], "scale-y-100 opacity-100") : cn(accentBar[accent], "scale-y-50 opacity-0"),
                    )}
                  />
                  <Icon className={cn("relative h-4 w-4 shrink-0 transition-colors", isActive ? accentActiveIcon[accent] : "text-muted-foreground/80")} />
                  <span className={cn("relative truncate transition-colors", isActive ? "font-semibold text-foreground" : "text-foreground/85")}>{item.label}</span>
                </NavLink>
              </SidebarMenuButton>
            </SidebarMenuItem>
          );
        })}
      </SidebarMenu>
    </SidebarGroup>
  );
}

function DirCard({ label, path, accent }: { label: string; path: string; accent: AccentKey }) {
  return (
    <div className="group/dir relative overflow-hidden rounded-md border border-border/60 bg-muted/30 px-2 py-1.5 transition-colors hover:bg-muted/50" title={path}>
      <span aria-hidden="true" className={cn("absolute left-0 top-1/2 h-4 w-[2px] -translate-y-1/2 rounded-r-full opacity-70", accentBar[accent])} />
      <div className="flex items-center gap-1.5">
        <span aria-hidden="true" className={cn("h-1 w-1 shrink-0 rounded-full", accentDot[accent])} />
        <div className="text-[9.5px] font-semibold uppercase tracking-[0.12em] text-muted-foreground/80">{label}</div>
      </div>
      <div className="mt-0.5 truncate font-mono text-[10.5px] leading-snug text-foreground/70">{path}</div>
    </div>
  );
}

function providerFromPath(pathname: string): SessionProvider | null {
  const segment = pathname.split("/").filter(Boolean)[0];
  if (
    segment === "codex" ||
    segment === "claude" ||
    segment === "opencode" ||
    segment === "cursor" ||
    segment === "antigravity"
  ) {
    return segment;
  }
  return null;
}

function providerDirectory(
  settings: ReturnType<typeof useSettings.getState>["settings"],
  provider: SessionProvider,
): string {
  if (!settings) return "";
  if (provider === "claude") return settings.claude_dir;
  if (provider === "opencode") return settings.opencode_dir;
  if (provider === "cursor") return settings.cursor_dir;
  if (provider === "antigravity") {
    return settings.antigravity_dir || settings.antigravity_app_dir || "~/.gemini/antigravity";
  }
  return settings.codex_dir;
}
