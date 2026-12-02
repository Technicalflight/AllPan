import { Fragment, useEffect, useMemo, useState } from "react";
import {
  ArrowLeft,
  ChevronRight,
  ClipboardPaste,
  Download,
  RefreshCw,
  Save,
} from "lucide-react";
import { toast } from "sonner";
import { DriveIcon, FileTile } from "@/components/common/file-icon";
import { ErrorView, InlineError, LoadingView, StateView } from "@/components/common/state-view";
import { EmptyFolderArt } from "@/components/common/illustrations";
import { FolderPickerDialog, type FolderTarget } from "@/components/dialogs/folder-picker-dialog";
import { PageHeader } from "@/components/layout/page-header";
import { Button } from "@/components/ui/button";
import { Checkbox } from "@/components/ui/checkbox";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { ScrollArea } from "@/components/ui/scroll-area";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Separator } from "@/components/ui/separator";
import { Textarea } from "@/components/ui/textarea";
import { api, errorMessage, type ParsedShare } from "@/lib/api";
import { DRIVE_KINDS } from "@/lib/drive-kinds";
import { formatSize } from "@/lib/format";
import { cn } from "@/lib/utils";
import { useAppState, useAppActions } from "@/store/app-store";
import type { DriveAccount, DriveFile } from "@/types/drive";

interface Crumb {
  fid: string;
  name: string;
}

interface Opened {
  drive: DriveAccount;
  title: string;
  session: string;
  root: Crumb;
  /** 经典蓝奏云分享只能下载，没有转存接口 */
  canSave: boolean;
}

const NO_FILES: DriveFile[] = [];

export function ShareLinkPage({ initialText }: { initialText?: string }) {
  const [opened, setOpened] = useState<Opened | null>(null);
  return opened ? (
    <ShareBrowser key={opened.session} opened={opened} onBack={() => setOpened(null)} />
  ) : (
    <ShareForm onOpened={setOpened} initialText={initialText} />
  );
}

