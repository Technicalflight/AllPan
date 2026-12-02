import { useState } from "react";
import { ArrowDownUp, Bot, CopyX, Ellipsis, FolderSync, Gauge, Link2, Network, Plus, Search, Settings, Share2, Trash, Trash2, ArchiveRestore } from "lucide-react";
import { toast } from "sonner";
import { DriveBackdrop, DriveIcon } from "@/components/common/file-icon";
import { ConfirmDialog } from "@/components/dialogs/confirm-dialog";
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuTrigger,
} from "@/components/ui/dropdown-menu";
import {
  Sidebar,
  SidebarContent,
  SidebarFooter,
  SidebarGroup,
  SidebarGroupAction,
  SidebarGroupContent,
  SidebarGroupLabel,
  SidebarMenu,
  SidebarMenuAction,
  SidebarMenuBadge,
  SidebarMenuButton,
  SidebarMenuItem,
  SidebarRail,
} from "@/components/ui/sidebar";
import { errorMessage } from "@/lib/api";
import { DRIVE_KINDS } from "@/lib/drive-kinds";
import { formatSize } from "@/lib/format";
import { cn } from "@/lib/utils";
import { useAppState, useTransfers, useAppActions } from "@/store/app-store";
import type { AppView, DriveAccount } from "@/types/drive";

/** 侧边栏底部的图标按钮，只显示图标，名字放在提示里；push 表示从这一项开始靠右 */
const FOOTER_ITEMS = [
  { type: "settings", label: "设置", icon: Settings, push: false },
  { type: "mcp", label: "AI 接入（MCP）", icon: Bot, push: true },
  { type: "hub", label: "集中盘", icon: Network, push: false },
] as const;

interface AppSidebarProps {
  view: AppView;
  onViewChange: (view: AppView) => void;
  onAddDrive: () => void;
}

