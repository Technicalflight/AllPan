import { useEffect, useState, type ReactNode } from "react";
import { ArrowDown, ArrowUp, Copy, Play, RefreshCw, Save, Square } from "lucide-react";
import { toast } from "sonner";
import { DriveIcon } from "@/components/common/file-icon";
import { PageHeader } from "@/components/layout/page-header";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Checkbox } from "@/components/ui/checkbox";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { RadioGroup, RadioGroupItem } from "@/components/ui/radio-group";
import { ScrollArea } from "@/components/ui/scroll-area";
import { SecretInput } from "@/components/ui/secret-input";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Switch } from "@/components/ui/switch";
import {
  api,
  errorMessage,
  type HubConfig,
  type HubKeys,
  type HubMember,
  type HubRole,
  type HubStatus,
  type HubStrategy,
} from "@/lib/api";
import { formatSize } from "@/lib/format";
import { cn } from "@/lib/utils";
import { useAppStore } from "@/store/app-store";
import type { DriveAccount } from "@/types/drive";

const BIND_ITEMS = [
  { value: "0.0.0.0", label: "局域网（0.0.0.0）" },
  { value: "127.0.0.1", label: "仅本机（127.0.0.1）" },
];

const STRATEGIES: { value: HubStrategy; label: string; description: string }[] = [
  { value: "mostFree", label: "剩余空间最多优先", description: "每次写到剩余空间最大的网盘，用量最均匀" },
  { value: "roundRobin", label: "轮询", description: "按成员顺序轮流写入" },
  { value: "weighted", label: "按权重", description: "按权重比例随机分配，权重 0 的不参与" },
  { value: "primary", label: "主盘优先", description: "先写排在最前的网盘，写不进去再依次换" },
];

/** 按配置里的顺序排成员；没在配置里的网盘接在后面，默认不勾选 */
function orderedMembers(config: HubConfig, drives: DriveAccount[]): HubMember[] {
  const known = config.members.filter((m) => drives.some((d) => d.id === m.driveId));
  const extra = drives
    .filter((d) => !known.some((m) => m.driveId === d.id))
    .map((d) => ({ driveId: d.id, enabled: false, alias: "", weight: 1 }));
  return [...known, ...extra];
}

function copy(text: string, what: string) {
  navigator.clipboard.writeText(text).then(
    () => toast.success(`已复制${what}`),
    (e: unknown) => toast.error("复制失败", { description: errorMessage(e) }),
  );
}