function ShareForm({ onOpened, initialText }: { onOpened: (opened: Opened) => void; initialText?: string }) {
  const state = useAppState();
  const [text, setText] = useState(initialText ?? "");
  const [parsed, setParsed] = useState<ParsedShare | null>(null);
  const [password, setPassword] = useState("");
  const [driveId, setDriveId] = useState("");
  const [opening, setOpening] = useState(false);
  const [error, setError] = useState<string | null>(null);

  // 输入防抖：停止输入 300ms 才解析，避免编辑文案时每个键一次 IPC 往返
  const [debounced, setDebounced] = useState("");
  useEffect(() => {
    const timer = setTimeout(() => setDebounced(text), 300);
    return () => clearTimeout(timer);
  }, [text]);

  // 已在本页时又收到剪贴板识别事件：同步新文本（useState 初值只在挂载时生效）
  useEffect(() => {
    if (initialText) setText(initialText);
  }, [initialText]);

  useEffect(() => {
    let cancelled = false;
    const value = debounced.trim();
    if (!value) {
      setParsed(null);
      return;
    }
    api.parseShareLink(value).then(
      (result) => !cancelled && setParsed(result),
      () => !cancelled && setParsed(null),
    );
    return () => {
      cancelled = true;
    };
  }, [debounced]);

  // 识别出新的分享（或链接里的提取码变了）时自动填入；之后用户可以手动改
  const parsedKey = parsed ? `${parsed.kind}:${parsed.shareId}` : "";
  const parsedPassword = parsed?.password ?? "";
  useEffect(() => {
    setPassword(parsedPassword);
    setError(null);
  }, [parsedKey, parsedPassword]);

  const candidates = parsed ? state.drives.filter((d) => d.kind === parsed.kind) : [];
  const drive = candidates.find((d) => d.id === driveId) ?? candidates[0];
  const label = parsed ? DRIVE_KINDS[parsed.kind].label : "";

  async function paste() {
    try {
      setText(await navigator.clipboard.readText());
    } catch (e) {
      toast.error("无法读取剪贴板", { description: errorMessage(e) });
    }
  }

  async function open() {
    if (!parsed || !drive || opening) return;
    setOpening(true);
    setError(null);
    try {
      const share = await api.openShare(drive.id, parsed.shareId, password.trim() || null);
      onOpened({
        drive,
        title: share.title,
        session: share.session,
        root: { fid: share.root, name: share.title },
        canSave: !(parsed.kind === "lanzou" && parsed.shareId.startsWith("classic:")),
      });
    } catch (e) {
      setError(errorMessage(e));
    } finally {
      setOpening(false);
    }
  }

  let status: string;
  if (!text.trim()) status = "支持已添加的各家网盘的分享链接，可以直接粘贴整段分享文案";
  else if (!parsed) status = "没有识别出支持的分享链接";
  else status = `已识别：${label}分享${parsed.password ? "，已自动填入提取码" : ""}`;

  return (
    <>
      <PageHeader>
        <h1 className="pointer-events-none text-sm font-medium">解析分享链接</h1>
      </PageHeader>
      <ScrollArea className="min-h-0 flex-1">
        <form
          className="mx-auto grid max-w-2xl gap-5 p-6"
          onSubmit={(e) => {
            e.preventDefault();
            void open();
          }}
        >
          <div className="grid gap-2">
            <div className="flex items-center justify-between">
              <Label htmlFor="share-text">分享链接</Label>
              <Button type="button" size="sm" variant="ghost" onClick={() => void paste()}>
                <ClipboardPaste />
                粘贴
              </Button>
            </div>
            <Textarea
              id="share-text"
              value={text}
              spellCheck={false}
              placeholder={"例如：链接: https://pan.baidu.com/s/1xxxx 提取码: abcd\n也可以粘贴整段分享文案或移动云盘口令"}
              className="min-h-24 max-h-48 font-mono text-xs leading-relaxed break-all"
              onChange={(e) => setText(e.target.value)}
            />
            {parsed ? (
              <p className="flex items-center gap-1.5 text-xs">
                <DriveIcon kind={parsed.kind} className="size-4" />
                {status}
              </p>
            ) : (
              <p className={cn("text-xs", text.trim() ? "text-destructive" : "text-muted-foreground")}>{status}</p>
            )}
          </div>

          {parsed && (
            <>
              <div className="grid gap-2">
                <Label htmlFor="share-password">提取码</Label>
                <Input
                  id="share-password"
                  value={password}
                  maxLength={8}
                  autoComplete="off"
                  spellCheck={false}
                  placeholder="没有提取码可以不填"
                  className="font-mono tracking-widest"
                  onChange={(e) => setPassword(e.target.value.trim())}
                />
              </div>

              <div className="grid gap-2">
                <Label>使用账号</Label>
                {candidates.length === 0 ? (
                  <p className="rounded-md bg-muted px-3 py-2 text-sm text-muted-foreground">
                    解析{label}的分享需要登录{label}，请先在侧边栏添加一个{label}账号。
                  </p>
                ) : candidates.length === 1 ? (
                  <div className="flex h-8 items-center gap-2 rounded-lg border bg-muted/40 px-2.5 text-sm">
                    <DriveIcon kind={candidates[0].kind} className="size-4" />
                    <span className="truncate">{candidates[0].name}</span>
                  </div>
                ) : (
                  <Select
                    items={candidates.map((d) => ({ value: d.id, label: d.name }))}
                    value={drive?.id ?? ""}
                    onValueChange={(v) => v && setDriveId(String(v))}
                  >
                    <SelectTrigger className="w-full">
                      <SelectValue />
                    </SelectTrigger>
                    <SelectContent>
                      {candidates.map((d) => (
                        <SelectItem key={d.id} value={d.id}>
                          {d.name}
                        </SelectItem>
                      ))}
                    </SelectContent>
                  </Select>
                )}
              </div>
            </>
          )}

          {error && (
            <p role="alert" className="rounded-md bg-destructive/10 px-3 py-2 text-sm text-destructive">
              {error}
            </p>
          )}

          <div className="flex justify-end">
            <Button type="submit" disabled={!parsed || !drive || opening}>
              {opening ? "正在解析…" : "解析"}
            </Button>
          </div>
        </form>
      </ScrollArea>
    </>
  );
}