export function AppSidebar({ view, onViewChange, onAddDrive }: AppSidebarProps) {
  const state = useAppState();
  const transfers = useTransfers();
  const { removeDrive } = useAppActions();
  const [removeTarget, setRemoveTarget] = useState<DriveAccount | null>(null);
  const [confirmOpen, setConfirmOpen] = useState(false);
  // 网盘的文件页和回收站页都算选中这个网盘
  const viewDriveId = view.type === "drive" || view.type === "trash" ? view.driveId : undefined;
  const activeDrive = state.drives.find((d) => d.id === viewDriveId);
  const activeTransfers = transfers.filter((t) => t.status !== "done").length;
  const transferring = transfers.some((t) => t.status === "running");

  return (
    // 侧边栏是 fixed 定位，需要让出顶部自绘标题栏的高度
    <Sidebar collapsible="icon" className="top-(--titlebar-height) h-[calc(100svh-var(--titlebar-height))]">
      <SidebarContent>
        {/* 工具组放上面：固定数量的常用入口始终可见；网盘列表长，放在下方自然滚动 */}
        <SidebarGroup>
          <SidebarGroupLabel>工具</SidebarGroupLabel>
          <SidebarGroupContent>
            <SidebarMenu>
              <SidebarMenuItem>
                <SidebarMenuButton
                  tooltip="跨盘搜索"
                  isActive={view.type === "aggregateSearch"}
                  onClick={() => onViewChange({ type: "aggregateSearch", keyword: "" })}
                >
                  <Search />
                  <span>跨盘搜索</span>
                </SidebarMenuButton>
              </SidebarMenuItem>
              <SidebarMenuItem>
                <SidebarMenuButton
                  tooltip="回收站聚合"
                  isActive={view.type === "aggregateTrash"}
                  onClick={() => onViewChange({ type: "aggregateTrash" })}
                >
                  <ArchiveRestore />
                  <span>回收站聚合</span>
                </SidebarMenuButton>
              </SidebarMenuItem>
              <SidebarMenuItem>
                <SidebarMenuButton
                  tooltip="重复文件清理"
                  isActive={view.type === "duplicates"}
                  onClick={() => onViewChange({ type: "duplicates" })}
                >
                  <CopyX />
                  <span>重复清理</span>
                </SidebarMenuButton>
              </SidebarMenuItem>
              <SidebarMenuItem>
                <SidebarMenuButton tooltip="容量中心" isActive={view.type === "space"} onClick={() => onViewChange({ type: "space" })}>
                  <Gauge />
                  <span>容量中心</span>
                </SidebarMenuButton>
              </SidebarMenuItem>
              <SidebarMenuItem>
                <SidebarMenuButton
                  tooltip="解析分享链接"
                  isActive={view.type === "shareLink"}
                  onClick={() => onViewChange({ type: "shareLink" })}
                >
                  <Link2 />
                  <span>解析分享链接</span>
                </SidebarMenuButton>
              </SidebarMenuItem>
              <SidebarMenuItem>
                <SidebarMenuButton
                  tooltip="分享中心"
                  isActive={view.type === "shareCenter"}
                  onClick={() => onViewChange({ type: "shareCenter" })}
                >
                  <Share2 />
                  <span>分享中心</span>
                </SidebarMenuButton>
              </SidebarMenuItem>
              <SidebarMenuItem>
                <SidebarMenuButton
                  tooltip="目录同步与备份"
                  isActive={view.type === "sync"}
                  onClick={() => onViewChange({ type: "sync" })}
                >
                  <FolderSync />
                  <span>目录同步</span>
                </SidebarMenuButton>
              </SidebarMenuItem>
              <SidebarMenuItem>
                <SidebarMenuButton
                  tooltip="传输列表"
                  isActive={view.type === "transfers"}
                  onClick={() => onViewChange({ type: "transfers" })}
                >
                  <ArrowDownUp className={cn(transferring && "animate-pulse text-primary")} />
                  <span>传输列表</span>
                </SidebarMenuButton>
                {activeTransfers > 0 && (
                  // 数字变化时换 key，重新播放弹出动画
                  <SidebarMenuBadge
                    key={activeTransfers}
                    className={cn("motion-pop", transferring && "rounded-full bg-primary/12 text-primary")}
                  >
                    {activeTransfers}
                  </SidebarMenuBadge>
                )}
              </SidebarMenuItem>
            </SidebarMenu>
          </SidebarGroupContent>
        </SidebarGroup>

        <SidebarGroup>
          <SidebarGroupLabel>网盘</SidebarGroupLabel>
          <SidebarGroupAction title="添加网盘" onClick={onAddDrive}>
            <Plus />
            <span className="sr-only">添加网盘</span>
          </SidebarGroupAction>
          <SidebarGroupContent>
            {/* 网盘卡片之间留出间距，折叠成图标时收紧 */}
            <SidebarMenu className="gap-1.5 group-data-[collapsible=icon]:gap-1">
              {state.drives.map((drive) => (
                <SidebarMenuItem key={drive.id}>
                  <SidebarMenuButton
                    size="lg"
                    tooltip={drive.name}
                    isActive={viewDriveId === drive.id}
                    onClick={() => onViewChange({ type: "drive", driveId: drive.id })}
                    className="group/drive relative isolate overflow-hidden border border-transparent data-active:border-primary/20 data-active:shadow-(--shadow-soft) group-data-[collapsible=icon]:justify-center group-data-[collapsible=icon]:border-0"
                  >
                    <DriveBackdrop kind={drive.kind} className="group-data-[collapsible=icon]:hidden" />
                    <DriveIcon
                      kind={drive.kind}
                      className="size-7 shadow-sm ring-1 ring-black/5 group-data-[collapsible=icon]:size-4 dark:ring-white/10"
                    />
                    {/* 折叠后按钮只有 32px 宽且 lg 尺寸去掉了内边距，文字会挤在图标右边露出来，需要显式隐藏 */}
                    <div className="grid min-w-0 flex-1 leading-tight group-data-[collapsible=icon]:hidden">
                      <span className="truncate font-medium">{drive.name}</span>
                      <span className="truncate text-[11px] text-muted-foreground tabular-nums">
                        {drive.total > 0
                          ? `${formatSize(drive.used)} / ${formatSize(drive.total)}`
                          : DRIVE_KINDS[drive.kind].label}
                      </span>
                    </div>
                  </SidebarMenuButton>
                  <DropdownMenu>
                    <DropdownMenuTrigger render={<SidebarMenuAction showOnHover aria-label="网盘操作" />}>
                      <Ellipsis />
                    </DropdownMenuTrigger>
                    <DropdownMenuContent side="right" align="start">
                      <DropdownMenuItem onClick={() => onViewChange({ type: "trash", driveId: drive.id })}>
                        <Trash />
                        回收站
                      </DropdownMenuItem>
                      <DropdownMenuItem
                        variant="destructive"
                        onClick={() => {
                          setRemoveTarget(drive);
                          setConfirmOpen(true);
                        }}
                      >
                        <Trash2 />
                        移除网盘
                      </DropdownMenuItem>
                    </DropdownMenuContent>
                  </DropdownMenu>
                </SidebarMenuItem>
              ))}
              {state.drives.length === 0 && (
                <SidebarMenuItem>
                  <SidebarMenuButton tooltip="添加网盘" onClick={onAddDrive} className="text-muted-foreground">
                    <Plus />
                    <span>添加网盘</span>
                  </SidebarMenuButton>
                </SidebarMenuItem>
              )}
            </SidebarMenu>
          </SidebarGroupContent>
        </SidebarGroup>
      </SidebarContent>

      <SidebarFooter>
        {activeDrive && activeDrive.total > 0 && <QuotaCard drive={activeDrive} />}
        {/* 底部一行小图标；折叠后侧边栏只有一个图标宽，改成竖排 */}
        <SidebarMenu className="flex-row gap-1 group-data-[collapsible=icon]:flex-col">
          {FOOTER_ITEMS.map(({ type, label, icon: Icon, push }) => (
            <SidebarMenuItem key={type} className={cn(push && "ml-auto group-data-[collapsible=icon]:ml-0")}>
              {/* 展开时侧边栏自带的 tooltip 不显示，用 title 兜底 */}
              <SidebarMenuButton
                tooltip={label}
                title={label}
                aria-label={label}
                isActive={view.type === type}
                onClick={() => onViewChange({ type })}
                className="size-8 justify-center p-0"
              >
                <Icon />
              </SidebarMenuButton>
            </SidebarMenuItem>
          ))}
        </SidebarMenu>
      </SidebarFooter>
      <SidebarRail />

      <ConfirmDialog
        open={confirmOpen}
        onOpenChange={setConfirmOpen}
        title={`移除「${removeTarget?.name ?? ""}」？`}
        description="移除后需要重新登录才能访问，网盘中的文件不受影响。"
        confirmText="移除"
        destructive
        onConfirm={() => {
          if (!removeTarget) return;
          const target = removeTarget;
          removeDrive(target.id).then(
            () => toast.success(`已移除「${target.name}」`),
            (e: unknown) => toast.error("移除失败", { description: errorMessage(e) }),
          );
        }}
      />
    </Sidebar>
  );
}

