import { useCallback, useEffect, useState } from "react";
import { Cookie, RefreshCw, ShieldCheck, TriangleAlert } from "lucide-react";
import { toast } from "sonner";
import { DriveIcon } from "@/components/common/file-icon";
import { Button } from "@/components/ui/button";
import { Checkbox } from "@/components/ui/checkbox";
import { Dialog, DialogClose, DialogContent, DialogDescription, DialogTitle } from "@/components/ui/dialog";
import { api, errorMessage, type BrowserImportScan } from "@/lib/api";
import { DRIVE_KINDS } from "@/lib/drive-kinds";
import { cn } from "@/lib/utils";
import { useAppState, useAppActions } from "@/store/app-store";

/** 导入原理：确认弹窗里逐条说明，点「继续导入」前必须展示 */
const PRINCIPLE: string[] = [
  "读取本机 Chrome / Edge 的 Cookies 数据库和网页数据（localStorage），按网盘域名找出已登录账号的登录凭据：百度网盘、115、夸克、UC、移动云盘、蓝奏云经典版走 Cookie，阿里云盘、迅雷取刷新令牌；其他网站的 Cookie 和浏览记录一概不读",
  "新版浏览器（127+）的应用级加密 Cookie：把浏览器配置复制到临时目录、以无头模式启动浏览器本体代为解密（无需管理员权限），临时副本读完立即删除，原目录只读不动",
  "全程只在本机完成，不上传任何数据；找到的账号先列出来，由你勾选后才写入凭据管理器",
];

/** 免责声明：确认弹窗里逐条说明；点「继续导入」即视为同意 */
const DISCLAIMER: string[] = [
  "效果与你手动粘贴 Cookie / 令牌相同：请只导入你本人的账号，导入后的账号安全由你自行负责，请勿用于他人账号或你无权使用的设备",
  "导入的凭据只保存到本机的系统凭据管理器（Windows 凭据管理器）；设备转交他人前，请先在 AllPan 中移除对应网盘账号",
  "凭据有效期取决于网盘：阿里云盘、迅雷导入的是网页端登录态，立即生效、到期自动续期；由于网页端的刷新令牌是轮换制（用过一次就作废），续期失败时需要重新打开对应网盘网页（阿里云盘 / pan.xunlei.com）让浏览器刷新登录态，再重新导入；夸克 / UC 的 Cookie 在使用中也会续期；百度、115、移动云盘、蓝奏云经典版过期后需在浏览器重新登录并再次导入；123 云盘网页版不落地凭据、光鸭云盘未存放在常见位置，暂不支持这样导入",
  "「关闭浏览器并重新扫描」会先温和关窗、超时后强制结束浏览器进程：未保存的网页内容会丢失，已打开的标签页下次打开浏览器时可恢复",
];

interface ImportResult {
  ok: string[];
  failed: string[];
}

