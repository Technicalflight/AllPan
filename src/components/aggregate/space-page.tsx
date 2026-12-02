import { useEffect, useMemo, useRef, useState } from "react";
import { Gauge, RefreshCw, Trash2 } from "lucide-react";
import { PageHeader } from "@/components/layout/page-header";
import { Button } from "@/components/ui/button";
import { Checkbox } from "@/components/ui/checkbox";
import { ScrollArea } from "@/components/ui/scroll-area";
import { api, errorMessage } from "@/lib/api";
import type { AggregatedSpace, SpaceBucket } from "@/types/drive";
import { formatSize } from "@/lib/format";
import { useAppState } from "@/store/app-store";
import { cn } from "@/lib/utils";

/** 类型分布的配色；顺序即图例顺序 */
const TYPE_COLORS: Array<[string, string]> = [
  ["视频", "bg-violet-500"],
  ["图片", "bg-emerald-500"],
  ["音频", "bg-sky-500"],
  ["文档", "bg-amber-500"],
  ["压缩包", "bg-orange-500"],
  ["安装包", "bg-rose-500"],
  ["其他", "bg-slate-400 dark:bg-slate-600"],
];

/** 容量中心：各网盘的空间占用分析——类型分布 + 大文件榜 + 勾选批量清理 */
export function SpacePage() {
  const { drives } = useAppState();
  const [report, setReport] = useState<AggregatedSpace | null>(null);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);
  const [reloadKey, setReloadKey] = useState(0);
  // 重新扫描强制绕过树缓存（与重复清理共用）；删除成功后不带 force 重扫（缓存已失效，走增量）
  const forceRef = useRef(false);
  // 勾选待清理的大文件：driveId:fid
  const [selected, setSelected] = useState<Set<string>>(() => new Set());
  const [busy, setBusy] = useState(false);

  useEffect(() => {
    let cancelled = false;
    setLoading(true);
    setError(null);
    api
      .spaceAll(forceRef.current)
      .then((r) => {
        if (!cancelled) setReport(r);
      })
      .catch((e) => {
        if (!cancelled) setError(errorMessage(e));
      })
      .finally(() => {
        if (!cancelled) {
          forceRef.current = false;
          setLoading(false);
        }
      });
    return () => {
      cancelled = true;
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
    for (const bucket of report.drives) {
      for (const file of bucket.top) {
        if (selected.has(`${bucket.driveId}:${file.fid}`)) size += file.size;
      }
    }
    return size;
  }, [report, selected]);

  function toggle(driveId: string, fid: string) {
    const key = `${driveId}:${fid}`;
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
    if (!window.confirm(`确定删除选中的 ${selected.size} 个文件（${formatSize(selectedSize)}）吗？删除后可在对应网盘回收站恢复。`))
      return;
    setBusy(true);
    try {
      const failed: string[] = [];
      let deleted = 0;
      for (const [driveId, fids] of selectedByDrive) {
        try {
          await api.deleteFiles(driveId, fids);
          deleted += fids.length;
        } catch (e) {
          failed.push(errorMessage(e));
        }
      }
      setSelected(new Set());
      // delete_files 已让树缓存失效：不带 force 重扫拿到删完后的真实占用
      setReloadKey((k) => k + 1);
      if (failed.length > 0) {
        window.alert(`部分删除失败：\n${failed.join("\n")}`);
      } else {
        window.alert(`已删除 ${deleted} 个文件`);
      }
    } finally {
      setBusy(false);
    }
  }

  const ok = (report?.drives ?? []).filter((d) => !d.error);

  return (
    <div className="flex h-full min-h-0 flex-col">
      <PageHeader
        actions={
          <Button
            variant="outline"
            size="sm"
            onClick={() => {
              forceRef.current = true;
              setReloadKey((k) => k + 1);
            }}
            disabled={loading}
          >
            <RefreshCw className={cn(loading && "animate-spin")} />
            重新扫描
          </Button>
        }
      >
        <Gauge className="size-4 shrink-0 text-muted-foreground" />
        <span className="truncate text-sm font-medium">容量中心</span>
      </PageHeader>

      {error ? (
        <p role="alert" className="p-6 text-center text-sm text-destructive">
          {error}
        </p>
      ) : loading && !report ? (
        <div className="flex flex-1 items-center justify-center text-sm text-muted-foreground">正在扫描各网盘…</div>
      ) : (
        <ScrollArea className="min-h-0 flex-1">
          <div className="space-y-4 p-4">
            {(report?.drives ?? []).map((bucket) => (
              <DriveSpaceCard
                key={bucket.driveId}
                bucket={bucket}
                total={drives.find((d) => d.id === bucket.driveId)?.total ?? 0}
                selected={selected}
                busy={busy}
                onToggle={toggle}
              />
            ))}
            {!loading && ok.length === 0 && (
              <p className="p-6 text-center text-sm text-muted-foreground">暂无已连接的网盘</p>
            )}
          </div>
        </ScrollArea>
      )}

      {selected.size > 0 && (
        <div className="flex items-center gap-3 border-t bg-card px-4 py-2.5">
          <span className="text-sm text-muted-foreground">
            已选 {selected.size} 项 · {formatSize(selectedSize)}
          </span>
          <Button variant="destructive" size="sm" className="ml-auto" disabled={busy} onClick={deleteSelected}>
            <Trash2 />
            {busy ? "删除中…" : "清理所选"}
          </Button>
        </div>
      )}
    </div>
  );
}

