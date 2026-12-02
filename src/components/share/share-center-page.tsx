import { useEffect, useMemo, useRef, useState } from "react";
import { FolderInput, Link2, RefreshCw, Share2, ShieldCheck, X } from "lucide-react";
import { ErrorView, InlineError, StateView } from "@/components/common/state-view";
import { PageHeader } from "@/components/layout/page-header";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Checkbox } from "@/components/ui/checkbox";
import { Textarea } from "@/components/ui/textarea";
import { ScrollArea } from "@/components/ui/scroll-area";
import { Tabs, TabsContent, TabsList, TabsTrigger } from "@/components/ui/tabs";
import { BaiduSmsVerifyDialog } from "@/components/dialogs/baidu-sms-verify-dialog";
import { FolderPickerDialog } from "@/components/dialogs/folder-picker-dialog";
import { api, errorMessage } from "@/lib/api";
import { DRIVE_KINDS } from "@/lib/drive-kinds";
import { useAppState } from "@/store/app-store";
import type { DriveAccount, DriveKind, MySharesBucket, ShareRecord } from "@/types/drive";
import { cn } from "@/lib/utils";

/** 分享中心：各网盘「我创建的分享」统一管理 + 口令/链接批量转存助手 */
export function ShareCenterPage() {
  return (
    <div className="flex h-full min-h-0 flex-col">
      <PageHeader>
        <Share2 className="size-4 shrink-0 text-muted-foreground" />
        <span className="truncate text-sm font-medium">分享中心</span>
      </PageHeader>
      <Tabs defaultValue="mine" className="flex min-h-0 flex-1 flex-col">
        <TabsList className="mx-4 mt-2 w-fit">
          <TabsTrigger value="mine">
            <Link2 />
            我的分享
          </TabsTrigger>
          <TabsTrigger value="save">
            <FolderInput />
            批量转存
          </TabsTrigger>
        </TabsList>
        <TabsContent value="mine" className="min-h-0 flex-1">
          <MyShares />
        </TabsContent>
        <TabsContent value="save" className="min-h-0 flex-1">
          <BatchSave />
        </TabsContent>
      </Tabs>
    </div>
  );
}

// ---------------- 我的分享 ----------------

