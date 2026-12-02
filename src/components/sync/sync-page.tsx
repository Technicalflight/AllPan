import { useEffect, useState } from "react";
import { open as pickFolder } from "@tauri-apps/plugin-dialog";
import { FolderSync, Pencil, Play, Plus, RefreshCw, Trash2 } from "lucide-react";
import { InlineError, StateView } from "@/components/common/state-view";
import { PageHeader } from "@/components/layout/page-header";
import { useAppState } from "@/store/app-store";
import { Button } from "@/components/ui/button";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog";
import { Checkbox } from "@/components/ui/checkbox";
import { Input } from "@/components/ui/input";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { api, errorMessage, onSyncProgress } from "@/lib/api";
import type { DriveAccount, SyncConflict, SyncDirection, SyncTask } from "@/types/drive";
import { FolderPickerDialog, type FolderTarget } from "@/components/dialogs/folder-picker-dialog";
import { cn } from "@/lib/utils";

const DIRECTION_LABEL: Record<SyncDirection, string> = {
  upload: "本地 → 网盘（备份）",
  download: "网盘 → 本地",
  twoWay: "双向同步",
};

const INTERVALS = [
  { value: 0, label: "仅手动" },
  { value: 30, label: "每 30 分钟" },
  { value: 60, label: "每 1 小时" },
  { value: 360, label: "每 6 小时" },
  { value: 720, label: "每 12 小时" },
  { value: 1440, label: "每天" },
];

/** 目录同步与备份：本地 ↔ 网盘增量同步 + 定时自动备份 */
export function SyncPage() {
  const [tasks, setTasks] = useState<SyncTask[] | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [editing, setEditing] = useState<SyncTask | null>(null);
  const [dialogOpen, setDialogOpen] = useState(false);
  // 正在同步的任务：taskId → 最新进度消息
  const [running, setRunning] = useState<Map<string, string>>(() => new Map());

  useEffect(() => {
    let cancelled = false;
    api
      .syncList()
      .then((tasks) => !cancelled && setTasks(tasks))
      .catch((e) => !cancelled && setError(errorMessage(e)));
    const unlisten = onSyncProgress((progress) => {
      if (progress.phase === "done" || progress.phase === "error") {
        setRunning((prev) => {
          const next = new Map(prev);
          next.delete(progress.taskId);
          return next;
        });
        setTasks((prev) =>
          prev
            ? prev.map((t) =>
                t.id === progress.taskId
                  ? {
                      ...t,
                      lastRun: Date.now(),
                      lastResult: progress.phase === "done" ? `✔ ${progress.message}` : `✘ ${progress.message}`,
                      lastCounts: progress.counts,
                    }
                  : t,
              )
            : prev,
        );
      } else {
        setRunning((prev) => {
          const next = new Map(prev);
          next.set(progress.taskId, progress.message);
          return next;
        });
      }
    });
    return () => {
      cancelled = true;
      void unlisten.then((fn) => fn());
    };
  }, []);

  async function runNow(task: SyncTask) {
    const ok = await api.syncRunNow(task.id);
    if (ok) setRunning((prev) => new Map(prev).set(task.id, "正在启动…"));
  }

  async function removeTask(task: SyncTask) {
    if (!window.confirm(`删除同步任务「${task.name}」？（不会删除已同步的文件）`)) return;
    try {
      await api.syncRemove(task.id);
      setTasks((prev) => (prev ?? []).filter((t) => t.id !== task.id));
    } catch (e) {
      setError(errorMessage(e));
    }
  }

  function onSaved(task: SyncTask) {
    setTasks((prev) => {
      const exists = (prev ?? []).some((t) => t.id === task.id);
      return exists ? (prev ?? []).map((t) => (t.id === task.id ? task : t)) : [...(prev ?? []), task];
    });
  }

  return (
    <div className="flex h-full min-h-0 flex-col">
      <PageHeader
        actions={
          <Button
            size="sm"
            onClick={() => {
              setEditing(null);
              setDialogOpen(true);
            }}
          >
            <Plus />
            新建同步
          </Button>
        }
      >
        <FolderSync className="size-4 shrink-0 text-muted-foreground" />
        <span className="truncate text-sm font-medium">目录同步与备份</span>
      </PageHeader>
      {error && (
        <div className="border-b bg-destructive/8 px-4 py-2 text-xs text-destructive">{error}</div>
      )}
      <div className="min-h-0 flex-1 overflow-y-auto p-4">
        {!tasks ? null : tasks.length === 0 ? (
          <StateView
            icon={FolderSync}
            title="还没有同步任务"
            description="把本地文件夹和网盘目录连起来：单向备份或双向同步，支持定时自动执行"
          />
        ) : (
          <div className="flex flex-col gap-3">
            {tasks.map((task) => (
              <TaskCard
                key={task.id}
                task={task}
                runningMessage={running.get(task.id)}
                onRun={() => void runNow(task)}
                onEdit={() => {
                  setEditing(task);
                  setDialogOpen(true);
                }}
                onRemove={() => void removeTask(task)}
                onToggleEnabled={() => void toggleEnabled(task)}
              />
            ))}
          </div>
        )}
      </div>
      <SyncTaskDialog
        open={dialogOpen}
        task={editing}
        onClose={() => setDialogOpen(false)}
        onSaved={onSaved}
      />
    </div>
  );

  async function toggleEnabled(task: SyncTask) {
    try {
      const saved = await api.syncSave({ ...task, enabled: !task.enabled });
      onSaved(saved);
    } catch (e) {
      setError(errorMessage(e));
    }
  }
}

