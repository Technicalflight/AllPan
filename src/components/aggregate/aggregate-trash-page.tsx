import { useEffect, useState } from "react";
import { ArchiveRestore, RefreshCw, Trash2 } from "lucide-react";
import { ErrorView, InlineError, LoadingView, StateView } from "@/components/common/state-view";
import { PageHeader } from "@/components/layout/page-header";
import { Button } from "@/components/ui/button";
import { ScrollArea } from "@/components/ui/scroll-area";
import { api, errorMessage, type TrashBucket } from "@/lib/api";
import { formatSize } from "@/lib/format";
import { cn } from "@/lib/utils";

/** 跨盘回收站聚合：全部网盘的回收站统一视图 + 批量恢复。
 *  数据带缓存（后端 5 分钟保鲜）：进页秒开缓存，刷新按钮才强制重扫。 */
export function AggregateTrashPage() {
  const [buckets, setBuckets] = useState<TrashBucket[] | null>(null);
  const [fetchedAt, setFetchedAt] = useState(0);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);
  // reloadKey 驱动重新拉取；force 区分「进页取缓存」与「手动强制重扫」
  const [reloadState, setReloadState] = useState({ key: 0, force: false });
  // 每个网盘的操作状态：恢复中的 fid 集合
  const [busyFids, setBusyFids] = useState<Set<string>>(() => new Set());
  const [message, setMessage] = useState<string | null>(null);
  // 数据年龄：每 5 秒跳一次的时钟
  const [now, setNow] = useState(Date.now());

  useEffect(() => {
    let cancelled = false;
    setLoading(true);
    setError(null);
    api
      .trashAll(reloadState.force)
      .then((result) => {
        if (!cancelled) {
          setBuckets(result.buckets);
          setFetchedAt(result.fetchedAt);
          setNow(Date.now());
        }
      })
      .catch((e) => {
        if (!cancelled) setError(errorMessage(e));
      })
      .finally(() => {
        if (!cancelled) setLoading(false);
      });
    return () => {
      cancelled = true;
    };
  }, [reloadState]);

  // 有数据年龄时启动心跳，让「N 秒前」实时走动
  useEffect(() => {
    if (!fetchedAt) return;
    const timer = setInterval(() => setNow(Date.now()), 5000);
    return () => clearInterval(timer);
  }, [fetchedAt]);

  function refresh(force: boolean) {
    setReloadState((r) => ({ key: r.key + 1, force }));
  }

  const ageSec = fetchedAt > 0 ? Math.max(0, Math.floor((now - fetchedAt) / 1000)) : null;
  const ageLabel =
    ageSec === null
      ? null
      : ageSec < 60
        ? `${ageSec} 秒前`
        : ageSec < 3600
          ? `${Math.floor(ageSec / 60)} 分钟前`
          : `${Math.floor(ageSec / 3600)} 小时前`;

  async function restore(bucket: TrashBucket, fid: string) {
    const key = `${bucket.driveId}:${fid}`;
    setBusyFids((prev) => new Set(prev).add(key));
    try {
      await api.restoreFiles(bucket.driveId, [fid]);
      setBuckets((prev) =>
        (prev ?? []).map((b) =>
          b.driveId === bucket.driveId ? { ...b, items: b.items.filter((item) => item.fid !== fid) } : b,
        ),
      );
      setMessage(`已从「${bucket.driveName}」恢复文件`);
    } catch (e) {
      setMessage(errorMessage(e));
    } finally {
      setBusyFids((prev) => {
        const next = new Set(prev);
        next.delete(key);
        return next;
      });
    }
  }

  async function empty(bucket: TrashBucket) {
    if (!window.confirm(`确定清空「${bucket.driveName}」的回收站吗？此操作不可恢复。`)) return;
    try {
      await api.emptyTrash(bucket.driveId);
      setBuckets((prev) => (prev ?? []).map((b) => (b.driveId === bucket.driveId ? { ...b, items: [] } : b)));
      setMessage(`已清空「${bucket.driveName}」的回收站`);
    } catch (e) {
      setMessage(errorMessage(e));
    }
  }

  const supported = buckets?.filter((b) => b.supported && !b.error) ?? [];
  const totalItems = supported.reduce((sum, b) => sum + b.items.length, 0);

  return (
    <div className="flex h-full min-h-0 flex-col">
      <PageHeader
        actions={
          <>
            {ageLabel && (
              <span className="mr-1 text-xs text-muted-foreground">数据来自 {ageLabel}</span>
            )}
            <Button variant="outline" size="sm" onClick={() => refresh(true)} disabled={loading}>
              <RefreshCw />
              刷新
            </Button>
          </>
        }
      >
        <ArchiveRestore className="size-4 shrink-0 text-muted-foreground" />
        <span className="truncate text-sm font-medium">回收站聚合</span>
        {buckets && <span className="text-xs text-muted-foreground">{totalItems} 个可恢复文件</span>}
      </PageHeader>
      {message && (
        <div className="border-b bg-muted/40 px-4 py-2 text-xs text-muted-foreground">
          {message}
          <button className="ml-2 underline" onClick={() => setMessage(null)}>
            关闭
          </button>
        </div>
      )}
      <ScrollArea className="min-h-0 flex-1">
        {loading ? (
          <LoadingView label={reloadState.force ? "正在并行读取全部回收站…" : "正在读取回收站缓存…"} />
        ) : error ? (
          <ErrorView message={error} onRetry={() => refresh(true)} />
        ) : !buckets ? null : (
          <div className="flex flex-col gap-4 p-4">
            {supported.length === 0 && (
              <StateView icon={ArchiveRestore} title="没有支持回收站的网盘" description="连接网盘后再来管理回收站" />
            )}
            {buckets
              .filter((b) => b.supported && b.error)
              .map((b) => (
                <InlineError key={`${b.driveId}:error`} message={`${b.driveName}：${b.error ?? ""}`} />
              ))}
            {supported.map((bucket) => (
              <section key={bucket.driveId} className="rounded-lg border">
                <header className="flex items-center gap-2 border-b px-3 py-2">
                  <h3 className="min-w-0 flex-1 truncate text-sm font-medium">
                    {bucket.driveName}
                    <span className="ml-2 text-xs font-normal text-muted-foreground">
                      {bucket.items.length} 项
                    </span>
                  </h3>
                  {bucket.items.length > 0 && (
                    <Button variant="ghost" size="sm" onClick={() => empty(bucket)}>
                      <Trash2 />
                      清空
                    </Button>
                  )}
                </header>
                {bucket.items.length === 0 ? (
                  <p className="px-3 py-4 text-xs text-muted-foreground">回收站是空的</p>
                ) : (
                  <ul>
                    {bucket.items.map((item) => {
                      const key = `${bucket.driveId}:${item.fid}`;
                      return (
                        <li
                          key={item.fid}
                          className={cn(
                            "flex items-center gap-3 px-3 py-2 text-sm hover:bg-muted/60",
                            busyFids.has(key) && "opacity-50",
                          )}
                        >
                          <div className="min-w-0 flex-1">
                            <p className="truncate">{item.name}</p>
                            <p className="text-xs text-muted-foreground">
                              {item.time ?? "—"} · {formatSize(item.size ?? 0)}
                            </p>
                          </div>
                          <Button
                            variant="ghost"
                            size="sm"
                            disabled={busyFids.has(key)}
                            onClick={() => restore(bucket, item.fid)}
                          >
                            <ArchiveRestore />
                            恢复
                          </Button>
                        </li>
                      );
                    })}
                  </ul>
                )}
              </section>
            ))}
            {buckets
              .filter((b) => !b.supported && !b.error)
              .map((b) => (
                <p key={b.driveId} className="px-4 text-xs text-muted-foreground">
                  {b.driveName} 不支持回收站管理
                </p>
              ))}
          </div>
        )}
      </ScrollArea>
    </div>
  );
}