function MyShares() {
  const [buckets, setBuckets] = useState<MySharesBucket[] | null>(null);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [reloadKey, setReloadKey] = useState(0);
  // 待取消的分享：driveId → shareId 集合
  const [selected, setSelected] = useState<Map<string, Set<string>>>(() => new Map());
  const [cancelling, setCancelling] = useState(false);
  const [message, setMessage] = useState<string | null>(null);
  // 百度风控：弹出短信验证对话框，验证通过后重试刚才失败的取消
  const [smsDriveId, setSmsDriveId] = useState<string | null>(null);
  const retryIdsRef = useRef<Set<string> | null>(null);

  useEffect(() => {
    let cancelled = false;
    setLoading(true);
    setError(null);
    api
      .mySharesAll(reloadKey > 0)
      .then((result) => !cancelled && setBuckets(result.buckets))
      .catch((e) => !cancelled && setError(errorMessage(e)))
      .finally(() => !cancelled && setLoading(false));
    return () => {
      cancelled = true;
    };
  }, [reloadKey]);

  const supported = buckets?.filter((b) => b.supported && !b.error) ?? [];
  const failed = buckets?.filter((b) => b.supported && b.error) ?? [];
  const unsupported = buckets?.filter((b) => !b.supported && !b.error) ?? [];
  const total = supported.reduce((sum, b) => sum + b.records.length, 0);
  const selectedCount = [...selected.values()].reduce((sum, set) => sum + set.size, 0);

  function toggle(b: MySharesBucket, shareId: string) {
    setSelected((prev) => {
      const next = new Map(prev);
      const set = new Set(next.get(b.driveId) ?? []);
      if (set.has(shareId)) set.delete(shareId);
      else set.add(shareId);
      if (set.size === 0) next.delete(b.driveId);
      else next.set(b.driveId, set);
      return next;
    });
  }

  async function cancelSelected() {
    if (selectedCount === 0) return;
    if (!window.confirm(`确定取消选中的 ${selectedCount} 个分享吗？取消后链接立即失效。`)) return;
    setCancelling(true);
    const failures: string[] = [];
    try {
      for (const [driveId, ids] of selected) {
        try {
          await api.cancelShare(driveId, [...ids]);
        } catch (e) {
          const bucket = buckets?.find((b) => b.driveId === driveId);
          const msg = errorMessage(e);
          failures.push(`${bucket?.driveName ?? driveId}：${msg}`);
          // 百度风控：记住失败的 shareId，验证通过后自动重试
          if (bucket?.kind === "baidu" && msg.includes("安全验证")) {
            retryIdsRef.current = ids;
            setSmsDriveId(driveId);
          }
        }
      }
      if (failures.length > 0) {
        setMessage(`部分取消失败：${failures.join("；")}`);
      } else {
        setMessage(`已取消 ${selectedCount} 个分享`);
      }
      setSelected(new Map());
      setReloadKey((k) => k + 1);
    } finally {
      setCancelling(false);
    }
  }

  // 验证通过：重试刚才被风控拦下的取消
  function onSmsVerified() {
    const driveId = smsDriveId;
    const ids = retryIdsRef.current;
    setSmsDriveId(null);
    retryIdsRef.current = null;
    if (!driveId || !ids || ids.size === 0) return;
    void (async () => {
      try {
        await api.cancelShare(driveId, [...ids]);
        setMessage(`已取消 ${ids.size} 个分享`);
      } catch (e) {
        setMessage(`重试取消失败：${errorMessage(e)}`);
      }
      setReloadKey((k) => k + 1);
    })();
  }

  return (
    <ScrollArea className="h-full">
      <div className="flex flex-col gap-4 p-4">
        <div className="flex items-center gap-2">
          <span className="text-xs text-muted-foreground">{total} 个分享</span>
          <Button variant="outline" size="sm" onClick={() => setReloadKey((k) => k + 1)} disabled={loading}>
            <RefreshCw />
            刷新
          </Button>
          <Button
            variant="destructive"
            size="sm"
            disabled={cancelling || selectedCount === 0}
            onClick={() => void cancelSelected()}
          >
            <X />
            取消所选{selectedCount > 0 ? `（${selectedCount}）` : ""}
          </Button>
        </div>
        {message && (
          <div className="rounded-md border bg-muted/40 px-3 py-2 text-xs text-muted-foreground">
            {message}
            <button className="ml-2 underline" onClick={() => setMessage(null)}>
              关闭
            </button>
          </div>
        )}
        {error && <ErrorView message={error} onRetry={() => setReloadKey((k) => k + 1)} />}
        {loading && !buckets && <p className="py-8 text-center text-sm text-muted-foreground">正在读取全部分享…</p>}
        {buckets &&
          supported.map((bucket) => (
            <section key={bucket.driveId} className="rounded-lg border">
              <header className="flex items-center gap-2 border-b px-3 py-2">
                <h3 className="min-w-0 flex-1 truncate text-sm font-medium">
                  {bucket.driveName}
                  <span className="ml-2 text-xs font-normal text-muted-foreground">{bucket.records.length} 条</span>
                </h3>
              </header>
              {bucket.records.length === 0 ? (
                <p className="px-3 py-4 text-xs text-muted-foreground">还没有创建过分享</p>
              ) : (
                <ul>
                  {bucket.records.map((record) => (
                    <ShareRow
                      key={record.shareId}
                      record={record}
                      checked={selected.get(bucket.driveId)?.has(record.shareId) ?? false}
                      onToggle={() => toggle(bucket, record.shareId)}
                    />
                  ))}
                </ul>
              )}
            </section>
          ))}
        {failed.map((b) => (
          <div key={b.driveId} className="flex items-center gap-2">
            <InlineError message={`${b.driveName}：${b.error ?? ""}`} />
            {/* 百度风控：读列表被拦时也能就地发起短信验证 */}
            {b.kind === "baidu" && (b.error ?? "").includes("安全验证") && (
              <Button variant="outline" size="sm" className="shrink-0" onClick={() => setSmsDriveId(b.driveId)}>
                <ShieldCheck />
                完成验证
              </Button>
            )}
          </div>
        ))}
        {smsDriveId && (
          <BaiduSmsVerifyDialog
            open
            onOpenChange={(open) => !open && setSmsDriveId(null)}
            driveId={smsDriveId}
            onVerified={onSmsVerified}
          />
        )}
        {unsupported.length > 0 && (
          <p className="px-1 text-xs text-muted-foreground">
            {unsupported.map((b) => b.driveName).join("、")} 暂不支持分享管理（后续版本接入）
          </p>
        )}
        {!loading && !error && buckets && total === 0 && supported.length === 0 && (
          <StateView icon={Share2} title="没有可管理的分享" description="支持分享管理的网盘里还没有创建过分享" />
        )}
      </div>
    </ScrollArea>
  );
}