function TaskCard({
  task,
  runningMessage,
  onRun,
  onEdit,
  onRemove,
  onToggleEnabled,
}: {
  task: SyncTask;
  runningMessage?: string;
  onRun: () => void;
  onEdit: () => void;
  onRemove: () => void;
  onToggleEnabled: () => void;
}) {
  const isRunning = runningMessage !== undefined;
  return (
    <section className={cn("rounded-lg border", !task.enabled && "opacity-60")}>
      <header className="flex items-center gap-2 border-b px-3 py-2">
        <span className="min-w-0 flex-1 truncate text-sm font-medium">{task.name}</span>
        <span className="rounded-full border px-2 py-0.5 text-xs text-muted-foreground">
          {DIRECTION_LABEL[task.direction]}
        </span>
        <label className="flex items-center gap-1.5 text-xs text-muted-foreground">
          <Checkbox checked={task.enabled} onCheckedChange={onToggleEnabled} aria-label="启用" />
          启用
        </label>
        <Button variant="ghost" size="sm" disabled={isRunning} onClick={onRun}>
          <Play />
          立即同步
        </Button>
        <Button variant="ghost" size="sm" onClick={onEdit} aria-label="编辑">
          <Pencil />
        </Button>
        <Button variant="ghost" size="sm" onClick={onRemove} aria-label="删除">
          <Trash2 />
        </Button>
      </header>
      <div className="flex flex-col gap-1 px-3 py-2 text-xs text-muted-foreground">
        <p className="truncate">
          本地 {task.localDir} ↔ 网盘 {task.remoteFid || "根目录"} · {task.mirror ? "镜像（对端多余文件会删除）" : "只增不删"}
        </p>
        <p>{INTERVALS.find((i) => i.value === task.intervalMin)?.label ?? `每 ${task.intervalMin} 分钟`}</p>
        {isRunning ? (
          <p className="text-foreground">{runningMessage}</p>
        ) : task.lastResult ? (
          <p>
            上次{task.lastRun ? `（${new Date(task.lastRun).toLocaleString()}）` : ""}：{task.lastResult}
          </p>
        ) : (
          <p>从未运行</p>
        )}
      </div>
    </section>
  );
}

