import {
  Fragment,
  useEffect,
  useMemo,
  useRef,
  useState,
  type MouseEvent as ReactMouseEvent,
  type ReactElement,
  type ReactNode,
} from "react";
import {
  ArrowUpDown,
  CheckCheck,
  Copy,
  CornerLeftUp,
  Download,
  Ellipsis,
  Eye,
  FolderInput,
  FolderOpen,
  FolderPlus,
  FolderUp,
  Keyboard,
  LayoutGrid,
  List,
  Pencil,
  RefreshCw,
  Search,
  Share2,
  Trash2,
  Upload,
  X,
} from "lucide-react";
import { open as pickLocalPaths } from "@tauri-apps/plugin-dialog";
import { toast } from "sonner";
import { InlineError, StateView } from "@/components/common/state-view";
import { EmptyFolderArt, ErrorArt, FilterEmptyArt, SearchEmptyArt } from "@/components/common/illustrations";
import { FILE_CATEGORIES, getFileCategory, type FileCategory } from "@/components/common/file-icon";
import { BatchRenameDialog, type RenameItem } from "@/components/dialogs/batch-rename-dialog";
import { ListFilter } from "lucide-react";
import { ConfirmDialog } from "@/components/dialogs/confirm-dialog";
import { FolderPickerDialog, type FolderTarget, type PickMode } from "@/components/dialogs/folder-picker-dialog";
import { NameDialog } from "@/components/dialogs/name-dialog";
import { ShareDialog } from "@/components/dialogs/share-dialog";
import { ShortcutsDialog } from "@/components/dialogs/shortcuts-dialog";
import { ContextMenuEntries, DropdownMenuEntries, type MenuEntry } from "@/components/files/file-menu";
import { FilePreview } from "@/components/files/file-preview";
import {
  FileGridSkeleton,
  FileGridView,
  FileListSkeleton,
  FileListView,
  type FileViewProps,
} from "@/components/files/file-views";
import { PageHeader } from "@/components/layout/page-header";
import {
  Breadcrumb,
  BreadcrumbItem,
  BreadcrumbLink,
  BreadcrumbList,
  BreadcrumbPage,
  BreadcrumbSeparator,
} from "@/components/ui/breadcrumb";
import { Button } from "@/components/ui/button";
import { ContextMenu, ContextMenuContent, ContextMenuTrigger } from "@/components/ui/context-menu";
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuRadioGroup,
  DropdownMenuRadioItem,
  DropdownMenuSeparator,
  DropdownMenuTrigger,
} from "@/components/ui/dropdown-menu";
import { Input } from "@/components/ui/input";
import { Kbd, KbdGroup } from "@/components/ui/kbd";
import { ScrollArea } from "@/components/ui/scroll-area";
import { Separator } from "@/components/ui/separator";
import { ToggleGroup, ToggleGroupItem } from "@/components/ui/toggle-group";
import { Tooltip, TooltipContent, TooltipTrigger } from "@/components/ui/tooltip";
import { useFileDrop } from "@/hooks/use-file-drop";
import { useSelection } from "@/hooks/use-selection";
import { api, errorMessage } from "@/lib/api";
import { SHORTCUTS } from "@/lib/shortcuts";
import { compareFiles, SORT_LABELS, type SortKey, type SortState } from "@/lib/sort-files";
import { cn } from "@/lib/utils";
import { uniqueName, validateName } from "@/lib/validate";
import { useAppState, useAppActions } from "@/store/app-store";
import type { DriveAccount, DriveFile, ViewMode } from "@/types/drive";

interface Crumb {
  fid: string;
  name: string;
}

type DialogState =
  | { type: "mkdir" }
  | { type: "rename"; file: DriveFile }
  | { type: "delete"; files: DriveFile[] }
  | { type: "transfer"; mode: PickMode; files: DriveFile[] }
  | { type: "batchRename"; files: DriveFile[] };

// 焦点在这些元素内时不响应全局快捷键
const TYPING_OR_OVERLAY =
  'input, textarea, select, [contenteditable="true"], [role="menu"], [role="dialog"], [role="alertdialog"], [role="listbox"]';
// 这些元素自己会响应 Enter / 空格
const ACTIVATABLE = 'button, a[href], [role="button"], [role="checkbox"], [role="menuitem"]';
const NO_FILES: DriveFile[] = [];
// 后端实现了全盘搜索的网盘；其余只能过滤当前目录
const SEARCHABLE_KINDS = new Set<DriveAccount["kind"]>(["alipan", "baidu", "quark", "uc", "pan115", "pan123"]);

interface SearchState {
  keyword: string;
  /** null 表示搜索中 */
  results: DriveFile[] | null;
  error: string | null;
}