function ShareRow({
  record,
  checked,
  onToggle,
}: {
  record: ShareRecord;
  checked: boolean;
  onToggle: () => void;
}) {
  return (
    <li className="flex items-center gap-3 px-3 py-2 text-sm hover:bg-muted/60">
      <Checkbox checked={checked} onCheckedChange={onToggle} aria-label={`选择 ${record.title}`} />
      <div className="min-w-0 flex-1">
        <p className="truncate">{record.title || record.shareId}</p>
        <p className="text-xs text-muted-foreground">
          {record.created ?? "—"}
          {record.password && <span className="ml-2">提取码 {record.password}</span>}
          {record.expireDays != null && <span className="ml-2">{record.expireDays} 天有效</span>}
        </p>
      </div>
    </li>
  );
}

// ---------------- 批量转存 ----------------

type LinkStatus = "pending" | "working" | "ok" | "failed" | "skipped";

interface LinkItem {
  text: string;
  status: LinkStatus;
  /** 解析结果或失败原因 */
  detail: string;
  kind: DriveKind | null;
}

/** 解析粘贴文本里的全部链接/口令：一行一条，也支持整段混排 */
function extractLinks(text: string): string[] {
  return text
    .split(/\n+/)
    .map((line) => line.trim())
    .filter((line) => line.length > 0 && !line.startsWith("#"));
}