export function HubPage() {
  const { state } = useAppStore();
  const [saved, setSaved] = useState<HubConfig | null>(null);
  const [draft, setDraft] = useState<HubConfig | null>(null);
  const [status, setStatus] = useState<HubStatus | null>(null);
  const [keys, setKeys] = useState<HubKeys | null>(null);
  const [busy, setBusy] = useState(false);

  useEffect(() => {
    Promise.all([api.hubConfig(), api.hubStatus(), api.hubKeys()]).then(
      ([config, current, stored]) => {
        setSaved(config);
        setDraft(config);
        setStatus(current);
        setKeys(stored);
      },
      (e: unknown) => toast.error("读取集中盘配置失败", { description: errorMessage(e) }),
    );
  }, []);

  if (!draft || !saved || !keys) {
    return (
      <PageHeader>
        <h1 className="text-sm font-medium">集中盘</h1>
      </PageHeader>
    );
  }

  const members = orderedMembers(draft, state.drives);
  const dirty = JSON.stringify({ ...draft, members }) !== JSON.stringify({ ...saved, members: orderedMembers(saved, state.drives) });
  const running = status?.running ?? false;
  const included = members.filter((m) => draft.includeAll || m.enabled);
  // 有局域网地址时用它（排在最后），示例里给别的设备用
  const urls = status?.urls ?? [];
  const base = urls.length > 0 ? urls[urls.length - 1] : `http://127.0.0.1:${draft.port}`;

  const update = (patch: Partial<HubConfig>) => setDraft({ ...draft, members, ...patch });
  const updateMember = (driveId: string, patch: Partial<HubMember>) =>
    update({ members: members.map((m) => (m.driveId === driveId ? { ...m, ...patch } : m)) });
  const moveMember = (index: number, delta: number) => {
    const next = [...members];
    const [item] = next.splice(index, 1);
    next.splice(index + delta, 0, item);
    update({ members: next });
  };

  /** 出错时提示并返回 false */
  const run = async (task: () => Promise<void>, failure: string) => {
    setBusy(true);
    try {
      await task();
      return true;
    } catch (e) {
      toast.error(failure, { description: errorMessage(e) });
      return false;
    } finally {
      setBusy(false);
    }
  };

  const save = () =>
    run(async () => {
      const next = await api.hubSave({ ...draft, members });
      setSaved(next);
      setDraft(next);
      setStatus(await api.hubStatus());
    }, "保存失败");

  const start = async () => {
    if (dirty && !(await save())) return;
    await run(async () => {
      setStatus(await api.hubStart());
      toast.success("集中盘已启动");
    }, "启动失败");
    // 启动失败时后端会记下原因，刷新一下状态好显示出来
    setStatus(await api.hubStatus().catch(() => status));
  };

  const stop = () =>
    run(async () => {
      setStatus(await api.hubStop());
      toast.success("集中盘已停止");
    }, "停止失败");

  const resetKey = (role: HubRole) =>
    run(async () => {
      setKeys(await api.hubResetKey(role));
      toast.success(role === "admin" ? "已生成新的管理员密钥" : "已生成新的只读密钥", {
        description: "旧密钥立即失效，用它连接的客户端需要换成新的",
      });
    }, "重新生成失败");

  const keyRow = (role: HubRole, label: string, description: string) => {
    const value = role === "admin" ? keys.adminKey : keys.readerKey;
    return (
      <Row label={label} description={description}>
        <div className="flex gap-2">
          <SecretInput secret readOnly className="w-56 font-mono text-xs" value={value} />
          <Button size="icon" variant="outline" aria-label={`复制${label}`} onClick={() => copy(value, label)}>
            <Copy />
          </Button>
          <Button
            size="icon"
            variant="outline"
            aria-label={`重新生成${label}`}
            disabled={busy}
            onClick={() => void resetKey(role)}
          >
            <RefreshCw />
          </Button>
        </div>
      </Row>
    );
  };

  return (
    <>
      <PageHeader
        actions={
          <>
            <Button size="sm" variant="outline" disabled={!dirty || busy} onClick={() => void save()}>
              <Save />
              保存
            </Button>
            {running ? (
              <Button size="sm" variant="outline" disabled={busy} onClick={() => void stop()}>
                <Square />
                停止服务
              </Button>
            ) : (
              <Button size="sm" disabled={busy || included.length === 0} onClick={() => void start()}>
                <Play />
                {dirty ? "保存并启动" : "启动服务"}
              </Button>
            )}
          </>
        }
      >
        <h1 className="text-sm font-medium">集中盘</h1>
        <Badge
          className={cn(
            "ml-2",
            running ? "bg-emerald-500/12 text-emerald-600 dark:text-emerald-400" : "bg-muted text-muted-foreground",
          )}
        >
          {running ? "运行中" : "未启动"}
        </Badge>
      </PageHeader>
      <ScrollArea className="min-h-0 flex-1">
        <div className="mx-auto max-w-3xl space-y-7 px-6 py-8">
          <p className="px-1 text-xs leading-relaxed text-muted-foreground">
            把选中的网盘合成一个盘，通过 REST 接口和 WebDAV 对外提供。根目录下每个网盘一个文件夹；往根目录直接上传文件时，按下面的负载均衡策略自动挑选网盘，写不进去就换下一个。
          </p>

          {status?.error && (
            <p className="rounded-lg border border-destructive/30 bg-destructive/6 px-4 py-3 text-sm text-destructive">
              {status.error}
            </p>
          )}

          <Section title="服务">
            {running && (
              <Row label="访问地址" description="WebDAV 客户端的用户名随便填，密码填访问密钥">
                <div className="grid gap-1.5">
                  {status?.urls.map((url) => (
                    <div key={url} className="flex items-center gap-2">
                      <code className="rounded bg-muted px-2 py-1 font-mono text-xs">{url}/dav</code>
                      <Button size="icon-sm" variant="ghost" aria-label="复制 WebDAV 地址" onClick={() => copy(`${url}/dav`, " WebDAV 地址")}>
                        <Copy />
                      </Button>
                    </div>
                  ))}
                </div>
              </Row>
            )}
            <Row label="监听地址" description="局域网模式下同一网络的手机、电视、NAS 都能访问，请保管好访问密钥">
              <Select items={BIND_ITEMS} value={draft.bind} onValueChange={(v) => v && update({ bind: String(v) })}>
                <SelectTrigger className="w-48">
                  <SelectValue />
                </SelectTrigger>
                <SelectContent>
                  {BIND_ITEMS.map((item) => (
                    <SelectItem key={item.value} value={item.value}>
                      {item.label}
                    </SelectItem>
                  ))}
                </SelectContent>
              </Select>
            </Row>
            <Row label="端口" description="运行中修改端口，保存后会自动重启服务">
              <Input
                className="w-28 tabular-nums"
                inputMode="numeric"
                value={String(draft.port)}
                onChange={(e) => {
                  const port = Number(e.target.value.replace(/\D/g, ""));
                  update({ port: Math.min(65535, port) });
                }}
              />
            </Row>
            {keyRow(
              "admin",
              "管理员密钥",
              "全部权限：浏览、下载、上传、新建、重命名、移动、复制、删除、生成分享链接。只给自己用，不要外传",
            )}
            <Row label="允许只读访问" description="开启后可以把只读密钥给别人：只能浏览和下载，任何修改都会被拒绝">
              <Switch checked={draft.readerEnabled} onCheckedChange={(checked) => update({ readerEnabled: checked })} />
            </Row>
            {draft.readerEnabled && keyRow("reader", "只读密钥", "只能浏览文件夹、查看文件信息和下载")}
            <Row
              label="WebDAV / 浏览器登录"
              description="浏览器打开 /dav 或挂载 WebDAV 时会弹出登录框：用户名随便填（例如 allpan），密码填上面的管理员密钥或只读密钥；REST 接口用请求头 Authorization: Bearer 密钥"
            >
              <div className="grid gap-1.5 text-xs">
                <div className="flex items-center gap-2">
                  <span className="w-12 text-muted-foreground">用户名</span>
                  <code className="rounded bg-muted px-2 py-1 font-mono">allpan</code>
                  <Button size="icon-sm" variant="ghost" aria-label="复制用户名" onClick={() => copy("allpan", "用户名")}>
                    <Copy />
                  </Button>
                </div>
                <div className="flex items-center gap-2">
                  <span className="w-12 text-muted-foreground">密码</span>
                  <span>管理员密钥或只读密钥</span>
                </div>
              </div>
            </Row>
            <Row label="随应用启动" description="打开 AllPan 时自动启动集中盘服务">
              <Switch checked={draft.autoStart} onCheckedChange={(checked) => update({ autoStart: checked })} />
            </Row>
          </Section>

          <Section title="负载均衡（往根目录上传时）">
            <RadioGroup
              value={draft.strategy}
              onValueChange={(v) => update({ strategy: v as HubStrategy })}
              className="grid-cols-2"
            >
              {STRATEGIES.map(({ value, label, description }) => (
                <Label
                  key={value}
                  className="cursor-pointer items-start gap-3 rounded-lg border p-3 transition-colors hover:bg-muted/50 has-data-checked:border-primary/60 has-data-checked:bg-primary/6 has-data-checked:ring-1 has-data-checked:ring-primary/25"
                >
                  <RadioGroupItem value={value} className="mt-0.5" />
                  <span className="grid gap-1">
                    <span className="text-sm font-medium">{label}</span>
                    <span className="text-xs font-normal leading-relaxed text-muted-foreground">{description}</span>
                  </span>
                </Label>
              ))}
            </RadioGroup>
          </Section>

          <Section title="成员网盘">
            <Row label="包含所有已登录网盘" description="之后新添加的网盘也会自动加入；关掉后可以自己勾选">
              <Switch checked={draft.includeAll} onCheckedChange={(checked) => update({ includeAll: checked })} />
            </Row>
            {members.length === 0 && <p className="px-4 py-6 text-center text-sm text-muted-foreground">还没有登录任何网盘</p>}
            {members.map((member, index) => {
              const drive = state.drives.find((d) => d.id === member.driveId);
              if (!drive) return null;
              const active = draft.includeAll || member.enabled;
              return (
                <div key={member.driveId} className={cn("flex flex-wrap items-center gap-3 px-4 py-3", !active && "opacity-60")}>
                  <Checkbox
                    aria-label={`加入「${drive.name}」`}
                    checked={active}
                    disabled={draft.includeAll}
                    onCheckedChange={(checked) => updateMember(member.driveId, { enabled: checked })}
                  />
                  <DriveIcon kind={drive.kind} className="size-6" />
                  <div className="grid min-w-32 flex-1 leading-tight">
                    <span className="truncate text-sm font-medium">{drive.name}</span>
                    <span className="text-[11px] text-muted-foreground tabular-nums">
                      {drive.total > 0 ? `剩余 ${formatSize(Math.max(0, drive.total - drive.used))} / ${formatSize(drive.total)}` : "容量未知"}
                    </span>
                  </div>
                  <Input
                    className="w-40"
                    placeholder={drive.name}
                    aria-label="根目录里的文件夹名"
                    value={member.alias}
                    onChange={(e) => updateMember(member.driveId, { alias: e.target.value })}
                  />
                  {draft.strategy === "weighted" && (
                    <Input
                      className="w-16 tabular-nums"
                      inputMode="numeric"
                      aria-label="权重"
                      title="权重（0 到 100）"
                      value={String(member.weight)}
                      onChange={(e) =>
                        updateMember(member.driveId, { weight: Math.min(100, Number(e.target.value.replace(/\D/g, ""))) })
                      }
                    />
                  )}
                  <div className="flex">
                    <Button size="icon-sm" variant="ghost" aria-label="上移" disabled={index === 0} onClick={() => moveMember(index, -1)}>
                      <ArrowUp />
                    </Button>
                    <Button
                      size="icon-sm"
                      variant="ghost"
                      aria-label="下移"
                      disabled={index === members.length - 1}
                      onClick={() => moveMember(index, 1)}
                    >
                      <ArrowDown />
                    </Button>
                  </div>
                </div>
              );
            })}
          </Section>

          <Section title="接口">
            <ApiDoc base={base} />
          </Section>
        </div>
      </ScrollArea>
    </>
  );
}

