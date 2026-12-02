import { useEffect, useMemo, useRef, useState, type ReactNode } from "react";
import {
  ArchiveRestore,
  ArrowDownUp,
  CopyX,
  FolderSync,
  Gauge,
  Link2,
  Network,
  Pause,
  Play,
  Search,
  Settings,
  Share2,
  SquareArrowOutUpRight,
  Bot,
} from "lucide-react";
import { Dialog, DialogContent, DialogTitle } from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import { ScrollArea } from "@/components/ui/scroll-area";
import { api, errorMessage } from "@/lib/api";
import { formatSize } from "@/lib/format";
import { useAppState, useAppActions } from "@/store/app-store";
import type { AppView, DriveFile } from "@/types/drive";
import { cn } from "@/lib/utils";

interface PaletteItem {
  key: string;
  label: string;
  hint?: string;
  icon: ReactNode;
  /** 选中后执行：返回 AppView 则导航，否则只执行动作 */
  run: () => AppView | void;
}

/** Ctrl+K 命令面板：页面导航 / 网盘切换 / 常用操作 / 跨盘文件搜索 */
export function CommandPalette({
  open,
  onOpenChange,
  onNavigate,
}: {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  onNavigate: (view: AppView) => void;
}) {
  const state = useAppState();
  const actions = useAppActions();
  const [query, setQuery] = useState("");
  const [active, setActive] = useState(0);
  const [hits, setHits] = useState<DriveFile[] | null>(null);
  const [searchError, setSearchError] = useState<string | null>(null);
  const listRef = useRef<HTMLDivElement>(null);

  const trimmed = query.trim();

  // 静态条目：页面、网盘、操作（query 为空时也全部展示，可直接上下选择）
  const staticItems = useMemo<PaletteItem[]>(() => {
    const pages: PaletteItem[] = [
      { key: "page-transfers", label: "传输列表", icon: <ArrowDownUp />, run: () => ({ type: "transfers" }) },
      { key: "page-shareCenter", label: "分享中心", icon: <Share2 />, run: () => ({ type: "shareCenter" }) },
      { key: "page-sync", label: "目录同步与备份", icon: <FolderSync />, run: () => ({ type: "sync" }) },
      { key: "page-search", label: "跨盘搜索", icon: <Search />, run: () => ({ type: "aggregateSearch", keyword: trimmed }) },
      { key: "page-trash", label: "回收站聚合", icon: <ArchiveRestore />, run: () => ({ type: "aggregateTrash" }) },
      { key: "page-duplicates", label: "重复文件清理", icon: <CopyX />, run: () => ({ type: "duplicates" }) },
      { key: "page-space", label: "容量中心", icon: <Gauge />, run: () => ({ type: "space" }) },
      { key: "page-shareLink", label: "解析分享链接", icon: <Link2 />, run: () => ({ type: "shareLink" }) },
      { key: "page-hub", label: "集中盘（局域网共享）", icon: <Network />, run: () => ({ type: "hub" }) },
      { key: "page-mcp", label: "MCP（AI 客户端接入）", icon: <Bot />, run: () => ({ type: "mcp" }) },
      { key: "page-settings", label: "设置", icon: <Settings />, run: () => ({ type: "settings" }) },
    ];
    const drives: PaletteItem[] = state.drives.map((d) => ({
      key: `drive-${d.id}`,
      label: d.name,
      hint: "打开网盘",
      icon: <SquareArrowOutUpRight />,
      run: () => ({ type: "drive", driveId: d.id }),
    }));
    const actionsItems: PaletteItem[] = [
      { key: "act-pauseAll", label: "暂停全部传输", icon: <Pause />, run: () => actions.pauseAll() },
      { key: "act-resumeAll", label: "继续全部传输", icon: <Play />, run: () => actions.resumeAll() },
    ];
    return [...pages, ...drives, ...actionsItems];
  }, [state.drives, actions, trimmed]);

  // 关键词过滤静态条目；命中网盘名之外的部分交给跨盘文件搜索（防抖 300ms）
  const filtered = useMemo(() => {
    if (!trimmed) return staticItems;
    const lower = trimmed.toLowerCase();
    return staticItems.filter((item) => item.label.toLowerCase().includes(lower));
  }, [staticItems, trimmed]);

  useEffect(() => {
    if (!open) {
      setQuery("");
      setHits(null);
      setSearchError(null);
      setActive(0);
      return;
    }
  }, [open]);

  // 文件搜索防抖：300ms 内没有新输入才发起跨盘搜索
  useEffect(() => {
    if (!open || trimmed.length < 2) {
      setHits(null);
      setSearchError(null);
      return;
    }
    const timer = setTimeout(() => {
      api
        .searchAll(trimmed)
        .then((result) => {
          setHits(result.hits.slice(0, 8).map((h) => h.file));
          setSearchError(null);
        })
        .catch((e) => setSearchError(errorMessage(e)));
    }, 300);
    return () => clearTimeout(timer);
  }, [trimmed, open]);

  const fileItems = useMemo<PaletteItem[]>(
    () =>
      (hits ?? []).map((file) => ({
        key: `file-${file.fid}`,
        label: file.name,
        hint: file.isDir ? "文件夹" : formatSize(file.size ?? 0),
        icon: <Search />,
        run: () => ({ type: "aggregateSearch", keyword: trimmed }),
      })),
    [hits, trimmed],
  );

  const items = [...filtered, ...fileItems];

  // 查询变化时回到第一项
  useEffect(() => setActive(0), [query]);

  function choose(item: PaletteItem) {
    const view = item.run();
    if (view) onNavigate(view);
    else onOpenChange(false);
  }

  function onKeyDown(e: React.KeyboardEvent) {
    if (e.key === "ArrowDown") {
      e.preventDefault();
      setActive((i) => Math.min(items.length - 1, i + 1));
      scrollIntoView(active + 1);
    } else if (e.key === "ArrowUp") {
      e.preventDefault();
      setActive((i) => Math.max(0, i - 1));
      scrollIntoView(active - 1);
    } else if (e.key === "Enter" && items[active]) {
      e.preventDefault();
      choose(items[active]);
    }
  }

  function scrollIntoView(index: number) {
    requestAnimationFrame(() => {
      listRef.current?.querySelector<HTMLElement>(`[data-index="${index}"]`)?.scrollIntoView({ block: "nearest" });
    });
  }

  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent className="sm:max-w-xl p-0 gap-0 overflow-hidden" onKeyDown={onKeyDown}>
        <DialogTitle className="sr-only">命令面板</DialogTitle>
        <div className="border-b px-3 py-2.5">
          <Input
            autoFocus
            value={query}
            placeholder="搜索页面、网盘、操作，或直接搜文件…"
            onChange={(e) => setQuery(e.target.value)}
            spellCheck={false}
          />
        </div>
        <ScrollArea className="max-h-80">
          <div ref={listRef} className="p-1.5">
            {items.length === 0 && (
              <p className="px-3 py-6 text-center text-sm text-muted-foreground">
                {trimmed.length >= 2 ? "没有匹配的条目或文件" : "输入关键词开始搜索"}
              </p>
            )}
            {items.map((item, index) => (
              <button
                key={item.key}
                data-index={index}
                type="button"
                className={cn(
                  "flex w-full items-center gap-2.5 rounded-md px-3 py-2 text-left text-sm",
                  index === active ? "bg-accent text-accent-foreground" : "hover:bg-muted/60",
                )}
                onMouseEnter={() => setActive(index)}
                onClick={() => choose(item)}
              >
                <span className="shrink-0 text-muted-foreground [&_svg]:size-4">{item.icon}</span>
                <span className="min-w-0 flex-1 truncate">{item.label}</span>
                {item.hint && <span className="shrink-0 text-xs text-muted-foreground">{item.hint}</span>}
              </button>
            ))}
          </div>
        </ScrollArea>
        {searchError && <p className="border-t px-3 py-1.5 text-xs text-destructive">{searchError}</p>}
        <div className="border-t px-3 py-1.5 text-[11px] text-muted-foreground">
          ↑↓ 选择 · Enter 执行 · Esc 关闭
        </div>
      </DialogContent>
    </Dialog>
  );
}