export function BrowserImportDialog({ open, onOpenChange }: { open: boolean; onOpenChange: (open: boolean) => void }) {
  const state = useAppState();
  const { addDrive } = useAppActions();
  // 打开先看警告页，点确认后才开始扫描浏览器
  const [stage, setStage] = useState<"warning" | "scan">("warning");
  const [scan, setScan] = useState<BrowserImportScan | null>(null);
  const [loading, setLoading] = useState(false);
  const [loadError, setLoadError] = useState<string | null>(null);
  const [picked, setPicked] = useState<Set<number>>(new Set());
  const [importing, setImporting] = useState(false);
  const [closing, setClosing] = useState<string | null>(null);
  const [results, setResults] = useState<ImportResult | null>(null);

  // 每次扫描都重置勾选；标题栏的「重新扫描」和关闭浏览器后的自动重扫也走这里
  const runScan = useCallback(() => {
    setResults(null);
    setLoadError(null);
    setScan(null);
    setLoading(true);
    return api
      .browserImportScan()
      .then((s) => {
        setScan(s);
        setPicked(new Set(s.entries.map((_, i) => i)));
      })
      .catch((e: unknown) => setLoadError(errorMessage(e)))
      .finally(() => setLoading(false));
  }, []);

  useEffect(() => {
    if (open) {
      // 每次打开都从警告页开始，上次的扫描结果不保留
      setStage("warning");
      setScan(null);
      setLoadError(null);
      setResults(null);
      setPicked(new Set());
    }
  }, [open]);

  const toggle = (index: number) =>
    setPicked((prev) => {
      const next = new Set(prev);
      if (next.has(index)) next.delete(index);
      else next.add(index);
      return next;
    });

  async function closeBrowser(name: string) {
    setClosing(name);
    try {
      await api.browserImportCloseBrowser(name);
      toast.success(`${name} 已关闭`);
      await runScan();
    } catch (err) {
      toast.error(`关闭 ${name} 失败`, { description: errorMessage(err) });
    } finally {
      setClosing(null);
    }
  }

  async function importSelected() {
    if (!scan) return;
    setImporting(true);
    setResults(null);
    const ok: string[] = [];
    const failed: string[] = [];
    const taken = new Set(state.drives.map((d) => d.name));
    for (const [index, entry] of scan.entries.entries()) {
      if (!picked.has(index)) continue;
      const label = DRIVE_KINDS[entry.kind].label;
      const base = `${label}（${entry.browser}·${entry.profile}）`;
      let name = base;
      for (let n = 2; taken.has(name); n++) name = `${base} ${n}`;
      try {
        const drive = await addDrive({ kind: entry.kind, name, credentials: entry.credentials });
        taken.add(drive.name);
        ok.push(drive.name);
      } catch (err) {
        failed.push(`${label}（${entry.browser}·${entry.profile}）：${errorMessage(err)}`);
      }
    }
    setImporting(false);
    setResults({ ok, failed });
    if (ok.length > 0) toast.success(`已导入 ${ok.length} 个网盘账号`);
    if (failed.length > 0) toast.error(`${failed.length} 个导入失败`, { description: failed[0] });
  }

  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent className="grid gap-0 overflow-hidden p-0 sm:max-w-xl">
        <div className="space-y-1 border-b px-6 py-4 pr-12">
          <DialogTitle className="flex items-center gap-2">
            {stage === "warning" ? (
              <TriangleAlert className="size-4 text-amber-600" />
            ) : (
              <Cookie className="size-4" />
            )}
            从浏览器导入
          </DialogTitle>
          <DialogDescription className="text-xs">
            {stage === "warning"
              ? "导入前请先了解工作原理，并阅读安全说明与免责声明"
              : "勾选要导入的账号；凭据只保存在本机的系统凭据管理器"}
          </DialogDescription>
        </div>

        {stage === "warning" ? (
          <>
            <div className="grid gap-4 px-6 py-4">
              <div className="grid gap-1.5">
                <p className="flex items-center gap-1.5 text-xs font-medium">
                  <TriangleAlert className="size-3.5 text-amber-600" />
                  导入原理
                </p>
                <ul className="grid gap-1 text-xs leading-relaxed text-muted-foreground">
                  {PRINCIPLE.map((line) => (
                    <li key={line} className="flex items-start gap-1.5">
                      <span aria-hidden className="mt-1.5 size-1 shrink-0 rounded-full bg-muted-foreground/60" />
                      {line}
                    </li>
                  ))}
                </ul>
              </div>
              <div className="grid gap-1.5">
                <p className="flex items-center gap-1.5 text-xs font-medium">
                  <ShieldCheck className="size-3.5 text-emerald-600" />
                  安全说明与免责声明
                </p>
                <ul className="grid gap-1 text-xs leading-relaxed text-muted-foreground">
                  {DISCLAIMER.map((line) => (
                    <li key={line} className="flex items-start gap-1.5">
                      <span aria-hidden className="mt-1.5 size-1 shrink-0 rounded-full bg-muted-foreground/60" />
                      {line}
                    </li>
                  ))}
                </ul>
              </div>
              <p className="text-xs text-muted-foreground/70">
                点击「继续导入」即表示你已阅读并同意以上全部说明。
              </p>
            </div>
            <div className="flex justify-end gap-2 border-t bg-muted/20 px-6 py-3">
              <Button type="button" variant="outline" onClick={() => onOpenChange(false)}>
                取消
              </Button>
              <Button onClick={() => { setStage("scan"); void runScan(); }}>继续导入</Button>
            </div>
          </>
        ) : (
          <>
            <div className="grid min-h-0 max-h-[60vh] content-start gap-4 overflow-y-auto px-6 py-4">
              {loading && (
                <div className="grid gap-1 py-8 text-center">
                  <p className="flex items-center justify-center gap-2 text-sm text-muted-foreground">
                    <RefreshCw className="size-4 animate-spin" />
                    正在读取浏览器…
                  </p>
                  <p className="text-xs text-muted-foreground/70">新版加密的 Cookie 需要无头启动浏览器代为解密，可能需要几秒</p>
                </div>
              )}

              {loadError && (
                <div className="grid gap-3 py-6 text-center">
                  <p role="alert" className="text-sm text-destructive">
                    {loadError}
                  </p>
                  <Button variant="outline" className="mx-auto" onClick={() => onOpenChange(false)}>
                    关闭
                  </Button>
                </div>
              )}

              {scan && (
                <>
                  {scan.busy.length > 0 && (
                    <div className="grid gap-2.5 rounded-md border border-amber-500/30 bg-amber-500/8 p-3 text-xs">
                      {scan.busy.map((name) => (
                        <div key={name} className="grid gap-1.5">
                          <p className="flex items-start gap-1.5 text-muted-foreground">
                            <TriangleAlert className="mt-0.5 size-3 shrink-0 text-amber-600" />
                            <span>{name} 正在运行，Cookie 数据库被独占锁定。关闭 {name} 后重新扫描即可自动导入。</span>
                          </p>
                          <div className="flex items-start gap-2">
                            <Button
                              variant="outline"
                              size="sm"
                              disabled={closing !== null || loading || importing}
                              onClick={() => void closeBrowser(name)}
                            >
                              {closing === name ? (
                                <>
                                  <RefreshCw className="animate-spin" />
                                  正在关闭…
                                </>
                              ) : (
                                `关闭 ${name} 并重新扫描`
                              )}
                            </Button>
                            <p className="min-w-0 flex-1 leading-relaxed text-muted-foreground/80">
                              先温和退出，约 5 秒后仍在运行才会强制结束；浏览器里未保存的内容（如正在填写的表单）会丢失，已打开的标签页在下次打开时可以恢复
                            </p>
                          </div>
                        </div>
                      ))}
                    </div>
                  )}

              {scan.entries.length === 0 ? (
                <p className="py-8 text-center text-sm text-muted-foreground">
                  没有在浏览器里找到可导入的网盘账号。
                  <br />
                  目前支持：百度网盘、115、夸克、UC、移动云盘、阿里云盘、迅雷、蓝奏云经典版。
                </p>
              ) : (
                    <div className="grid gap-0.5" role="list" aria-label="找到的网盘账号">
                      {scan.entries.map((entry, index) => {
                        const checked = picked.has(index);
                        return (
                          <label
                            key={`${entry.browser}-${entry.profile}-${entry.kind}`}
                            role="listitem"
                            className={cn(
                              "flex cursor-pointer items-center gap-3 rounded-md px-2.5 py-2 transition-colors outline-none",
                              "hover:bg-background/60 focus-visible:ring-3 focus-visible:ring-ring/50",
                              checked && "bg-background shadow-sm ring-1 ring-border",
                            )}
                          >
                        <Checkbox checked={checked} onCheckedChange={() => toggle(index)} />
                        <DriveIcon kind={entry.kind} className="size-7" />
                        <span className="grid min-w-0 flex-1 gap-0.5">
                          <span className={cn("truncate text-sm", checked && "font-medium")}>
                            {DRIVE_KINDS[entry.kind].label}
                          </span>
                          <span className="truncate text-xs text-muted-foreground">
                            {entry.browser} · {entry.profile} ·{" "}
                            {entry.source === "token" ? "网页登录令牌" : `${entry.names.length} 条 Cookie`}
                          </span>
                          <span
                            className="truncate font-mono text-[11px] text-muted-foreground"
                            title={entry.source === "token" ? undefined : entry.names.join("；")}
                          >
                            {entry.source === "token"
                              ? "刷新令牌 · 使用中自动续期"
                              : entry.names.join("；")}
                          </span>
                        </span>
                        {entry.source === "token" && (
                          <span className="shrink-0 rounded-full bg-sky-500/12 px-2 py-0.5 text-[11px] text-sky-600">令牌</span>
                        )}
                        {entry.undecryptable > 0 && (
                          <span className="shrink-0 rounded-full bg-amber-500/12 px-2 py-0.5 text-[11px] text-amber-600">
                            {entry.undecryptable} 条无法解密
                          </span>
                        )}
                          </label>
                        );
                      })}
                    </div>
                  )}

                  {results && (
                    <div className="grid gap-1 rounded-md border p-3 text-xs leading-relaxed">
                      {results.ok.length > 0 && (
                        <p className="text-emerald-600">已导入 {results.ok.length} 个：{results.ok.join("、")}</p>
                      )}
                      {results.failed.length > 0 && (
                        <div className="grid gap-0.5 text-destructive">
                          {results.failed.map((line) => (
                            <p key={line}>{line}</p>
                          ))}
                        </div>
                      )}
                    </div>
                  )}

                  {/* 跳过 / 重复的说明降为灰色小字，放在可导入条目的下面，不占警示位 */}
                  {scan.notes.length > 0 && (
                    <div className="grid gap-1 border-t pt-3 text-[11px] leading-relaxed text-muted-foreground/70">
                      {scan.notes.map((note) => (
                        <p key={note} className="flex items-start gap-1.5">
                          <span aria-hidden className="mt-[5px] size-1 shrink-0 rounded-full bg-muted-foreground/40" />
                          {note}
                        </p>
                      ))}
                    </div>
                  )}
                </>
              )}
            </div>

            <div className="flex items-center justify-between gap-2 border-t bg-muted/20 px-6 py-3">
              <Button
                variant="ghost"
                size="sm"
                disabled={loading || importing || closing !== null}
                onClick={() => void runScan()}
              >
                <RefreshCw className={cn(loading && "animate-spin")} />
                重新扫描
              </Button>
              <div className="flex gap-2">
                <DialogClose render={<Button type="button" variant="outline" />}>关闭</DialogClose>
                <Button
                  disabled={importing || !scan || picked.size === 0}
                  onClick={() => void importSelected()}
                >
                  {importing ? (
                    <>
                      <RefreshCw className="animate-spin" />
                      正在导入…
                    </>
                  ) : (
                    `导入所选（${picked.size}）`
                  )}
                </Button>
              </div>
            </div>
          </>
        )}
      </DialogContent>
    </Dialog>
  );
}
