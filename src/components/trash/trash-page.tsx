import { useEffect, useMemo, useRef, useState } from "react";
import { ArrowLeft, RefreshCw, RotateCcw, Trash2 } from "lucide-react";
import { toast } from "sonner";
import { openUrl } from "@tauri-apps/plugin-opener";
import { FileTile } from "@/components/common/file-icon";
import { ErrorView, InlineError, LoadingView, StateView } from "@/components/common/state-view";
import { TrashEmptyArt } from "@/components/common/illustrations";
import { BaiduSmsVerifyDialog } from "@/components/dialogs/baidu-sms-verify-dialog";
import { ConfirmDialog } from "@/components/dialogs/confirm-dialog";
import { PageHeader } from "@/components/layout/page-header";
import { Button } from "@/components/ui/button";
import { Checkbox } from "@/components/ui/checkbox";
import { ScrollArea } from "@/components/ui/scroll-area";
import { Separator } from "@/components/ui/separator";
import { ApiError, api, errorMessage } from "@/lib/api";
import { formatSize } from "@/lib/format";
import { cn } from "@/lib/utils";
import { useAppActions } from "@/store/app-store";
import type { DriveAccount, DriveFile } from "@/types/drive";

type Confirm = { type: "delete"; files: DriveFile[] } | { type: "empty" };