function DriveSpaceCard({
  bucket,
  total,
  selected,
  busy,
  onToggle,
}: {
  bucket: SpaceBucket;
  total: number;
  selected: Set<string>;
  busy: boolean;
  onToggle: (driveId: string, fid: string) => void;
}) {
  if (bucket.error) {
    return (
      <div className="rounded-xl border border-destructive/30 bg-destructive/3 p-3">
        <p className="text-sm font-medium">{bucket.driveName}</p>
        <p className="mt-1 text-xs text-destructive">{bucket.error}</p>
      </div>
    );
  }
  const used = total > 0 ? Math.min(100, (bucket.totalSize / total) * 100) : 0;
  return (
    <section className="rounded-xl border bg-card p-4 shadow-(--shadow-soft)">
      <div className="flex flex-wrap items-baseline gap-x-3 gap-y-1">
        <h2 className="text-sm font-semibold">{bucket.driveName}</h2>
        <span className="text-xs text-muted-foreground">
          {bucket.kindLabel} · {bucket.fileCount} 个文件 · 已扫描 {formatSize(bucket.totalSize)}
          {total > 0 && ` / ${formatSize(total)}`}
        </span>
      </div>

      {/* 占用进度条 */}
      {total > 0 && (
        <div className="mt-2 h-1.5 w-full overflow-hidden rounded-full bg-muted">
          <div
            className={cn("h-full rounded-full transition-[width] duration-700", used > 90 ? "bg-destructive" : "bg-primary")}
            style={{ width: `${used}%` }}
          />
        </div>
      )}

      {/* 类型分布：堆叠条 + 图例 */}
      {bucket.totalSize > 0 && (
        <>
          <div className="mt-3 flex h-2 w-full overflow-hidden rounded-full bg-muted">
            {bucket.types.map((t) => (
              <div
                key={t.label}
                className={cn(TYPE_COLORS.find(([label]) => label === t.label)?.[1] ?? "bg-slate-400")}
                style={{ width: `${(t.size / bucket.totalSize) * 100}%` }}
                title={`${t.label} ${formatSize(t.size)}`}
              />
            ))}
          </div>
          <div className="mt-2 flex flex-wrap gap-x-4 gap-y-1">
            {bucket.types.map((t) => (
              <span key={t.label} className="inline-flex items-center gap-1.5 text-xs text-muted-foreground">
                <span className={cn("size-2 rounded-full", TYPE_COLORS.find(([label]) => label === t.label)?.[1])} />
                {t.label} · {formatSize(t.size)} ({((t.size / bucket.totalSize) * 100).toFixed(0)}%)
              </span>
            ))}
          </div>
        </>
      )}

      {/* 大文件榜 */}
      {bucket.top.length > 0 && (
        <div className="mt-3 rounded-lg border border-border/60">
          <p className="border-b border-border/60 px-3 py-1.5 text-xs font-medium text-muted-foreground">
            占用最大的文件
          </p>
          {bucket.top.map((file) => {
            const key = `${bucket.driveId}:${file.fid}`;
            return (
              <label
                key={file.fid}
                className="flex cursor-pointer items-center gap-2.5 px-3 py-1.5 text-sm hover:bg-muted"
              >
                <Checkbox
                  checked={selected.has(key)}
                  disabled={busy}
                  onCheckedChange={() => onToggle(bucket.driveId, file.fid)}
                />
                <span className="min-w-0 flex-1 truncate" title={file.name}>
                  {file.name}
                </span>
                <span className="shrink-0 text-xs text-muted-foreground tabular-nums">{formatSize(file.size)}</span>
              </label>
            );
          })}
        </div>
      )}
    </section>
  );
}

function splitKey(key: string): [string, string] {
  const index = key.indexOf(":");
  return [key.slice(0, index), key.slice(index + 1)];
}