function SyncTaskDialog({
  open,
  task,
  onClose,
  onSaved,
}: {
  open: boolean;
  task: SyncTask | null;
  onClose: () => void;
  onSaved: (task: SyncTask) => void;
}) {
  const state = useAppState();
  const [draft, setDraft] = useState<SyncTask>(task ?? blank());
  const [error, setError] = useState<string | null>(null);
  const [saving, setSaving] = useState(false);
  // 远程目录选择器
  const [picking, setPicking] = useState(false);
  const [pickerDrive, setPickerDrive] = useState<DriveAccount | null>(null);

  // task 引用变化（打开编辑）时重置草稿
  useEffect(() => {
    if (open) {
      setDraft(task ? { ...task } : blank());
      setError(null);
    }
  }, [open, task]);

  function set(patch: Partial<SyncTask>) {
    setDraft((prev) => ({ ...prev, ...patch }));
  }

  async function pickLocal() {
    const picked = await pickFolder({ directory: true });
    if (typeof picked === "string") set({ localDir: picked });
  }

  async function save() {
    setSaving(true);
    setError(null);
    try {
      const saved = await api.syncSave(draft);
      onSaved(saved);
      onClose();
    } catch (e) {
      setError(errorMessage(e));
    } finally {
      setSaving(false);
    }
  }

  const drive = state.drives.find((d) => d.id === draft.driveId) ?? state.drives[0];

  return (
    <Dialog open={open} onOpenChange={(o) => !o && onClose()}>
      <DialogContent className="sm:max-w-lg">
        <DialogHeader>
          <DialogTitle>{task ? "编辑同步任务" : "新建同步任务"}</DialogTitle>
          <DialogDescription>
            增量对比（大小 + 修改时间，60 秒容差），只传输变化的文件
          </DialogDescription>
        </DialogHeader>
        <div className="flex flex-col gap-3">
          <label className="flex flex-col gap-1 text-xs text-muted-foreground">
            任务名称
            <Input value={draft.name} placeholder="如：照片备份" onChange={(e) => set({ name: e.target.value })} />
          </label>
          {/* 不能用 label 包 Select：label 会把整块区域的点击转发给内部按钮，
              点右侧空白也会拉起下拉框 */}
          <div className="flex flex-col gap-1 text-xs text-muted-foreground">
            网盘
            <Select
              value={draft.driveId || (drive?.id ?? undefined)}
              onValueChange={(v) => set({ driveId: v ?? "", remoteFid: "" })}
            >
              <SelectTrigger>
                <SelectValue placeholder="选择网盘" />
              </SelectTrigger>
              <SelectContent>
                {state.drives.map((d) => (
                  <SelectItem key={d.id} value={d.id}>
                    {d.name}
                  </SelectItem>
                ))}
              </SelectContent>
            </Select>
          </div>
          <div className="flex flex-col gap-1 text-xs text-muted-foreground">
            本地目录
            <div className="flex gap-2">
              <Input value={draft.localDir} placeholder="C:\Users\me\Photos" onChange={(e) => set({ localDir: e.target.value })} />
              <Button variant="outline" onClick={() => void pickLocal()}>
                浏览
              </Button>
            </div>
          </div>
          <div className="flex flex-col gap-1 text-xs text-muted-foreground">
            网盘目录
            <div className="flex gap-2">
              <Input
                value={draft.remoteFid}
                placeholder="留空 = 网盘根目录"
                onChange={(e) => set({ remoteFid: e.target.value })}
              />
              <Button
                variant="outline"
                disabled={!drive}
                onClick={() => {
                  if (!drive) return;
                  setPickerDrive(drive);
                  setPicking(true);
                }}
              >
                选择
              </Button>
            </div>
          </div>
          <div className="flex flex-col gap-1 text-xs text-muted-foreground">
            方向
            <Select value={draft.direction} onValueChange={(v) => set({ direction: v as SyncDirection })}>
              <SelectTrigger>
                <SelectValue />
              </SelectTrigger>
              <SelectContent>
                {Object.entries(DIRECTION_LABEL).map(([value, label]) => (
                  <SelectItem key={value} value={value}>
                    {label}
                  </SelectItem>
                ))}
              </SelectContent>
            </Select>
          </div>
          <div className="flex flex-col gap-1 text-xs text-muted-foreground">
            定时
            <Select value={String(draft.intervalMin)} onValueChange={(v) => set({ intervalMin: Number(v) })}>
              <SelectTrigger>
                <SelectValue />
              </SelectTrigger>
              <SelectContent>
                {INTERVALS.map((i) => (
                  <SelectItem key={i.value} value={String(i.value)}>
                    {i.label}
                  </SelectItem>
                ))}
              </SelectContent>
            </Select>
          </div>
          {draft.direction === "twoWay" && (
            <div className="flex flex-col gap-1 text-xs text-muted-foreground">
              双向冲突策略
              <Select value={draft.conflict} onValueChange={(v) => set({ conflict: v as SyncConflict })}>
                <SelectTrigger>
                  <SelectValue />
                </SelectTrigger>
                <SelectContent>
                  <SelectItem value="newerWins">较新的一方覆盖</SelectItem>
                  <SelectItem value="keepBoth">两边都保留（冲突副本加后缀）</SelectItem>
                </SelectContent>
              </Select>
            </div>
          )}
          <label className="flex items-center gap-2 text-xs text-muted-foreground">
            <Checkbox
              checked={draft.mirror}
              onCheckedChange={(checked) => set({ mirror: checked === true })}
              aria-label="镜像"
            />
            镜像：对端不存在的文件跟着删除（关闭则只增不删）
          </label>
          {error && <InlineError message={error} />}
          <div className="flex justify-end gap-2">
            <Button variant="outline" onClick={onClose}>
              取消
            </Button>
            <Button disabled={saving || !draft.name.trim() || !draft.localDir.trim()} onClick={() => void save()}>
              <RefreshCw />
              保存
            </Button>
          </div>
        </div>
      </DialogContent>
      {pickerDrive && (
        <FolderPickerDialog
          open={picking}
          onOpenChange={setPicking}
          drive={pickerDrive}
          mode="save"
          files={[]}
          sourceFid=""
          onConfirm={async (target: FolderTarget) => {
            set({ driveId: pickerDrive.id, remoteFid: target.fid });
            setPicking(false);
          }}
        />
      )}
    </Dialog>
  );
}

function blank(): SyncTask {
  return {
    id: "",
    name: "",
    driveId: "",
    remoteFid: "",
    localDir: "",
    direction: "upload",
    mirror: false,
    conflict: "newerWins",
    intervalMin: 0,
    enabled: true,
    lastRun: 0,
    lastResult: null,
    lastCounts: null,
  };
}