export function TrashPage({ drive, onBack }: { drive: DriveAccount; onBack: () => void }) {
  const { invalidateDrive, refreshQuota } = useAppActions();
  const [files, setFiles] = useState<DriveFile[] | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [loading, setLoading] = useState(false);
  const [reloadKey, setReloadKey] = useState(0);
  const [selected, setSelected] = useState<Set<string>>(() => new Set());
  const [busy, setBusy] = useState(false);
  // 弹窗关闭时保留内容，避免关闭动画期间标题闪空
  const [confirm, setConfirm] = useState<Confirm | null>(null);
  const [confirmOpen, setConfirmOpen] = useState(false);
  // 百度风控：短信验证对话框（passport getapi → 发送 → 校验）
  const [smsOpen, setSmsOpen] = useState(false);
  // 最近一次 run 的参数，短信验证通过后重放被风控拦下的操作
  const lastRunRef = useRef<Parameters<typeof run> | null>(null);
  // 网盘本身不支持回收站管理（蓝奏云 / 本地 / WebDAV 等）：按空态展示，不报错
  const [unsupported, setUnsupported] = useState(false);

  useEffect(() => {
    let cancelled = false;
    setLoading(true);
    setError(null);
    setUnsupported(false);
    api
      .listTrash(drive.id)
      .then(
        (list) => {
          if (cancelled) return;
          setFiles(list);
          // 列表变了，去掉已经不存在的选中项
          setSelected((prev) => new Set(list.filter((f) => prev.has(f.fid)).map((f) => f.fid)));
        },
        (e: unknown) => {
          if (cancelled) return;
          if (e instanceof ApiError && e.code === "unsupported") {
            setUnsupported(true);
          } else {
            setError(errorMessage(e));
          }
        },
      )
      .finally(() => !cancelled && setLoading(false));
    return () => {
      cancelled = true;
    };
  }, [drive.id, reloadKey]);

  // 最近删除的在前
  const sorted = useMemo(
    () => [...(files ?? [])].sort((a, b) => (b.time ?? "").localeCompare(a.time ?? "") || a.name.localeCompare(b.name)),
    [files],
  );
  const selectedFiles = sorted.filter((f) => selected.has(f.fid));
  const allSelected = sorted.length > 0 && selectedFiles.length === sorted.length;

  function reload() {
    setReloadKey((k) => k + 1);
  }

  function toggle(fid: string) {
    setSelected((prev) => {
      const next = new Set(prev);
      if (next.has(fid)) next.delete(fid);
      else next.add(fid);
      return next;
    });
  }

  function drop(fids: string[]) {
    const gone = new Set(fids);
    setFiles((list) => list?.filter((f) => !gone.has(f.fid)) ?? null);
    setSelected((prev) => new Set([...prev].filter((fid) => !gone.has(fid))));
  }

  async function run(action: () => Promise<void>, done: string, failed: string, fids: string[] | "all") {
    if (busy) return;
    lastRunRef.current = [action, done, failed, fids];
    setBusy(true);
    try {
      await action();
      if (fids === "all") {
        setFiles([]);
        setSelected(new Set());
      } else {
        drop(fids);
      }
      toast.success(done);
    } catch (e) {
      const message = errorMessage(e);
      toast.error(failed, { description: message });
      // 百度风控：弹出短信验证对话框，走 passport 的 getapi → 发送 → 校验协议
      if (drive.kind === "baidu" && message.includes("安全验证")) {
        setSmsOpen(true);
        return;
      }
      // 移动云盘的恢复 / 彻底删除端点未收录：一键打开网页版回收站，用网页会话完成
      if (drive.kind === "c139" && (message.includes("未收录") || message.includes("暂未支持"))) {
        toast.info("已在浏览器打开移动云盘网页版：请在「回收站」里完成操作，完成后回来刷新列表");
        void openUrl("https://yun.139.com/").catch(() => {});
        return;
      }
      // 部分成功时列表已经变了
      reload();
    } finally {
      setBusy(false);
    }
  }

  // 短信验证通过后重放刚才被风控拦下的操作
  function onSmsVerified() {
    toast.success("验证通过，正在重试");
    const last = lastRunRef.current;
    if (last) void run(...last);
  }

  function restore(targets: DriveFile[]) {
    const fids = targets.map((f) => f.fid);
    void run(
      async () => {
        try {
          await api.restoreFiles(drive.id, fids);
        } finally {
          invalidateDrive(drive.id);
        }
      },
      `已恢复 ${targets.length} 项`,
      "恢复失败",
      fids,
    );
  }

  function confirmAction() {
    if (!confirm) return;
    // 彻底删除后释放空间，顺便更新侧边栏的容量
    const refresh = () => refreshQuota(drive.id).catch(() => {});
    if (confirm.type === "empty") {
      void run(
        async () => {
          await api.emptyTrash(drive.id);
          void refresh();
        },
        "已清空回收站",
        "清空失败",
        "all",
      );
    } else {
      const fids = confirm.files.map((f) => f.fid);
      void run(
        async () => {
          await api.deleteForever(drive.id, fids);
          void refresh();
        },
        `已彻底删除 ${fids.length} 项`,
        "删除失败",
        fids,
      );
    }
  }

  function askConfirm(next: Confirm) {
    setConfirm(next);
    setConfirmOpen(true);
  }

  let content;
  if (unsupported) {
    content = <StateView art={<TrashEmptyArt />} title="暂未支持回收站" description="该网盘暂时没有回收站管理能力" />;
  } else if (files === null) {
    content = error ? <ErrorView message={error} onRetry={reload} /> : <LoadingView />;
  } else if (sorted.length === 0) {
    content = <StateView art={<TrashEmptyArt />} title="回收站是空的" description="删除的文件会先放在这里，可以随时恢复" />;
  } else {
    content = (
      <table className="w-full text-sm">
        <thead className="sticky top-0 z-10 bg-background text-xs text-muted-foreground">
          <tr className="border-b">
            <th className="w-10 px-3 py-2">
              <Checkbox
                aria-label="全选"
                checked={allSelected}
                onCheckedChange={(on) => setSelected(on ? new Set(sorted.map((f) => f.fid)) : new Set())}
              />
            </th>
            <th className="px-2 py-2 text-left font-medium">名称</th>
            <th className="w-28 px-2 py-2 text-right font-medium">大小</th>
            <th className="w-40 px-3 py-2 text-left font-medium">删除时间</th>
            <th className="w-24 px-3 py-2" />
          </tr>
        </thead>
        <tbody>
          {sorted.map((file) => {
            const checked = selected.has(file.fid);
            return (
              <tr
                key={file.fid}
                className={cn("group border-b hover:bg-muted/50", checked && "bg-muted")}
                onClick={() => toggle(file.fid)}
              >
                <td className="px-3 py-2">
                  <Checkbox
                    aria-label={`选择 ${file.name}`}
                    checked={checked}
                    onClick={(e) => e.stopPropagation()}
                    onCheckedChange={() => toggle(file.fid)}
                  />
                </td>
                <td className="max-w-0 px-2 py-2">
                  <div className="flex items-center gap-2">
                    <FileTile file={file} />
                    <span className="truncate" title={file.name}>
                      {file.name}
                    </span>
                  </div>
                </td>
                <td className="px-2 py-2 text-right text-muted-foreground tabular-nums">
                  {file.isDir ? "—" : formatSize(file.size)}
                </td>
                <td className="px-3 py-2 text-muted-foreground tabular-nums">{file.time ?? "—"}</td>
                <td className="px-3 py-2 text-right">
                  <Button
                    size="sm"
                    variant="ghost"
                    className="h-7 opacity-0 group-hover:opacity-100 focus-visible:opacity-100"
                    disabled={busy}
                    onClick={(e) => {
                      e.stopPropagation();
                      restore([file]);
                    }}
                  >
                    <RotateCcw />
                    恢复
                  </Button>
                </td>
              </tr>
            );
          })}
        </tbody>
      </table>
    );
  }

  return (
    <>
      <PageHeader>
        <h1 className="pointer-events-none truncate text-sm font-medium">{drive.name} · 回收站</h1>
      </PageHeader>

      <div className="flex h-11 shrink-0 items-center gap-2 border-b px-3">
        <Button size="sm" variant="ghost" onClick={onBack}>
          <ArrowLeft />
          返回网盘
        </Button>
        <Separator orientation="vertical" className="data-[orientation=vertical]:h-4" />
        {selectedFiles.length > 0 ? (
          <>
            <span className="text-sm text-muted-foreground">已选 {selectedFiles.length} 项</span>
            <Button size="sm" variant="outline" disabled={busy} onClick={() => restore(selectedFiles)}>
              <RotateCcw />
              恢复
            </Button>
            <Button
              size="sm"
              variant="destructive"
              disabled={busy}
              onClick={() => askConfirm({ type: "delete", files: selectedFiles })}
            >
              <Trash2 />
              彻底删除
            </Button>
            <Button size="sm" variant="ghost" onClick={() => setSelected(new Set())}>
              取消选择
            </Button>
          </>
        ) : (
          <span className="truncate text-xs text-muted-foreground">回收站中的文件可以恢复到原位置，彻底删除后无法找回</span>
        )}
        <div className="ml-auto flex shrink-0 items-center gap-1">
          {files && <span className="mr-1 text-xs text-muted-foreground">{files.length} 项</span>}
          <Button
            size="sm"
            variant="ghost"
            className="text-destructive"
            disabled={busy || !files?.length}
            onClick={() => askConfirm({ type: "empty" })}
          >
            清空回收站
          </Button>
          <Button size="icon" variant="ghost" className="size-8" aria-label="刷新" title="刷新" onClick={reload}>
            <RefreshCw className={cn(loading && "animate-spin")} />
          </Button>
        </div>
      </div>

      {error && files !== null && <InlineError message={error} />}
      <ScrollArea className="min-h-0 flex-1">{content}</ScrollArea>

      <BaiduSmsVerifyDialog
        open={smsOpen}
        onOpenChange={setSmsOpen}
        driveId={drive.id}
        onVerified={onSmsVerified}
      />

      <ConfirmDialog
        open={confirmOpen}
        onOpenChange={setConfirmOpen}
        title={
          confirm?.type === "empty"
            ? "清空回收站？"
            : confirm?.files.length === 1
              ? `彻底删除「${confirm.files[0].name}」？`
              : `彻底删除选中的 ${confirm?.type === "delete" ? confirm.files.length : 0} 项？`
        }
        description={
          confirm?.type === "empty"
            ? `回收站中的 ${files?.length ?? 0} 项将被彻底删除，无法找回。`
            : "彻底删除后无法找回。"
        }
        confirmText={confirm?.type === "empty" ? "清空" : "彻底删除"}
        destructive
        onConfirm={confirmAction}
      />
    </>
  );
}