function BatchSave() {
  const state = useAppState();
  const [text, setText] = useState("");
  const [items, setItems] = useState<LinkItem[]>([]);
  const [running, setRunning] = useState(false);
  const [pickingKind, setPickingKind] = useState<DriveKind | null>(null);
  // 每种网盘的转存目标目录（默认网盘根目录）
  const [targets, setTargets] = useState<Map<DriveKind, { driveId: string; fid: string; name: string }>>(
    () => new Map(),
  );

  const parsed = useMemo(() => items.filter((i) => i.kind !== null), [items]);
  const kinds = useMemo(() => [...new Set(parsed.map((i) => i.kind!).values())], [parsed]);

  function parse(): void {
    const links = extractLinks(text);
    // parseShareLink 是异步 IPC：先全量 await 再汇总结果
    void (async () => {
      const next: LinkItem[] = [];
      for (const line of links) {
        const parsedLine = await api.parseShareLink(line);
        next.push(
          parsedLine
            ? {
                text: line,
                status: "pending",
                detail: `${DRIVE_KINDS[parsedLine.kind].label} · ${parsedLine.shareId}`,
                kind: parsedLine.kind,
              }
            : { text: line, status: "skipped", detail: "识别不出链接/口令", kind: null },
        );
      }
      setItems(next);
    })();
  }

  function driveFor(kind: DriveKind): DriveAccount | undefined {
    return state.drives.find((d) => d.kind === kind);
  }

  function targetFor(kind: DriveKind): { driveId: string; fid: string; name: string } | undefined {
    const saved = targets.get(kind);
    if (saved) return saved;
    const drive = driveFor(kind);
    return drive ? { driveId: drive.id, fid: drive.rootFid, name: `${drive.name} 根目录` } : undefined;
  }

  async function run() {
    setRunning(true);
    try {
      for (let i = 0; i < items.length; i++) {
        const item = items[i];
        if (item.status !== "pending" || !item.kind) continue;
        setItems((prev) => prev.map((x, xi) => (xi === i ? { ...x, status: "working" } : x)));
        const target = targetFor(item.kind);
        const drive = driveFor(item.kind);
        if (!drive || !target) {
          setItems((prev) =>
            prev.map((x, xi) => (xi === i ? { ...x, status: "skipped", detail: "没有已连接的对应网盘" } : x)),
          );
          continue;
        }
        try {
          // 行内可能混着提取码，重新完整解析一次拿 password
          const parsedLine = await api.parseShareLink(item.text);
          const opened = await api.openShare(drive.id, parsedLine?.shareId ?? "", parsedLine?.password ?? null);
          const files = await api.listShare(drive.id, opened.session, opened.root);
          if (files.length === 0) {
            setItems((prev) => prev.map((x, xi) => (xi === i ? { ...x, status: "failed", detail: "分享是空的" } : x)));
            continue;
          }
          await api.saveShare(
            drive.id,
            opened.session,
            files.map((f) => f.fid),
            target.fid,
          );
          setItems((prev) =>
            prev.map((x, xi) => (xi === i ? { ...x, status: "ok", detail: `已转存 ${files.length} 项到 ${target.name}` } : x)),
          );
        } catch (e) {
          setItems((prev) =>
            prev.map((x, xi) => (xi === i ? { ...x, status: "failed", detail: errorMessage(e) } : x)),
          );
        }
        // 网盘限频：链接之间稍作间隔
        await new Promise((resolve) => setTimeout(resolve, 300));
      }
    } finally {
      setRunning(false);
    }
  }

  const okCount = items.filter((i) => i.status === "ok").length;
  const failCount = items.filter((i) => i.status === "failed").length;

  return (
    <ScrollArea className="h-full">
      <div className="flex flex-col gap-3 p-4">
        <p className="text-xs text-muted-foreground">
          粘贴分享链接或口令（一行一条，支持百度/阿里/夸克/UC/迅雷/115/123/天翼·139/蓝奏/光鸭），解析后逐条转存到对应网盘
        </p>
        <Textarea
          value={text}
          rows={5}
          placeholder={"粘贴链接，一行一条\nhttps://pan.baidu.com/s/1xxx?pwd=abcd\n夸克口令：动作首尚好多…"}
          onChange={(e) => setText(e.target.value)}
        />
        <div className="flex items-center gap-2">
          <Button variant="outline" onClick={parse} disabled={running || !text.trim()}>
            解析
          </Button>
          <Button onClick={() => void run()} disabled={running || parsed.length === 0}>
            {running ? "转存中…" : `转存 ${parsed.length} 条`}
          </Button>
          {items.length > 0 && !running && (
            <span className="text-xs text-muted-foreground">
              成功 {okCount} · 失败 {failCount}
            </span>
          )}
        </div>
        {kinds.map((kind) => {
          const drive = driveFor(kind);
          const target = targetFor(kind);
          return (
            <div key={kind} className="flex items-center gap-2 rounded-md border px-3 py-2 text-xs">
              <Badge variant="outline">{DRIVE_KINDS[kind].label}</Badge>
              <span className="text-muted-foreground">转存到：</span>
              <span className={cn("min-w-0 flex-1 truncate", !drive && "text-destructive")}>
                {drive ? (target?.name ?? "根目录") : "未连接该网盘"}
              </span>
              <Button
                variant="ghost"
                size="sm"
                disabled={!drive || running}
                onClick={() => setPickingKind(kind)}
              >
                选择目录
              </Button>
            </div>
          );
        })}
        {items.length > 0 && (
          <ul className="flex flex-col gap-1">
            {items.map((item, i) => (
              <li key={i} className="flex items-center gap-2 rounded-md border px-3 py-1.5 text-xs">
                <StatusDot status={item.status} />
                <span className="min-w-0 flex-1 truncate text-muted-foreground">{item.text}</span>
                <span className={cn("shrink-0 truncate", item.status === "failed" && "text-destructive")}>
                  {item.detail}
                </span>
              </li>
            ))}
          </ul>
        )}
        {pickingKind && driveFor(pickingKind) && (
          <TargetPicker
            drive={driveFor(pickingKind)!}
            onPicked={(fid, name, driveId) => {
              setTargets((prev) => new Map(prev).set(pickingKind, { driveId, fid, name }));
              setPickingKind(null);
            }}
            onClose={() => setPickingKind(null)}
          />
        )}
      </div>
    </ScrollArea>
  );
}

function StatusDot({ status }: { status: LinkStatus }) {
  const color =
    status === "ok"
      ? "bg-success"
      : status === "failed"
        ? "bg-destructive"
        : status === "working"
          ? "bg-primary animate-pulse"
          : status === "skipped"
            ? "bg-muted-foreground/50"
            : "bg-border";
  return <span className={cn("size-2 shrink-0 rounded-full", color)} aria-hidden />;
}

function TargetPicker({
  drive,
  onPicked,
  onClose,
}: {
  drive: DriveAccount;
  onPicked: (fid: string, name: string, driveId: string) => void;
  onClose: () => void;
}) {
  return (
    <FolderPickerDialog
      open
      onOpenChange={(open) => !open && onClose()}
      drive={drive}
      mode="save"
      files={[]}
      sourceFid=""
      onConfirm={async (target) => {
        onPicked(target.fid, `${drive.name}/${target.name}`, drive.id);
      }}
    />
  );
}