export function FileBrowser({ drive }: { drive: DriveAccount }) {
  const state = useAppState();
  const store = useAppActions();
  const { settings } = state;
  const viewMode = settings.viewMode;
  const [path, setPath] = useState<Crumb[]>([{ fid: drive.rootFid, name: drive.name }]);
  const [query, setQuery] = useState("");
  // 不为 null 时显示全盘搜索结果，而不是当前目录
  const [search, setSearch] = useState<SearchState | null>(null);
  // 每次搜索或退出搜索递增，丢掉过时的搜索结果
  const searchSeq = useRef(0);
  const canSearch = SEARCHABLE_KINDS.has(drive.kind);
  // 按类型筛选，切换目录时保留
  const [typeFilter, setTypeFilter] = useState<FileCategory | "all">("all");
  const typeLabel = FILE_CATEGORIES.find((c) => c.value === typeFilter)?.label ?? "全部类型";
  const [sort, setSort] = useState<SortState>({ key: "name", desc: false });
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [reloadKey, setReloadKey] = useState(0);
  // 弹窗关闭时保留内容，避免关闭动画期间标题闪空
  const [dialog, setDialog] = useState<DialogState | null>(null);
  const [dialogOpen, setDialogOpen] = useState(false);
  // 每次打开对话框递增，用作目标文件夹选择器的 key，让它回到网盘根目录
  const [dialogSeq, setDialogSeq] = useState(0);
  const [preview, setPreview] = useState<DriveFile | null>(null);
  const [previewOpen, setPreviewOpen] = useState(false);
  const [shortcutsOpen, setShortcutsOpen] = useState(false);
  const [shareTargets, setShareTargets] = useState<DriveFile[]>([]);
  const [shareOpen, setShareOpen] = useState(false);
  const [shareKey, setShareKey] = useState(0);
  const [menuTargets, setMenuTargets] = useState<DriveFile[]>([]);
  const searchRef = useRef<HTMLInputElement>(null);
  const contentRef = useRef<HTMLDivElement>(null);
  const keyHandlerRef = useRef<(e: KeyboardEvent) => void>(() => {});

  const current = path[path.length - 1];
  const { loadChildren, refreshQuota } = store;
  const cached = state.listChildren(drive.id, current.fid);
  const children = cached ?? NO_FILES;

  const files = useMemo(() => {
    const ofType = (f: DriveFile) => typeFilter === "all" || getFileCategory(f) === typeFilter;
    if (search) return (search.results ?? NO_FILES).filter(ofType).sort((a, b) => compareFiles(a, b, sort));
    const q = query.trim().toLowerCase();
    return children
      .filter((f) => (!q || f.name.toLowerCase().includes(q)) && ofType(f))
      .sort((a, b) => compareFiles(a, b, sort));
  }, [children, query, sort, search, typeFilter]);

  const ids = useMemo(() => files.map((f) => f.fid), [files]);
  const selection = useSelection(ids);
  const selectedFiles = files.filter((f) => selection.selected.has(f.fid));
  const single = selectedFiles.length === 1 ? selectedFiles[0] : null;
  // 选中文件时左边按钮多，右边的筛选、排序要更宽才显示文字，先让给左边
  const rightLabel = selectedFiles.length > 0 ? "hidden @5xl/toolbar:inline" : "hidden @2xl/toolbar:inline";
  // 预览期间文件被重命名时显示最新名称
  const previewFile = (preview && children.find((f) => f.fid === preview.fid)) ?? preview;

  const { dragging, handlers } = useFileDrop(upload);

  // 进入目录或手动刷新时从网盘拉取；已有缓存时先显示旧内容
  useEffect(() => {
    let cancelled = false;
    setLoading(true);
    setError(null);
    loadChildren(drive.id, current.fid)
      .catch((e: unknown) => {
        if (!cancelled) setError(errorMessage(e));
      })
      .finally(() => {
        if (!cancelled) setLoading(false);
      });
    return () => {
      cancelled = true;
    };
  }, [drive.id, current.fid, reloadKey, loadChildren]);

  // 容量在添加网盘时记录过一次，打开时顺便更新；失败不影响浏览
  useEffect(() => {
    refreshQuota(drive.id).catch(() => {});
  }, [drive.id, refreshQuota]);

  useEffect(() => {
    const cursor = selection.cursor;
    if (!cursor) return;
    contentRef.current
      ?.querySelector(`[data-fid="${CSS.escape(cursor)}"]`)
      ?.scrollIntoView({ block: "nearest" });
  }, [selection.cursor]);

  useEffect(() => {
    keyHandlerRef.current = handleKeyDown;
  });

  useEffect(() => {
    const listener = (e: KeyboardEvent) => keyHandlerRef.current(e);
    window.addEventListener("keydown", listener);
    return () => window.removeEventListener("keydown", listener);
  }, []);

  function openDialog(next: DialogState) {
    setDialog(next);
    setDialogSeq((s) => s + 1);
    setDialogOpen(true);
  }

  async function transferTo(mode: PickMode, targets: DriveFile[], target: FolderTarget) {
    const fids = targets.map((f) => f.fid);
    if (mode === "copy" && target.driveId !== drive.id) {
      // 跨盘转存走传输队列（下载到本地暂存再上传），入队即返回
      const tasks = await api.addCrossTransfer(drive.id, target.driveId, target.fid, targets);
      selection.clear();
      toast.success(`已加入跨盘转存队列（${tasks.length} 项）→「${target.name}」`, {
        description: "在传输列表查看进度；支持秒传的网盘会零流量直传",
      });
      return;
    }
    if (mode === "move") await store.moveFiles(drive.id, current.fid, fids, target.fid);
    else await store.copyFiles(drive.id, fids, target.fid);
    selection.clear();
    toast.success(`已${mode === "move" ? "移动" : "复制"} ${targets.length} 项到「${target.name}」`);
  }

  function resetView() {
    selection.clear();
    setQuery("");
    searchSeq.current++;
    setSearch(null);
  }

  function runSearch(keyword = query.trim()) {
    if (!keyword || !canSearch) return;
    const seq = ++searchSeq.current;
    selection.clear();
    setSearch({ keyword, results: null, error: null });
    api.searchFiles(drive.id, keyword).then(
      (results) => {
        if (searchSeq.current === seq) setSearch({ keyword, results, error: null });
      },
      (e: unknown) => {
        if (searchSeq.current === seq) setSearch({ keyword, results: null, error: errorMessage(e) });
      },
    );
  }

  /** 回到搜索前所在的目录 */
  function exitSearch() {
    resetView();
  }

  function navigateTo(index: number) {
    setPath((p) => p.slice(0, index + 1));
    resetView();
  }

  function goUp() {
    if (search) exitSearch();
    else if (path.length > 1) navigateTo(path.length - 2);
  }

  function openDir(file: DriveFile) {
    // 搜索结果不知道完整的上级路径，从根目录直接进入
    const fromSearch = search !== null;
    setPath((p) => (fromSearch ? [p[0], { fid: file.fid, name: file.name }] : [...p, { fid: file.fid, name: file.name }]));
    resetView();
  }

  function openPreview(file: DriveFile) {
    setPreview(file);
    setPreviewOpen(true);
  }

  function activate(file: DriveFile) {
    if (file.isDir) openDir(file);
    else openPreview(file);
  }

  function refresh() {
    if (search) {
      runSearch(search.keyword);
      return;
    }
    selection.clear();
    setReloadKey((k) => k + 1);
  }

  function setViewMode(mode: ViewMode) {
    store.updateSettings({ viewMode: mode });
  }

  function toggleSort(key: SortKey) {
    setSort((s) => (s.key === key ? { key, desc: !s.desc } : { key, desc: key !== "name" }));
  }

  function upload(paths: string[]) {
    if (paths.length === 0) return;
    // 文件夹要先在网盘上逐层建好目录，可能需要一会儿
    const id = toast.loading("正在准备上传…");
    const target = current;
    store.upload(drive.id, target.fid, paths).then(
      (tasks) => {
        toast.success(
          tasks.length === 0 ? "文件夹是空的，已在网盘中创建" : `已添加 ${tasks.length} 个上传任务`,
          { id, description: `上传到「${target.name}」` },
        );
        // 新建的文件夹要刷新才能看到；文件上传完成后会自动刷新
        loadChildren(drive.id, target.fid).catch(() => {});
      },
      (e: unknown) => toast.error("添加上传失败", { id, description: errorMessage(e) }),
    );
  }

  async function pickUpload(directory: boolean) {
    try {
      const picked = await pickLocalPaths({
        multiple: true,
        directory,
        title: directory ? "选择要上传的文件夹" : "选择要上传的文件",
      });
      if (picked) upload(Array.isArray(picked) ? picked : [picked]);
    } catch (e) {
      toast.error("无法打开文件选择", { description: errorMessage(e) });
    }
  }

  function download(targets: DriveFile[]) {
    if (targets.length === 0) return;
    // 文件夹要先在后端逐层列出所有文件，可能需要一会儿
    const id = toast.loading("正在准备下载…");
    const dir = settings.downloadDir;
    store.download(drive.id, targets, dir).then(
      (tasks) =>
        tasks.length === 0
          ? toast.info("文件夹是空的，已在本地创建", { id })
          : toast.success(`已添加 ${tasks.length} 个下载任务`, {
              id,
              description: `保存到 ${dir.trim() || "系统下载目录"}`,
            }),
      (e: unknown) => toast.error("添加下载失败", { id, description: errorMessage(e) }),
    );
  }

  function requestDelete(targets: DriveFile[]) {
    if (settings.confirmDelete) openDialog({ type: "delete", files: targets });
    else removeFiles(targets);
  }

  function removeFiles(targets: DriveFile[]) {
    const fids = new Set(targets.map((f) => f.fid));
    store.deleteFiles(drive.id, current.fid, [...fids]).then(
      () => {
        toast.success(`已删除 ${targets.length} 项`);
        // 搜索结果里删掉的文件不在当前目录的缓存里，直接从结果中去掉
        setSearch((s) => (s?.results ? { ...s, results: s.results.filter((f) => !fids.has(f.fid)) } : s));
      },
      (e: unknown) => toast.error("删除失败", { description: errorMessage(e) }),
    );
  }

  function batchRename(items: RenameItem[]) {
    const id = toast.loading(`正在重命名 ${items.length} 项…`);
    store.renameMany(drive.id, current.fid, items).then((failed) => {
      selection.clear();
      if (failed.length === 0) {
        toast.success(`已重命名 ${items.length} 项`, { id });
      } else {
        toast.error(`${failed.length} 项重命名失败，其余 ${items.length - failed.length} 项已完成`, {
          id,
          description: failed.map((f) => `${f.name}：${errorMessage(f.error)}`).join("\n"),
        });
      }
    });
  }

  function openShare(targets: DriveFile[]) {
    if (targets.length === 0) return;
    setShareTargets(targets);
    // 每次打开都换 key，表单回到初始状态
    setShareKey((k) => k + 1);
    setShareOpen(true);
  }

  function fileEntries(targets: DriveFile[]): MenuEntry[] {
    if (targets.length === 0) return backgroundEntries();
    const one = targets.length === 1 ? targets[0] : null;
    const suffix = one ? "" : ` ${targets.length} 项`;
    const entries: MenuEntry[] = [];
    if (one) {
      entries.push(
        one.isDir
          ? { key: "open", label: "打开", icon: FolderOpen, shortcut: SHORTCUTS.open, onSelect: () => openDir(one) }
          : { key: "preview", label: "预览", icon: Eye, shortcut: SHORTCUTS.preview, onSelect: () => openPreview(one) },
        "separator",
      );
    }
    entries.push({ key: "download", label: `下载${suffix}`, icon: Download, onSelect: () => download(targets) });
    // 搜索结果不知道所在目录，改名、移动、复制后没法正确刷新，只在目录里提供
    if (one && !search) {
      entries.push({
        key: "rename",
        label: "重命名",
        icon: Pencil,
        shortcut: SHORTCUTS.rename,
        onSelect: () => openDialog({ type: "rename", file: one }),
      });
    } else if (!one && !search) {
      entries.push({
        key: "batch-rename",
        label: `批量重命名${suffix}`,
        icon: Pencil,
        shortcut: SHORTCUTS.rename,
        onSelect: () => openDialog({ type: "batchRename", files: targets }),
      });
    }
    if (!search) {
      entries.push(
        {
          key: "move",
          label: `移动${suffix}到…`,
          icon: FolderInput,
          onSelect: () => openDialog({ type: "transfer", mode: "move", files: targets }),
        },
        {
          key: "copy",
          label: `复制${suffix}到…`,
          icon: Copy,
          onSelect: () => openDialog({ type: "transfer", mode: "copy", files: targets }),
        },
      );
    }
    entries.push(
      { key: "share", label: "分享", icon: Share2, onSelect: () => openShare(targets) },
      "separator",
      {
      key: "delete",
      label: `删除${suffix}`,
      icon: Trash2,
      shortcut: SHORTCUTS.delete,
      destructive: true,
      onSelect: () => requestDelete(targets),
    });
    return entries;
  }

  function backgroundEntries(): MenuEntry[] {
    if (search) {
      return [
        {
          key: "select-all",
          label: "全选",
          icon: CheckCheck,
          shortcut: SHORTCUTS.selectAll,
          disabled: files.length === 0,
          onSelect: selection.selectAll,
        },
        { key: "refresh", label: "重新搜索", icon: RefreshCw, shortcut: SHORTCUTS.refresh, onSelect: refresh },
      ];
    }
    return [
      {
        key: "upload",
        label: "上传文件",
        icon: Upload,
        shortcut: SHORTCUTS.upload,
        onSelect: () => void pickUpload(false),
      },
      {
        key: "upload-folder",
        label: "上传文件夹",
        icon: FolderUp,
        onSelect: () => void pickUpload(true),
      },
      {
        key: "mkdir",
        label: "新建文件夹",
        icon: FolderPlus,
        shortcut: SHORTCUTS.newFolder,
        onSelect: () => openDialog({ type: "mkdir" }),
      },
      "separator",
      {
        key: "select-all",
        label: "全选",
        icon: CheckCheck,
        shortcut: SHORTCUTS.selectAll,
        disabled: files.length === 0,
        onSelect: selection.selectAll,
      },
      { key: "refresh", label: "刷新", icon: RefreshCw, shortcut: SHORTCUTS.refresh, onSelect: refresh },
    ];
  }

  function gridColumns(): number {
    const grid = contentRef.current?.querySelector<HTMLElement>('[data-slot="file-grid"]');
    if (!grid) return 1;
    return getComputedStyle(grid).gridTemplateColumns.split(" ").filter(Boolean).length || 1;
  }

  function arrowDelta(key: string): number {
    const cols = viewMode === "grid" ? gridColumns() : 1;
    if (key === "ArrowDown") return cols;
    if (key === "ArrowUp") return -cols;
    if (viewMode !== "grid") return 0;
    return key === "ArrowRight" ? 1 : -1;
  }

  function handleKeyDown(e: KeyboardEvent) {
    if (e.defaultPrevented || e.isComposing) return;
    const target = e.target instanceof Element ? e.target : null;
    if (target?.closest(TYPING_OR_OVERLAY) || dialogOpen || previewOpen || shortcutsOpen || shareOpen) return;
    const key = e.key.length === 1 ? e.key.toLowerCase() : e.key;
    if ((key === "Enter" || key === " ") && target?.closest(ACTIVATABLE)) return;

    if (e.ctrlKey || e.metaKey) {
      if (key === "a") selection.selectAll();
      else if (key === "f") searchRef.current?.focus();
      else if (key === "u" && !search) void pickUpload(false);
      else if (key === "r") refresh();
      else if (key === "n" && e.shiftKey && !search) openDialog({ type: "mkdir" });
      else return;
    } else if (e.altKey) {
      if (key !== "ArrowUp" || (path.length <= 1 && !search)) return;
      goUp();
    } else {
      switch (key) {
        case "Escape":
          if (selectedFiles.length > 0) selection.clear();
          else if (search) exitSearch();
          else return;
          break;
        case "Delete":
          if (selectedFiles.length === 0) return;
          requestDelete(selectedFiles);
          break;
        case "F2":
          if (search || selectedFiles.length === 0) return;
          if (single) openDialog({ type: "rename", file: single });
          else openDialog({ type: "batchRename", files: selectedFiles });
          break;
        case "Enter":
          if (!single) return;
          activate(single);
          break;
        case " ":
          if (!single || single.isDir) return;
          openPreview(single);
          break;
        case "Backspace":
          if (path.length <= 1 && !search) return;
          goUp();
          break;
        case "F5":
          refresh();
          break;
        case "?":
          setShortcutsOpen(true);
          break;
        case "Home":
          selection.moveTo(0, e.shiftKey);
          break;
        case "End":
          selection.moveTo(ids.length - 1, e.shiftKey);
          break;
        case "ArrowUp":
        case "ArrowDown":
        case "ArrowLeft":
        case "ArrowRight": {
          const delta = arrowDelta(key);
          if (!delta) return;
          selection.move(delta, e.shiftKey);
          break;
        }
        default:
          return;
      }
    }
    e.preventDefault();
  }

  function handleContextMenu(e: ReactMouseEvent) {
    const el = e.target instanceof Element ? e.target.closest<HTMLElement>("[data-fid]") : null;
    const file = el ? files.find((f) => f.fid === el.dataset.fid) : undefined;
    if (!file) {
      selection.clear();
      setMenuTargets([]);
    } else if (selection.selected.has(file.fid)) {
      setMenuTargets(selectedFiles);
    } else {
      selection.select(file.fid);
      setMenuTargets([file]);
    }
  }

  function handleBackgroundClick(e: ReactMouseEvent) {
    if (e.target instanceof Element && e.target.closest('[data-fid], thead, button, [role="checkbox"]')) return;
    selection.clear();
  }

  // 行组件 memo 化的前提：回调引用稳定。闭包本身每次渲染都换新（依赖
  // selection/搜索/目录状态），用 latest-ref 壳固定身份、内部始终调到最新闭包，
  // 行为与逐次重建完全一致
  const viewCallbacksRef = useRef<Partial<FileViewProps>>({});
  viewCallbacksRef.current = {
    onItemClick: (file, e) => selection.click(file.fid, { ctrl: e.ctrlKey || e.metaKey, shift: e.shiftKey }),
    onToggle: selection.toggle,
    onActivate: activate,
    renderActions: (file) => (
      <DropdownMenu>
        <DropdownMenuTrigger render={<Button size="icon" variant="ghost" className="size-7" aria-label="更多操作" />}>
          <Ellipsis />
        </DropdownMenuTrigger>
        <DropdownMenuContent align="end" className="min-w-44">
          <DropdownMenuEntries entries={fileEntries([file])} />
        </DropdownMenuContent>
      </DropdownMenu>
    ),
  };
  const viewCallbacks = useMemo(
    () => ({
      onItemClick: (file: DriveFile, e: ReactMouseEvent) => viewCallbacksRef.current.onItemClick?.(file, e),
      onToggle: (fid: string, checked: boolean) => viewCallbacksRef.current.onToggle?.(fid, checked),
      onActivate: (file: DriveFile) => viewCallbacksRef.current.onActivate?.(file),
      renderActions: (file: DriveFile) => viewCallbacksRef.current.renderActions?.(file),
    }),
    [],
  );
  const viewProps: FileViewProps = {
    files,
    selected: selection.selected,
    cursor: selection.cursor,
    ...viewCallbacks,
  };

  let content: ReactNode;
  if (search) {
    if (search.error) content = <ErrorState message={search.error} onRetry={refresh} />;
    else if (search.results === null) content = viewMode === "grid" ? <FileGridSkeleton /> : <FileListSkeleton />;
    else if (files.length === 0) {
      content = (
        <StateView art={<SearchEmptyArt />} title={`整个网盘都没有找到“${search.keyword}”`} description="试试换个关键词" />
      );
    } else if (viewMode === "grid") content = <FileGridView {...viewProps} />;
    else {
      content = (
        <FileListView
          {...viewProps}
          sort={sort}
          onSort={toggleSort}
          onToggleAll={(checked) => (checked ? selection.selectAll() : selection.clear())}
        />
      );
    }
  } else if (cached === undefined) {
    // 第一次打开该目录：加载中显示骨架屏，失败时显示错误和重试
    if (error) content = <ErrorState message={error} onRetry={refresh} />;
    else content = viewMode === "grid" ? <FileGridSkeleton /> : <FileListSkeleton />;
  } else if (files.length === 0) {
    content =
      typeFilter !== "all" && !query && children.length > 0 ? (
        <StateView art={<FilterEmptyArt />} title={`当前目录没有${typeLabel}`} description="换个类型，或选择「全部类型」" />
      ) : (
        <EmptyState query={query} canSearch={canSearch} onUpload={() => void pickUpload(false)} />
      );
  } else if (viewMode === "grid") {
    content = <FileGridView {...viewProps} />;
  } else {
    content = (
      <FileListView
        {...viewProps}
        sort={sort}
        onSort={toggleSort}
        onToggleAll={(checked) => (checked ? selection.selectAll() : selection.clear())}
      />
    );
  }

  return (
    <>
      <PageHeader
        actions={
          <div className="relative w-56">
            <Search className="pointer-events-none absolute top-1/2 left-2.5 size-4 -translate-y-1/2 text-muted-foreground" />
            <Input
              ref={searchRef}
              value={query}
              onChange={(e) => setQuery(e.target.value)}
              onKeyDown={(e) => {
                if (e.key === "Enter" && !e.nativeEvent.isComposing) {
                  runSearch();
                  return;
                }
                if (e.key !== "Escape") return;
                if (search) exitSearch();
                else if (query) setQuery("");
                else e.currentTarget.blur();
              }}
              placeholder={canSearch ? "筛选当前目录，回车搜全盘" : "筛选当前目录"}
              title={canSearch ? "输入即筛选当前目录；按回车搜索整个网盘" : "该网盘暂不支持全盘搜索，只筛选当前目录"}
              className="h-7 pl-8"
            />
          </div>
        }
      >
        <Breadcrumb className="min-w-0">
          {/* 标题栏高度固定，面包屑不换行，过长时截断 */}
          <BreadcrumbList className="flex-nowrap overflow-hidden">
            {search && (
              <>
                <BreadcrumbItem className="min-w-0">
                  <BreadcrumbLink render={<button type="button" />} className="truncate" onClick={exitSearch}>
                    {current.name}
                  </BreadcrumbLink>
                </BreadcrumbItem>
                <BreadcrumbSeparator />
                <BreadcrumbItem className="min-w-0">
                  <BreadcrumbPage className="truncate">搜索“{search.keyword}”</BreadcrumbPage>
                </BreadcrumbItem>
              </>
            )}
            {!search && path.map((crumb, i) => (
              <Fragment key={crumb.fid}>
                {i > 0 && <BreadcrumbSeparator />}
                <BreadcrumbItem className="min-w-0">
                  {i === path.length - 1 ? (
                    <BreadcrumbPage className="truncate">{crumb.name}</BreadcrumbPage>
                  ) : (
                    <BreadcrumbLink
                      render={<button type="button" />}
                      className="truncate"
                      onClick={() => navigateTo(i)}
                    >
                      {crumb.name}
                    </BreadcrumbLink>
                  )}
                </BreadcrumbItem>
              </Fragment>
            ))}
          </BreadcrumbList>
        </Breadcrumb>
      </PageHeader>

      <div className="@container/toolbar flex h-12 shrink-0 items-center gap-2 border-b px-3">
        <Tip
          label="返回上一级"
          keys={SHORTCUTS.goUp}
          render={
            <Button
              size="icon"
              variant="ghost"
              className="size-8"
              disabled={path.length <= 1 && !search}
              onClick={goUp}
              aria-label="返回上一级"
            />
          }
        >
          <CornerLeftUp />
        </Tip>
        <Separator orientation="vertical" className="data-[orientation=vertical]:h-4" />
        {selectedFiles.length > 0 ? (
          <>
            <span className="inline-flex h-7 shrink-0 items-center gap-1.5 rounded-full bg-primary/10 pr-1 pl-2.5 text-xs font-medium whitespace-nowrap text-primary animate-in fade-in-0 slide-in-from-left-1">
              <CheckCheck className="size-3.5" />
              已选 {selectedFiles.length} 项
              <button
                type="button"
                aria-label="取消选择"
                title="取消选择"
                className="ml-0.5 inline-flex size-5 items-center justify-center rounded-full hover:bg-primary/15"
                onClick={selection.clear}
              >
                <X className="size-3" />
              </button>
            </span>
            <ToolButton label="下载" icon={<Download />} variant="default" onClick={() => download(selectedFiles)} />
            {single && !search && (
              <ToolButton label="重命名" icon={<Pencil />} onClick={() => openDialog({ type: "rename", file: single })} />
            )}
            {selectedFiles.length > 1 && !search && (
              <ToolButton
                label="批量重命名"
                icon={<Pencil />}
                onClick={() => openDialog({ type: "batchRename", files: selectedFiles })}
              />
            )}
            {!search && (
              <>
                <ToolButton
                  label="移动"
                  icon={<FolderInput />}
                  onClick={() => openDialog({ type: "transfer", mode: "move", files: selectedFiles })}
                />
                <ToolButton
                  label="复制"
                  icon={<Copy />}
                  onClick={() => openDialog({ type: "transfer", mode: "copy", files: selectedFiles })}
                />
              </>
            )}
            <ToolButton label="分享" icon={<Share2 />} onClick={() => openShare(selectedFiles)} />
            <ToolButton
              label="删除"
              icon={<Trash2 />}
              variant="destructive"
              onClick={() => requestDelete(selectedFiles)}
            />
          </>
        ) : search ? (
          <span className="min-w-0 truncate text-xs text-muted-foreground">
            全盘搜索结果，最多显示 100 条；按 Esc 返回「{current.name}」
          </span>
        ) : (
          <>
            <DropdownMenu>
              <DropdownMenuTrigger render={<Button size="sm" />}>
                <Upload />
                上传
              </DropdownMenuTrigger>
              <DropdownMenuContent align="start" className="min-w-40">
                <DropdownMenuEntries entries={backgroundEntries().slice(0, 2)} />
              </DropdownMenuContent>
            </DropdownMenu>
            <Button size="sm" variant="outline" onClick={() => openDialog({ type: "mkdir" })}>
              <FolderPlus />
              新建文件夹
            </Button>
          </>
        )}

        <div className="ml-auto flex shrink-0 items-center gap-1">
          <span className="mr-1 hidden text-xs whitespace-nowrap text-muted-foreground @3xl/toolbar:inline">
            {files.length} 项
          </span>
          <DropdownMenu>
            <DropdownMenuTrigger
              render={
                <Button
                  size="sm"
                  variant={typeFilter === "all" ? "ghost" : "secondary"}
                  title={`类型：${typeLabel}`}
                  aria-label={`类型：${typeLabel}`}
                />
              }
            >
              <ListFilter />
              <span className={rightLabel}>{typeLabel}</span>
            </DropdownMenuTrigger>
            <DropdownMenuContent align="end" className="min-w-32">
              <DropdownMenuRadioGroup
                value={typeFilter}
                onValueChange={(v) => {
                  setTypeFilter(String(v) as FileCategory | "all");
                  selection.clear();
                }}
              >
                <DropdownMenuRadioItem value="all">全部类型</DropdownMenuRadioItem>
                {FILE_CATEGORIES.map(({ value, label, icon: Icon }) => (
                  <DropdownMenuRadioItem key={value} value={value}>
                    <Icon />
                    {label}
                  </DropdownMenuRadioItem>
                ))}
              </DropdownMenuRadioGroup>
            </DropdownMenuContent>
          </DropdownMenu>
          <DropdownMenu>
            <DropdownMenuTrigger
              render={
                <Button
                  size="sm"
                  variant="ghost"
                  title={`排序：${SORT_LABELS[sort.key]}`}
                  aria-label={`排序：${SORT_LABELS[sort.key]}`}
                />
              }
            >
              <ArrowUpDown />
              <span className={rightLabel}>{SORT_LABELS[sort.key]}</span>
            </DropdownMenuTrigger>
            <DropdownMenuContent align="end" className="min-w-36">
              <DropdownMenuRadioGroup
                value={sort.key}
                onValueChange={(v) => setSort((s) => ({ ...s, key: String(v) as SortKey }))}
              >
                {(Object.keys(SORT_LABELS) as SortKey[]).map((key) => (
                  <DropdownMenuRadioItem key={key} value={key}>
                    {SORT_LABELS[key]}
                  </DropdownMenuRadioItem>
                ))}
              </DropdownMenuRadioGroup>
              <DropdownMenuSeparator />
              <DropdownMenuRadioGroup
                value={sort.desc ? "desc" : "asc"}
                onValueChange={(v) => setSort((s) => ({ ...s, desc: v === "desc" }))}
              >
                <DropdownMenuRadioItem value="asc">升序</DropdownMenuRadioItem>
                <DropdownMenuRadioItem value="desc">降序</DropdownMenuRadioItem>
              </DropdownMenuRadioGroup>
            </DropdownMenuContent>
          </DropdownMenu>
          <ToggleGroup
            value={[viewMode]}
            onValueChange={(v) => v[0] && setViewMode(v[0] as ViewMode)}
            variant="outline"
            size="sm"
            spacing={0}
          >
            <ToggleGroupItem value="list" aria-label="列表视图" title="列表视图">
              <List />
            </ToggleGroupItem>
            <ToggleGroupItem value="grid" aria-label="网格视图" title="网格视图">
              <LayoutGrid />
            </ToggleGroupItem>
          </ToggleGroup>
          <Tip
            label="刷新"
            keys={SHORTCUTS.refresh}
            render={<Button size="icon" variant="ghost" className="size-8" aria-label="刷新" onClick={refresh} />}
          >
            <RefreshCw className={cn(loading && "animate-spin")} />
          </Tip>
          <Tip
            label="键盘快捷键"
            keys={SHORTCUTS.help}
            render={
              <Button
                size="icon"
                variant="ghost"
                className="size-8"
                aria-label="键盘快捷键"
                onClick={() => setShortcutsOpen(true)}
              />
            }
          >
            <Keyboard />
          </Tip>
        </div>
      </div>

      <ContextMenu>
        <ContextMenuTrigger
          ref={contentRef}
          className="relative flex min-h-0 flex-1 flex-col"
          onContextMenu={handleContextMenu}
          onClick={handleBackgroundClick}
          {...handlers}
        >
          {error && cached !== undefined && <InlineError message={error} />}
          <ScrollArea className="min-h-0 flex-1">{content}</ScrollArea>
          {dragging && (
            <div className="pointer-events-none absolute inset-3 z-20 flex flex-col items-center justify-center gap-3 rounded-2xl border-2 border-dashed border-primary/60 bg-primary/5 backdrop-blur-[2px] animate-in fade-in-0 zoom-in-[0.98] duration-150">
              <div className="motion-float flex size-14 items-center justify-center rounded-2xl bg-primary text-primary-foreground shadow-lg shadow-primary/30">
                <Upload className="size-6" />
              </div>
              <div className="space-y-0.5 text-center">
                <p className="text-sm font-medium">松开即可上传</p>
                <p className="text-xs text-muted-foreground">上传到「{current.name}」</p>
              </div>
            </div>
          )}
        </ContextMenuTrigger>
        <ContextMenuContent className="min-w-48">
          <ContextMenuEntries entries={fileEntries(menuTargets)} />
        </ContextMenuContent>
      </ContextMenu>

      <NameDialog
        open={dialogOpen && dialog?.type === "mkdir"}
        onOpenChange={setDialogOpen}
        title="新建文件夹"
        label="文件夹名称"
        initialValue={uniqueName(children, "新建文件夹")}
        confirmText="创建"
        validate={(name) => validateName(name, children)}
        onSubmit={(name) => {
          store.createFolder(drive.id, current.fid, name).then(
            () => toast.success(`已创建文件夹「${name}」`),
            (e: unknown) => toast.error("创建文件夹失败", { description: errorMessage(e) }),
          );
        }}
      />

      <NameDialog
        open={dialogOpen && dialog?.type === "rename"}
        onOpenChange={setDialogOpen}
        title="重命名"
        label="新名称"
        initialValue={dialog?.type === "rename" ? dialog.file.name : ""}
        selectBaseName={dialog?.type === "rename" && !dialog.file.isDir}
        validate={(name) => validateName(name, children, dialog?.type === "rename" ? dialog.file.fid : undefined)}
        onSubmit={(name) => {
          if (dialog?.type !== "rename") return;
          store.rename(drive.id, current.fid, dialog.file.fid, name).then(
            () => toast.success("已重命名"),
            (e: unknown) => toast.error("重命名失败", { description: errorMessage(e) }),
          );
        }}
      />

      <ConfirmDialog
        open={dialogOpen && dialog?.type === "delete"}
        onOpenChange={setDialogOpen}
        title={
          dialog?.type === "delete" && dialog.files.length === 1
            ? `删除「${dialog.files[0].name}」？`
            : `删除选中的 ${dialog?.type === "delete" ? dialog.files.length : 0} 项？`
        }
        description={
          dialog?.type === "delete" && dialog.files.some((f) => f.isDir)
            ? "文件夹内的所有内容也会一并删除。支持回收站的网盘可在回收站中找回。"
            : "支持回收站的网盘可在回收站中找回。"
        }
        confirmText="删除"
        destructive
        onConfirm={() => dialog?.type === "delete" && removeFiles(dialog.files)}
      />

      <FilePreview
        driveId={drive.id}
        file={previewFile}
        location={path.map((c) => c.name).join(" / ")}
        open={previewOpen}
        onOpenChange={setPreviewOpen}
        onDownload={(file) => download([file])}
        onRename={(file) => {
          setPreviewOpen(false);
          openDialog({ type: "rename", file });
        }}
        onDelete={(file) => {
          setPreviewOpen(false);
          requestDelete([file]);
        }}
      />

      <FolderPickerDialog
        key={dialogSeq}
        open={dialogOpen && dialog?.type === "transfer"}
        onOpenChange={setDialogOpen}
        drive={drive}
        mode={dialog?.type === "transfer" ? dialog.mode : "move"}
        files={dialog?.type === "transfer" ? dialog.files : NO_FILES}
        sourceFid={current.fid}
        onConfirm={(target) =>
          dialog?.type === "transfer" ? transferTo(dialog.mode, dialog.files, target) : Promise.resolve()
        }
      />

      <ShareDialog
        key={shareKey}
        open={shareOpen}
        onOpenChange={setShareOpen}
        driveId={drive.id}
        files={shareTargets}
      />

      <BatchRenameDialog
        open={dialogOpen && dialog?.type === "batchRename"}
        onOpenChange={setDialogOpen}
        files={dialog?.type === "batchRename" ? dialog.files : NO_FILES}
        siblings={children}
        onSubmit={batchRename}
      />
      <ShortcutsDialog open={shortcutsOpen} onOpenChange={setShortcutsOpen} />
    </>
  );
}