function ShareBrowser({ opened, onBack }: { opened: Opened; onBack: () => void }) {
  const state = useAppState();
  const { invalidateDrive, download } = useAppActions();
  const [path, setPath] = useState<Crumb[]>([opened.root]);
  const [cache, setCache] = useState<Record<string, DriveFile[]>>({});
  const [error, setError] = useState<string | null>(null);
  const [loading, setLoading] = useState(false);
  const [reloadKey, setReloadKey] = useState(0);
  const [selected, setSelected] = useState<Set<string>>(() => new Set());
  const [saving, setSaving] = useState<DriveFile[]>([]);
  const [pickerOpen, setPickerOpen] = useState(false);
  const [pickerKey, setPickerKey] = useState(0);
  const current = path[path.length - 1];
  const listed = cache[current.fid];

  useEffect(() => {
    let cancelled = false;
    setLoading(true);
    setError(null);
    api
      .listShare(opened.drive.id, opened.session, current.fid)
      .then(
        (list) => !cancelled && setCache((c) => ({ ...c, [current.fid]: list })),
        (e: unknown) => !cancelled && setError(errorMessage(e)),
      )
      .finally(() => !cancelled && setLoading(false));
    return () => {
      cancelled = true;
    };
  }, [opened, current.fid, reloadKey]);

  // 文件夹在前，再按名称排序
  const files = useMemo(
    () =>
      [...(listed ?? NO_FILES)].sort(
        (a, b) => Number(b.isDir) - Number(a.isDir) || a.name.localeCompare(b.name, "zh-CN"),
      ),
    [listed],
  );
  const selectedFiles = files.filter((f) => selected.has(f.fid));
  const allSelected = files.length > 0 && selectedFiles.length === files.length;
  const targets = selectedFiles.length > 0 ? selectedFiles : files;

  function navigate(next: Crumb[]) {
    setPath(next);
    setSelected(new Set());
  }

  function toggle(fid: string) {
    setSelected((prev) => {
      const next = new Set(prev);
      if (next.has(fid)) next.delete(fid);
      else next.add(fid);
      return next;
    });
  }

  function askSave() {
    if (targets.length === 0) return;
    setSaving(targets);
    setPickerKey((k) => k + 1);
    setPickerOpen(true);
  }

  async function save(target: FolderTarget) {
    try {
      await api.saveShare(opened.drive.id, opened.session, saving.map((f) => f.fid), target.fid);
    } finally {
      // 部分成功时目标目录也变了，清掉目录缓存，打开时重新加载
      invalidateDrive(opened.drive.id);
    }
    setSelected(new Set());
    toast.success(`已保存 ${saving.length} 项到「${target.name}」`, { description: opened.drive.name });
  }

  function downloadTargets() {
    if (targets.length === 0) return;
    // 文件夹要先逐层列出所有文件，可能需要一会儿
    const id = toast.loading("正在准备下载…");
    const dir = state.settings.downloadDir;
    download(opened.drive.id, targets, dir, opened.session).then(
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

  let content;
  if (listed === undefined) {
    content = error ? (
      <ErrorView message={error} onRetry={() => setReloadKey((k) => k + 1)} />
    ) : (
      <LoadingView />
    );
  } else if (files.length === 0) {
    content = <StateView art={<EmptyFolderArt />} title="这个文件夹是空的" />;
  } else {
    content = (
      <table className="w-full text-sm">
        <thead className="sticky top-0 z-10 bg-background text-xs text-muted-foreground">
          <tr className="border-b">
            <th className="w-10 px-3 py-2">
              <Checkbox
                aria-label="全选"
                checked={allSelected}
                onCheckedChange={(on) => setSelected(on ? new Set(files.map((f) => f.fid)) : new Set())}
              />
            </th>
            <th className="px-2 py-2 text-left font-medium">名称</th>
            <th className="w-28 px-2 py-2 text-right font-medium">大小</th>
            <th className="w-40 px-3 py-2 text-left font-medium">修改时间</th>
          </tr>
        </thead>
        <tbody>
          {files.map((file) => {
            const checked = selected.has(file.fid);
            return (
              <tr
                key={file.fid}
                className={cn("border-b hover:bg-muted/50", checked && "bg-muted")}
                onClick={() => toggle(file.fid)}
                onDoubleClick={() => file.isDir && navigate([...path, { fid: file.fid, name: file.name }])}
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
                    {file.isDir ? (
                      <button
                        type="button"
                        className="truncate text-left hover:underline"
                        title={file.name}
                        onClick={(e) => {
                          e.stopPropagation();
                          navigate([...path, { fid: file.fid, name: file.name }]);
                        }}
                      >
                        {file.name}
                      </button>
                    ) : (
                      <span className="truncate" title={file.name}>
                        {file.name}
                      </span>
                    )}
                  </div>
                </td>
                <td className="px-2 py-2 text-right text-muted-foreground tabular-nums">
                  {file.isDir ? "—" : formatSize(file.size)}
                </td>
                <td className="px-3 py-2 text-muted-foreground tabular-nums">{file.time ?? "—"}</td>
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
        <h1 className="pointer-events-none truncate text-sm font-medium">分享 · {opened.title}</h1>
      </PageHeader>

      <div className="flex h-11 shrink-0 items-center gap-2 border-b px-3">
        <Button size="sm" variant="ghost" onClick={onBack}>
          <ArrowLeft />
          重新解析
        </Button>
        <Separator orientation="vertical" className="data-[orientation=vertical]:h-4" />
        <nav className="flex min-w-0 flex-1 items-center gap-1 overflow-hidden text-sm" aria-label="分享内位置">
          {path.map((crumb, i) => (
            <Fragment key={crumb.fid || "root"}>
              {i > 0 && <ChevronRight className="size-3.5 shrink-0 text-muted-foreground" />}
              {i === path.length - 1 ? (
                <span className="truncate font-medium">{crumb.name}</span>
              ) : (
                <button
                  type="button"
                  className="truncate text-muted-foreground hover:text-foreground"
                  onClick={() => navigate(path.slice(0, i + 1))}
                >
                  {crumb.name}
                </button>
              )}
            </Fragment>
          ))}
        </nav>
        <div className="flex shrink-0 items-center gap-1">
          {listed && <span className="mr-1 text-xs text-muted-foreground">{files.length} 项</span>}
          <Button size="sm" variant="outline" disabled={targets.length === 0} onClick={downloadTargets}>
            <Download />
            {selectedFiles.length > 0 ? `下载 ${selectedFiles.length} 项` : "全部下载"}
          </Button>
          {opened.canSave && (
            <Button size="sm" disabled={targets.length === 0} onClick={askSave}>
              <Save />
              {selectedFiles.length > 0 ? `转存 ${selectedFiles.length} 项` : "全部转存"}
            </Button>
          )}
          <Button
            size="icon"
            variant="ghost"
            className="size-8"
            aria-label="刷新"
            title="刷新"
            onClick={() => setReloadKey((k) => k + 1)}
          >
            <RefreshCw className={cn(loading && "animate-spin")} />
          </Button>
        </div>
      </div>

      {error && listed !== undefined && <InlineError message={error} />}
      <ScrollArea className="min-h-0 flex-1">{content}</ScrollArea>

      <FolderPickerDialog
        key={pickerKey}
        open={pickerOpen}
        onOpenChange={setPickerOpen}
        drive={opened.drive}
        mode="save"
        files={saving}
        sourceFid=""
        onConfirm={save}
      />
    </>
  );
}
