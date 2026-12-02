import { memo, useState } from "react";
import { revealItemInDir } from "@tauri-apps/plugin-opener";
import {
  ArrowDownToLine,
  ArrowRightLeft,
  ArrowUpFromLine,
  CircleCheck,
  ExternalLink,
  FolderOpen,
  Pause,
  Play,
  RotateCw,
  X,
} from "lucide-react";
import { toast } from "sonner";
import { FileTile } from "@/components/common/file-icon";
import { StateView } from "@/components/common/state-view";
import { HistoryEmptyArt, TransfersIdleArt } from "@/components/common/illustrations";
import { PageHeader } from "@/components/layout/page-header";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { ScrollArea } from "@/components/ui/scroll-area";
import { Tabs, TabsContent, TabsList, TabsTrigger } from "@/components/ui/tabs";
import { ToggleGroup, ToggleGroupItem } from "@/components/ui/toggle-group";
import { api, errorMessage } from "@/lib/api";
import { formatSize, formatSpeed } from "@/lib/format";
import { cn } from "@/lib/utils";
import { useAppState, useTransfers, useAppActions } from "@/store/app-store";
import type { TransferTask } from "@/types/drive";

export function TransferList() {
  const state = useAppState();
  const transfers = useTransfers();
  const { toggleTransfer, removeTransfer, clearDone, pauseAll, resumeAll } = useAppActions();
  const { drives } = state;
  const active = transfers.filter((t) => t.status !== "done");
  const [currentTab, setCurrentTab] = useState<"active" | "done">("active");
  const [historyFilter, setHistoryFilter] = useState<"all" | TransferTask["direction"]>("all");
  // 传输历史：新完成的排在前面，没有完成时间的旧记录排在最后
  const done = transfers
    .filter((t) => t.status === "done")
    .sort((a, b) => (b.finishedAt ?? "").localeCompare(a.finishedAt ?? ""));
  const history = historyFilter === "all" ? done : done.filter((t) => t.direction === historyFilter);
  const totalSpeed = transfers.reduce((sum, t) => sum + (t.status === "running" ? t.speed : 0), 0);
  const canPause = active.some((t) => t.status === "running" || t.status === "waiting");
  const canResume = active.some((t) => t.status === "paused" || t.status === "failed");
  const driveName = (id: string) => drives.find((d) => d.id === id)?.name ?? "已移除的网盘";

  return (
    <>
      <PageHeader>
        <h1 className="pointer-events-none text-sm font-medium">传输列表</h1>
      </PageHeader>
      <Tabs
        value={currentTab}
        onValueChange={(v) => setCurrentTab(v as "active" | "done")}
        className="min-h-0 flex-1 gap-0"
      >
        <div className="flex h-12 shrink-0 items-center gap-3 border-b px-3">
          <TabsList>
            <TabsTrigger value="active">
              进行中
              <Badge variant="secondary" className="tabular-nums">
                {active.length}
              </Badge>
            </TabsTrigger>
            <TabsTrigger value="done">
              传输历史
              <Badge variant="secondary" className="tabular-nums">
                {done.length}
              </Badge>
            </TabsTrigger>
          </TabsList>
          {currentTab === "done" && done.length > 0 && (
            <ToggleGroup
              value={[historyFilter]}
              onValueChange={(v) => v[0] && setHistoryFilter(v[0] as "all" | TransferTask["direction"])}
              variant="outline"
              size="sm"
              spacing={0}
            >
              <ToggleGroupItem value="all">全部</ToggleGroupItem>
              <ToggleGroupItem value="download">下载</ToggleGroupItem>
              <ToggleGroupItem value="upload">上传</ToggleGroupItem>
              <ToggleGroupItem value="cross">跨盘</ToggleGroupItem>
            </ToggleGroup>
          )}
          {totalSpeed > 0 && (
            <span className="inline-flex items-center gap-1.5 rounded-full bg-primary/10 px-2.5 py-1 text-xs font-medium text-primary tabular-nums">
              <span className="relative flex size-1.5">
                <span className="absolute inline-flex size-full animate-ping rounded-full bg-primary opacity-60" />
                <span className="relative inline-flex size-1.5 rounded-full bg-primary" />
              </span>
              {formatSpeed(totalSpeed)}
            </span>
          )}
          <div className="ml-auto flex items-center gap-1">
            <Button size="sm" variant="ghost" disabled={!canResume} onClick={resumeAll}>
              <Play />
              全部开始
            </Button>
            <Button size="sm" variant="ghost" disabled={!canPause} onClick={pauseAll}>
              <Pause />
              全部暂停
            </Button>
            <Button size="sm" variant="ghost" disabled={done.length === 0} onClick={clearDone}>
              清空历史
            </Button>
          </div>
        </div>
        {(["active", "done"] as const).map((tab) => {
          const list = tab === "active" ? active : history;
          return (
            <TabsContent key={tab} value={tab} className="min-h-0 flex-1">
              <ScrollArea className="h-full">
                {list.length === 0 ? (
                  <StateView
                    art={tab === "active" ? <TransfersIdleArt /> : <HistoryEmptyArt />}
                    title={tab === "active" ? "没有进行中的任务" : "还没有传输记录"}
                    description={tab === "active" ? "在网盘里选择文件下载，或把本地文件拖进文件列表上传" : undefined}
                  />
                ) : (
                  <div className="space-y-2 p-3">
                    {list.map((task) => (
                      <TransferRow
                        key={task.id}
                        task={task}
                        driveName={driveName(task.driveId)}
                        onToggle={toggleTransfer}
                        onRemove={removeTransfer}
                      />
                    ))}
                  </div>
                )}
              </ScrollArea>
            </TabsContent>
          );
        })}
      </Tabs>
    </>
  );
}