/** 当前网盘的容量卡片；用量超过 90% 时进度条变红提醒 */
function QuotaCard({ drive }: { drive: DriveAccount }) {
  const ratio = Math.min(1, drive.used / drive.total);
  const percent = ratio * 100;
  return (
    <div className="mx-1 space-y-2 rounded-lg border border-sidebar-border bg-background/60 p-2.5 shadow-(--shadow-soft) group-data-[collapsible=icon]:hidden">
      <div className="flex items-center gap-2">
        <DriveIcon kind={drive.kind} className="size-4" />
        <span className="min-w-0 flex-1 truncate text-xs font-medium">{drive.name}</span>
        <span className={cn("text-[11px] font-medium tabular-nums", ratio > 0.9 ? "text-destructive" : "text-muted-foreground")}>
          {percent.toFixed(0)}%
        </span>
      </div>
      <div className="h-1.5 overflow-hidden rounded-full bg-muted">
        <div
          className={cn(
            "h-full rounded-full transition-[width] duration-700",
            ratio > 0.9 ? "bg-destructive" : "bg-linear-to-r from-primary to-indigo-500",
          )}
          style={{ width: `${Math.max(percent, 2)}%` }}
        />
      </div>
      <p className="text-[11px] text-muted-foreground tabular-nums">
        已用 {formatSize(drive.used)}，共 {formatSize(drive.total)}
      </p>
    </div>
  );
}
