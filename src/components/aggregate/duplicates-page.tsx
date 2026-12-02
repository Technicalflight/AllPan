import { useEffect, useMemo, useRef, useState } from "react";
import { listen } from "@tauri-apps/api/event";
import { CopyX, RefreshCw, Trash2 } from "lucide-react";
import { ErrorView, InlineError, StateView } from "@/components/common/state-view";
import { PageHeader } from "@/components/layout/page-header";
import { Button } from "@/components/ui/button";
import { Checkbox } from "@/components/ui/checkbox";
import { ScrollArea } from "@/components/ui/scroll-area";
import { Progress } from "@/components/ui/progress";
import { api, errorMessage, type DuplicatesReport, type DuplicateFile } from "@/lib/api";
import { formatSize } from "@/lib/format";
import { cn } from "@/lib/utils";

/** 跨盘重复文件清理：按（文件名, 大小）分组，勾选多余副本一键删除 */
export function DuplicatesPage() {
  const [report, setReport] = useState<DuplicatesReport | null>(null);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [reloadKey, setReloadKey] = useState(0);
  // 重新扫描按钮强制绕过 10 分钟树缓存；删除成功后本地摘除（不触发重扫）
  const forceRef = useRef(false);
  // 勾选待删除的副本：driveId:fid
  const [selected, setSelected] = useState<Set<string>>(() => new Set());
  const [busy, setBusy] = useState(false);
  // 扫描进度：事件驱动（每个网盘扫完 +1）
  const [progress, setProgress] = useState({ total: 0, completed: 0, scanned: 0 });

  useEffect(() => {
    let cancelled = false;
    setLoading(true);
    setError(null);
    setProgress({ total: 0, completed: 0, scanned: 0 });
    // 监听后端进度事件：每个网盘扫完发一次
    const unlisten = listen<{
      total: number;
      completed: number;
      scanned: number;
      driveName: string;
      ok: boolean;
    }>("aggregate://duplicates-progress", (e) => {
      if (!cancelled) setProgress(e.payload);
    });
    api
      .duplicatesAll(forceRef.current)
      .finally(() => {
        if (!cancelled) forceRef.current = false;
      })
      .then((report) => {
        if (!cancelled) setReport(report);
      })
      .catch((e) => {
        if (!cancelled) setError(errorMessage(e));
      })
      .finally(() => {
        if (!cancelled) setLoading(false);
      });
    return () => {
      cancelled = true;
      unlisten.then((fn) => fn());
    };
  }, [reloadKey]);

  const selectedByDrive = useMemo(() => {
    const map = new Map<string, string[]>();
    for (const key of selected) {
      const [driveId, fid] = splitKey(key);
      const list = map.get(driveId) ?? [];
      list.push(fid);
      map.set(driveId, list);
    }
    return map;
  }, [selected]);

  const selectedSize = useMemo(() => {
    if (!report) return 0;
    let size = 0;
    for (const group of report.groups) {
      for (const file of group.files) {
        if (selected.has(fileKey(file))) size += file.size;
      }
    }
    return size;
  }, [report, selected]);

  function toggle(file: DuplicateFile) {
    const key = fileKey(file);
    setSelected((prev) => {
      const next = new Set(prev);
      if (next.has(key)) {
        next.delete(key);
      } else {
        next.add(key);
      }
      return next;
    });
  }

  async function deleteSelected() {
    if (!window.confirm(`确定删除选中的 ${selected.size} 个重复文件吗？删除后可在对应网盘回收站恢复。`)) return;
    setBusy(true);
    try {
      // 逐盘删除，一项失败不影响其他盘；成功项本地摘除、失败项保留勾选，
      // 重试只重发失败的盘，不会对已删文件重复下发
      const driveNames = new Map(
        (report?.groups ?? []).flatMap((g) => g.files.map((f) => [f.driveId, f.driveName] as const)),
      );
      const failed: string[] = [];
      const deleted = new Set<string>();
      for (const [driveId, fids] of selectedByDrive) {
        try {
          await api.deleteFiles(driveId, fids);
          for (const fid of fids) deleted.add(`${driveId}:${fid}`);
        } catch (e) {
          failed.push(`${driveNames.get(driveId) ?? driveId}：${errorMessage(e)}`);
        }
      }
      if (deleted.size > 0) {
        setSelected((prev) => new Set([...prev].filter((k) => !deleted.has(k))));
        // 本地摘除已删除的文件：只剩一份的组不再算重复，省一次全量重扫
        setReport((prev) =>
          prev
            ? {
                ...prev,
                groups: prev.groups
                  .map((g) => ({ ...g, files: g.files.filter((f) => !deleted.has(fileKey(f))) }))
                  .filter((g) => g.files.length > 1),
              }
            : prev,
        );
      }
      setError(failed.length > 0 ? `部分删除失败：${failed.join("；")}` : null);
    } finally {
      setBusy(false);
    }
  }

  const groups = report?.groups ?? [];

  return (
    <div className="flex h-full min-h-0 flex-col">
      <PageHeader
        actions={
          <>
          <Button
            variant="outline"
            size="sm"
            onClick={() => {
              forceRef.current = true;
              setReloadKey((k) => k + 1);
            }}
            disabled={loading}
          >
            <RefreshCw />
            重新扫描
          </Button>
          <Button
            variant="destructive"
            size="sm"
            disabled={busy || selected.size === 0}
            onClick={deleteSelected}
          >
            <Trash2 />
            删除所选{selected.size > 0 ? `（${formatSize(selectedSize)}）` : ""}
          </Button>
          </>
        }
      >
        <CopyX className="size-4 shrink-0 text-muted-foreground" />
        <span className="truncate text-sm font-medium">重复文件清理</span>
        {report && (
          <span className="text-xs text-muted-foreground">
            已扫描 {report.scanned} 个文件 · {groups.length} 组重复
          </span>
        )}
      </PageHeader>
      {error && (
        <div className="border-b bg-destructive/8 px-4 py-2 text-xs text-destructive">{error}</div>
      )}
      <ScrollArea className="min-h-0 flex-1">
        {loading ? (
          <div className="flex flex-col items-center justify-center gap-4 py-20">
            <Progress value={progress.total > 0 ? (progress.completed / progress.total) * 100 : 5} className="w-72" />
            <p className="text-sm text-muted-foreground">
              已扫描 {progress.completed}/{progress.total || "…"} 个网盘 · 收集 {progress.scanned} 个文件
            </p>
            <p className="text-xs text-muted-foreground">大目录可能需要一些时间，可离开此页后台继续</p>
          </div>
        ) : error && !report ? (
          <ErrorView message={error} onRetry={() => setReloadKey((k) => k + 1)} />
        ) : !report ? null : (
          <div className="flex flex-col gap-4 p-4">
            {report.failed.map((f) => (
              <InlineError key={f.driveId} message={`${f.driveName}：${f.message}`} />
            ))}
            {groups.length === 0 && (
              <StateView icon={CopyX} title="没有发现重复文件" description="全部网盘都没有同名且同大小的文件" />
            )}
            {groups.map((group) => {
              const wasted = group.files.length > 1 ? group.files.slice(1).reduce((s, f) => s + f.size, 0) : 0;
              return (
                <section key={group.key} className="rounded-lg border">
                  <header
                    className={cn(
                      "flex items-center gap-2 border-b px-3 py-2",
                      selected.size > 0 && "bg-muted/40",
                    )}
                  >
                    <h3 className="min-w-0 flex-1 truncate text-sm font-medium">{group.key}</h3>
                    <span className="text-xs text-muted-foreground">
                      {group.files.length} 份 · 可释放 {formatSize(wasted)}
                    </span>
                  </header>
                  <ul>
                    {group.files.map((file) => {
                      const key = fileKey(file);
                      return (
                        <li
                          key={key}
                          className="flex items-center gap-3 px-3 py-2 text-sm hover:bg-muted/60"
                        >
                          <Checkbox
                            checked={selected.has(key)}
                            onCheckedChange={() => toggle(file)}
                            aria-label={`选择 ${file.driveName} 上的 ${file.name}`}
                          />
                          <div className="min-w-0 flex-1">
                            <p className="truncate">
                              {file.driveName}
                              <span className="ml-2 text-xs text-muted-foreground">{file.fid}</span>
                            </p>
                            <p className="text-xs text-muted-foreground">
                              {file.time ?? "—"} · {formatSize(file.size)}
                            </p>
                          </div>
                        </li>
                      );
                    })}
                  </ul>
                </section>
              );
            })}
          </div>
        )}
      </ScrollArea>
    </div>
  );
}

function fileKey(file: DuplicateFile): string {
  return `${file.driveId}:${file.fid}`;
}

function splitKey(key: string): [string, string] {
  const index = key.indexOf(":");
  return [key.slice(0, index), key.slice(index + 1)];
}
