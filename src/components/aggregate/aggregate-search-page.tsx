import { useEffect, useMemo, useRef, useState } from "react";
import { Search, SquareArrowOutUpRight } from "lucide-react";
import { ErrorView, InlineError, LoadingView, StateView } from "@/components/common/state-view";
import { PageHeader } from "@/components/layout/page-header";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { ScrollArea } from "@/components/ui/scroll-area";
import { api, errorMessage, type AggregatedSearch, type SearchHit } from "@/lib/api";
import { tintOfLabel } from "@/lib/drive-kinds";
import { formatSize } from "@/lib/format";
import { cn } from "@/lib/utils";

/** 跨盘并行搜索：一次关键词搜全部已连接网盘，按网盘分组筛选展示 */
export function AggregateSearchPage({
  keyword: initialKeyword,
  onOpenDrive,
}: {
  keyword: string;
  onOpenDrive: (driveId: string) => void;
}) {
  const [keyword, setKeyword] = useState(initialKeyword);
  // 输入防抖：停止输入 300ms 后才真正发起跨盘搜索（每键一次并行搜全部网盘会触发限流）
  const [debounced, setDebounced] = useState(initialKeyword);
  const [result, setResult] = useState<AggregatedSearch | null>(null);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [reloadKey, setReloadKey] = useState(0);
  // 回车/重新搜索走 force=true 绕过缓存；输入防抖触发的搜索走 60s 缓存
  const forceRef = useRef(false);
  const [filter, setFilter] = useState("all");

  useEffect(() => {
    const timer = setTimeout(() => setDebounced(keyword), 300);
    return () => clearTimeout(timer);
  }, [keyword]);

  const trimmed = debounced.trim();

  useEffect(() => {
    if (!trimmed) {
      setResult(null);
      return;
    }
    let cancelled = false;
    setLoading(true);
    setError(null);
    api
      .searchAll(trimmed, forceRef.current)
      .then((result) => {
        if (!cancelled) setResult(result);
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
  }, [trimmed, reloadKey]);

  const driveNames = useMemo(() => {
    const names = new Set(result?.hits.map((h) => h.driveName) ?? []);
    return ["all", ...names];
  }, [result]);

  const visible = useMemo(() => {
    if (!result) return [];
    return filter === "all" ? result.hits : result.hits.filter((h) => h.driveName === filter);
  }, [result, filter]);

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
            disabled={loading || !trimmed}
          >
            重新搜索
          </Button>
        }
      >
        <Search className="size-4 shrink-0 text-muted-foreground" />
        <span className="truncate text-sm font-medium">跨盘搜索</span>
      </PageHeader>
      <div className="border-b px-4 py-3">
        <div className="flex gap-2">
          <Input
            value={keyword}
            placeholder="输入关键词，搜索全部网盘"
            onChange={(e) => setKeyword(e.target.value)}
            onKeyDown={(e) => {
              // 回车立即生效（跳过防抖等待）并强制刷新
              if (e.key === "Enter") {
                setDebounced(keyword);
                forceRef.current = true;
                setReloadKey((k) => k + 1);
              }
            }}
          />
          <Button onClick={() => setReloadKey((k) => k + 1)} disabled={loading || !trimmed}>
            <Search />
            搜索
          </Button>
        </div>
        {result && result.hits.length > 0 && (
          <div className="mt-2 flex flex-wrap gap-1.5">
            {driveNames.map((name) => (
              <button
                key={name}
                className={cn(
                  "rounded-full border px-2.5 py-0.5 text-xs transition-colors",
                  filter === name ? "bg-primary text-primary-foreground" : "hover:bg-muted",
                )}
                onClick={() => setFilter(name)}
              >
                {name === "all" ? "全部" : name}
              </button>
            ))}
          </div>
        )}
      </div>
      <ScrollArea className="min-h-0 flex-1">
        {loading ? (
          <LoadingView label="正在并行搜索全部网盘…" />
        ) : error ? (
          <ErrorView message={error} onRetry={() => setReloadKey((k) => k + 1)} />
        ) : !result ? (
          <StateView icon={Search} title="跨盘搜索" description="输入关键词，同时搜索所有已连接的网盘" />
        ) : (
          <div className="flex flex-col gap-1 p-3">
            {result.failed.map((f) => (
              <InlineError key={f.driveId} message={`${f.driveName}：${f.message}`} />
            ))}
            {visible.length === 0 && (
              <p className="py-8 text-center text-sm text-muted-foreground">
                {trimmed ? `没有找到匹配「${trimmed}」的文件` : "输入关键词开始搜索"}
              </p>
            )}
            {visible.map((hit) => (
              <HitRow key={`${hit.driveId}:${hit.file.fid}`} hit={hit} onOpenDrive={onOpenDrive} />
            ))}
          </div>
        )}
      </ScrollArea>
    </div>
  );
}

function HitRow({ hit, onOpenDrive }: { hit: SearchHit; onOpenDrive: (driveId: string) => void }) {
  return (
    <div className="group flex items-center gap-3 rounded-md px-3 py-2 hover:bg-muted/60">
      <div className="min-w-0 flex-1">
        <p className="truncate text-sm">{hit.file.name}</p>
        <p className="text-xs text-muted-foreground">
          {hit.file.time ?? "—"} · {hit.file.isDir ? "文件夹" : formatSize(hit.file.size ?? 0)}
        </p>
      </div>
      <Badge variant="outline" className="gap-1.5">
        <span className="size-1.5 rounded-full" style={{ background: tintOfLabel(hit.kindLabel) }} aria-hidden />
        {hit.driveName}
      </Badge>
      <Button
        variant="ghost"
        size="sm"
        className="opacity-0 transition-opacity group-hover:opacity-100"
        onClick={() => onOpenDrive(hit.driveId)}
      >
        <SquareArrowOutUpRight />
        打开网盘
      </Button>
    </div>
  );
}