const ENDPOINTS: [string, string, string][] = [
  ["GET", "/api/me", "当前密钥的权限（admin 或 reader）"],
  ["GET", "/api/drives", "成员网盘、容量和当前策略"],
  ["GET", "/api/fs/list?path=/阿里云盘/电影", "列出文件夹"],
  ["GET", "/api/fs/get?path=…", "文件或文件夹信息"],
  ["POST", "/api/fs/mkdir  {path, existOk}", "新建文件夹"],
  ["POST", "/api/fs/rename  {path, name}", "重命名"],
  ["POST", "/api/fs/move  {paths, dst}", "移动（同一网盘内）"],
  ["POST", "/api/fs/copy  {paths, dst}", "复制（同一网盘内）"],
  ["POST", "/api/fs/delete  {paths}", "删除（进网盘回收站）"],
  ["POST", "/api/fs/share  {paths, expireDays, password}", "用网盘自己的分享功能生成链接（同一网盘内）"],
  ["PUT", "/api/fs/upload?path=/a.txt&overwrite=true", "上传，请求体是文件内容；放在根目录时自动挑网盘"],
  ["GET", "/api/fs/download?path=…", "下载，支持 Range，可直接给播放器"],
  ["GET", "/api/fs/link?path=…", "网盘临时直链（需要账号 Cookie 的网盘只能走下载）"],
  ["*", "/dav/", "WebDAV，可挂载到 rclone、RaiDrive、播放器、资源管理器"],
];