function Tip({
  label,
  keys,
  render,
  children,
}: {
  label: string;
  keys?: readonly string[];
  render: ReactElement;
  children: ReactNode;
}) {
  return (
    <Tooltip>
      <TooltipTrigger render={render}>{children}</TooltipTrigger>
      <TooltipContent>
        <span className="flex items-center gap-2">
          {label}
          {keys && (
            <KbdGroup>
              {keys.map((key) => (
                <Kbd key={key}>{key}</Kbd>
              ))}
            </KbdGroup>
          )}
        </span>
      </TooltipContent>
    </Tooltip>
  );
}

/** 选中文件时的工具栏按钮：工具栏够宽才显示文字，窄了只留图标，悬停看名称 */
function ToolButton({
  label,
  icon,
  variant = "outline",
  onClick,
}: {
  label: string;
  icon: ReactNode;
  variant?: "default" | "outline" | "destructive";
  onClick: () => void;
}) {
  return (
    <Tip label={label} render={<Button size="sm" variant={variant} aria-label={label} onClick={onClick} />}>
      {icon}
      <span className="hidden @4xl/toolbar:inline">{label}</span>
    </Tip>
  );
}

function EmptyState({ query, canSearch, onUpload }: { query: string; canSearch: boolean; onUpload: () => void }) {
  if (query) {
    return (
      <StateView
        art={<SearchEmptyArt />}
        title={`当前目录没有匹配“${query}”的文件`}
        description={canSearch ? "按回车搜索整个网盘" : "该网盘暂不支持全盘搜索，试试换个关键词"}
      />
    );
  }
  return (
    <StateView
      art={<EmptyFolderArt />}
      tone="primary"
      title="这个文件夹是空的"
      description="把文件拖到这里即可上传，也可以右键空白处新建文件夹"
      action={
        <Button size="sm" onClick={onUpload}>
          <Upload />
          上传文件
        </Button>
      }
    />
  );
}

function ErrorState({ message, onRetry }: { message: string; onRetry: () => void }) {
  return (
    <StateView
      art={<ErrorArt />}
      tone="danger"
      title="加载失败"
      description={message}
      action={
        <Button size="sm" variant="outline" onClick={onRetry}>
          <RefreshCw />
          重试
        </Button>
      }
    />
  );
}