const STATUS_TEXT: Record<TransferTask["status"], string> = {
  waiting: "等待中",
  running: "",
  paused: "已暂停",
  failed: "传输失败",
  done: "已完成",
};

/** 进度条颜色随状态变化 */
const BAR_CLASS: Record<TransferTask["status"], string> = {
  waiting: "bg-muted-foreground/40",
  running: "bg-primary",
  paused: "bg-amber-500",
  failed: "bg-destructive",
  done: "bg-success",
};

// 进度事件每秒多次推送：行组件 memo 化后只有任务本身变化的行重渲染；
// 回调直接传 actions（引用稳定），闭包在行内部建
const TransferRow = memo(function TransferRow({
  task,
  driveName,
  onToggle,
  onRemove,
}: {
  task: TransferTask;
  driveName: string;
  onToggle: (id: string) => void;
  onRemove: (id: string) => void;
}) {
  const percent = task.size > 0 ? Math.min(100, (task.transferred / task.size) * 100) : 100;
  const upload = task.direction === "upload";
  const cross = task.direction === "cross";
  const DirectionIcon = cross ? ArrowRightLeft : upload ? ArrowUpFromLine : ArrowDownToLine;
  const pausable = task.status === "running" || task.status === "waiting";
  const ToggleIcon = pausable ? Pause : task.status === "failed" ? RotateCw : Play;
  const toggleLabel = pausable ? "暂停" : task.status === "failed" ? "重试" : "继续";
  const failed = task.status === "failed";

  return (
    <div
      className={cn(
        "group/task motion-enter flex items-center gap-3 rounded-xl border bg-card px-3 py-2.5 shadow-(--shadow-soft) transition-[border-color,background-color,box-shadow] duration-200 hover:border-foreground/15 hover:shadow-(--shadow-lift)",
        failed && "border-destructive/30 bg-destructive/3",
      )}
    >
      <div className="relative">
        <FileTile file={{ name: task.name, isDir: false }} size="md" />
        <span
          className={cn(
            "absolute -right-1 -bottom-1 flex size-4 items-center justify-center rounded-full text-white ring-2 ring-card",
            upload ? "bg-emerald-500" : cross ? "bg-violet-500" : "bg-primary",
          )}
          title={upload ? "上传" : cross ? "跨盘转存" : "下载"}
        >
          <DirectionIcon className="size-2.5 stroke-3" />
        </span>
      </div>
      <div className="min-w-0 flex-1 space-y-1.5">
        <div className="flex items-center gap-2 text-sm">
          <span className="truncate font-medium" title={task.name}>
            {task.name}
          </span>
          {cross && task.sourceName && (
            <Badge variant="outline" className="shrink-0 bg-violet-500/8 font-normal text-violet-600 dark:text-violet-400">
              从 {task.sourceName}
            </Badge>
          )}
          <Badge variant="outline" className="shrink-0 font-normal text-muted-foreground">
            {driveName}
          </Badge>
        </div>
        {task.status !== "done" && (
          <div className="h-1.5 w-full overflow-hidden rounded-full bg-muted">
            <div
              className={cn(
                "relative h-full overflow-hidden rounded-full transition-[width,background-color] duration-500 ease-out",
                BAR_CLASS[task.status],
                task.status === "running" && !task.hashing && "progress-shimmer",
                (task.hashing || task.status === "waiting") && "progress-stripes",
              )}
              style={{ width: `${percent}%` }}
            />
          </div>
        )}
        <div className="flex justify-between gap-3 text-xs text-muted-foreground tabular-nums">
          <span className="shrink-0">
            {task.status === "done"
              ? formatSize(task.size)
              : `${formatSize(task.transferred)} / ${formatSize(task.size)} · ${percent.toFixed(0)}%`}
          </span>
          <span
            className={cn(
              "truncate",
              failed && "text-destructive",
              task.status === "running" && !task.hashing && "font-medium text-foreground",
              task.status === "done" && "inline-flex items-center gap-1 text-success",
            )}
            title={task.error}
          >
            {task.status === "done" && <CircleCheck className="motion-pop size-3.5" />}
            {task.status === "running"
              ? task.hashing
                ? "正在计算校验值…"
                : formatSpeed(task.speed)
              : failed && task.error
                ? task.error
                : task.status === "done" && task.finishedAt
                  ? `${task.finishedAt} 完成`
                  : STATUS_TEXT[task.status]}
          </span>
        </div>
      </div>
      <div className="flex shrink-0 gap-0.5">
        {task.status === "done" && task.path && task.direction === "download" && (
          <Button
            size="icon-sm"
            variant="ghost"
            aria-label="打开文件"
            title="打开文件"
            onClick={() => {
              api.openTransferFile(task.id).catch((e: unknown) =>
                toast.error("无法打开文件", { description: errorMessage(e) }),
              );
            }}
          >
            <ExternalLink />
          </Button>
        )}
        {task.status === "done" && task.path && (
          <Button
            size="icon-sm"
            variant="ghost"
            aria-label="打开所在文件夹"
            title="打开所在文件夹"
            onClick={() => {
              revealItemInDir(task.path!).catch((e: unknown) =>
                toast.error("无法打开文件夹", { description: errorMessage(e) }),
              );
            }}
          >
            <FolderOpen />
          </Button>
        )}
        {task.status !== "done" && (
          <Button
            size="icon-sm"
            variant={failed ? "outline" : "ghost"}
            aria-label={toggleLabel}
            title={toggleLabel}
            onClick={() => onToggle(task.id)}
          >
            <ToggleIcon />
          </Button>
        )}
        <Button
          size="icon-sm"
          variant="ghost"
          aria-label="移除"
          title="移除"
          className="text-muted-foreground hover:text-destructive"
          onClick={() => onRemove(task.id)}
        >
          <X />
        </Button>
      </div>
    </div>
  );
}
);