function ApiDoc({ base }: { base: string }) {
  const example = `curl -H "Authorization: Bearer 你的密钥" "${base}/api/fs/list?path=/"`;
  return (
    <div className="space-y-3 px-4 py-3.5">
      <div className="overflow-hidden rounded-lg border">
        {ENDPOINTS.map(([method, path, note]) => (
          <div key={path} className="flex flex-wrap items-baseline gap-x-3 gap-y-0.5 border-b px-3 py-2 last:border-b-0">
            <span className="w-11 shrink-0 font-mono text-[11px] font-semibold text-primary">{method}</span>
            <code className="min-w-0 flex-1 font-mono text-xs break-all">{path}</code>
            <span className="text-xs text-muted-foreground">{note}</span>
          </div>
        ))}
      </div>
      <p className="text-xs leading-relaxed text-muted-foreground">
        成功返回 {"{ code: 200, data }"}，失败返回 {"{ code, message }"}。密钥也可以放在查询参数 key 里，方便直接给播放器一个链接。只读密钥只能调用 GET 接口（me、drives、list、get、download、link）和 WebDAV 的浏览、下载，其余一律返回 403。
      </p>
      <div className="flex items-start gap-2">
        <code className="min-w-0 flex-1 rounded bg-muted px-2 py-1.5 font-mono text-xs break-all">{example}</code>
        <Button size="icon-sm" variant="ghost" aria-label="复制示例" onClick={() => copy(example, "示例")}>
          <Copy />
        </Button>
      </div>
    </div>
  );
}

function Section({ title, children }: { title: string; children: ReactNode }) {
  return (
    <section className="space-y-2.5">
      <h2 className="px-1 text-xs font-semibold tracking-wide text-muted-foreground">{title}</h2>
      <div className="divide-y overflow-hidden rounded-xl border bg-card shadow-(--shadow-soft) [&>[role=radiogroup]]:p-3">
        {children}
      </div>
    </section>
  );
}

function Row({ label, description, children }: { label: string; description?: string; children: ReactNode }) {
  return (
    <div className="flex flex-wrap items-center justify-between gap-x-6 gap-y-3 px-4 py-3.5">
      <div className="min-w-48 flex-1 space-y-1">
        <p className="text-sm font-medium">{label}</p>
        {description && <p className="text-xs leading-relaxed text-muted-foreground">{description}</p>}
      </div>
      <div className="flex max-w-full shrink-0">{children}</div>
    </div>
  );
}
