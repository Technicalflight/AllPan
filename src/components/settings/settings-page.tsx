import type { ReactNode } from "react";
import { useTheme } from "next-themes";
import { FolderOpen } from "lucide-react";
import { open as pickFolder } from "@tauri-apps/plugin-dialog";
import { PageHeader } from "@/components/layout/page-header";
import { THEME_OPTIONS } from "@/components/layout/theme-toggle";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { RadioGroup, RadioGroupItem } from "@/components/ui/radio-group";
import { ScrollArea } from "@/components/ui/scroll-area";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Switch } from "@/components/ui/switch";
import { useAppState, useAppActions } from "@/store/app-store";
import { ACCENTS } from "@/lib/theme";
import { cn } from "@/lib/utils";
import type { AppSettings, CloseAction } from "@/types/drive";

const CLOSE_ACTION_ITEMS: { value: CloseAction; label: string }[] = [
  { value: "ask", label: "每次询问" },
  { value: "tray", label: "隐藏到托盘" },
  { value: "exit", label: "退出程序" },
];
const DENSITY_OPTIONS = [
  { value: "comfortable", label: "舒适" },
  { value: "compact", label: "紧凑" },
] as const;
const CONCURRENCY_ITEMS = [1, 2, 3, 4, 5].map((n) => ({ value: String(n), label: `${n} 个` }));
const CONNECTION_ITEMS = [1, 2, 4, 8, 16, 32].map((n) => ({ value: String(n), label: `${n} 个` }));
/** 单位 KB/s */
const SPEED_LIMIT_ITEMS = [
  { value: "0", label: "不限速" },
  { value: "512", label: "512 KB/s" },
  { value: "1024", label: "1 MB/s" },
  { value: "2048", label: "2 MB/s" },
  { value: "5120", label: "5 MB/s" },
  { value: "10240", label: "10 MB/s" },
  { value: "20480", label: "20 MB/s" },
  { value: "51200", label: "50 MB/s" },
];

export function SettingsPage() {
  const { settings } = useAppState();
  const { updateSettings } = useAppActions();
    const { theme = "system", setTheme } = useTheme();

  return (
    <>
      <PageHeader>
        <h1 className="text-sm font-medium">设置</h1>
      </PageHeader>
      <ScrollArea className="min-h-0 flex-1">
        <div className="mx-auto max-w-2xl space-y-7 px-6 py-8">
          <Section title="外观">
            <RadioGroup value={theme} onValueChange={(v) => setTheme(String(v))} className="grid-cols-3">
              {THEME_OPTIONS.map(({ value, label, icon: Icon }) => (
                <Label
                  key={value}
                  className="group/theme cursor-pointer flex-col items-start gap-3 rounded-lg border p-3 transition-colors hover:bg-muted/50 has-data-checked:border-primary/60 has-data-checked:bg-primary/6 has-data-checked:ring-1 has-data-checked:ring-primary/25"
                >
                  <div className="flex w-full items-center justify-between">
                    <Icon className="size-4 text-muted-foreground group-has-data-checked/theme:text-primary" />
                    <RadioGroupItem value={value} />
                  </div>
                  {label}
                </Label>
              ))}
            </RadioGroup>
            <Row label="主题色" description="贯穿按钮、选中态与高亮的品牌色">
              <div className="flex gap-2">
                {ACCENTS.map((accent) => (
                  <button
                    key={accent.id}
                    type="button"
                    title={accent.label}
                    aria-label={accent.label}
                    aria-pressed={settings.accent === accent.id}
                    className={cn(
                      "size-7 rounded-full transition-all hover:scale-110",
                      settings.accent === accent.id
                        ? "ring-2 ring-foreground/70 ring-offset-2 ring-offset-background"
                        : "ring-1 ring-black/10",
                    )}
                    style={{ background: accent.light }}
                    onClick={() => updateSettings({ accent: accent.id })}
                  />
                ))}
              </div>
            </Row>
            <Row label="界面密度" description="紧凑模式整体缩小字号，一屏显示更多内容">
              <RadioGroup
                value={settings.density}
                onValueChange={(v) => v && updateSettings({ density: v as AppSettings["density"] })}
                className="grid-cols-2"
              >
                {DENSITY_OPTIONS.map(({ value, label }) => (
                  <Label key={value} className="cursor-pointer justify-between rounded-lg border p-3 transition-colors hover:bg-muted/50 has-data-checked:border-primary/60 has-data-checked:bg-primary/6">
                    {label}
                    <RadioGroupItem value={value} />
                  </Label>
                ))}
              </RadioGroup>
            </Row>
          </Section>

          <Section title="传输">
            <Row
              label="事件推送"
              description="传输完成/失败时向该地址 POST JSON（wpush.cn、Server酱 等通知通道）；留空关闭"
            >
              <Input
                className="w-64 min-w-0"
                value={settings.webhookUrl}
                placeholder="https://wpush.cn/push/…"
                spellCheck={false}
                onChange={(e) => updateSettings({ webhookUrl: e.target.value })}
              />
            </Row>
            <Row label="默认下载目录" description="留空则使用系统下载目录">
              <div className="flex max-w-full gap-2">
                <Input
                  className="w-64 min-w-0"
                  value={settings.downloadDir}
                  placeholder="系统下载目录"
                  spellCheck={false}
                  onChange={(e) => updateSettings({ downloadDir: e.target.value })}
                />
                <Button
                  type="button"
                  variant="outline"
                  className="shrink-0"
                  onClick={() =>
                    void pickFolder({ directory: true, multiple: false }).then((picked) => {
                      if (typeof picked === "string") updateSettings({ downloadDir: picked });
                    })
                  }
                >
                  <FolderOpen />
                  选择
                </Button>
              </div>
            </Row>
            <Row label="同时传输任务数" description="超出的任务会排队等待">
              <Select
                items={CONCURRENCY_ITEMS}
                value={String(settings.maxConcurrent)}
                onValueChange={(v) => v && updateSettings({ maxConcurrent: Number(v) })}
              >
                <SelectTrigger className="w-28">
                  <SelectValue />
                </SelectTrigger>
                <SelectContent>
                  {CONCURRENCY_ITEMS.map((item) => (
                    <SelectItem key={item.value} value={item.value}>
                      {item.label}
                    </SelectItem>
                  ))}
                </SelectContent>
              </Select>
            </Row>
            <Row
              label="每个文件的下载连接数"
              description="大文件分成多段同时下载，通常连接越多越快；每段至少 8 MB，百度网盘最多 16 个"
            >
              <Select
                items={CONNECTION_ITEMS}
                value={String(settings.connections)}
                onValueChange={(v) => v && updateSettings({ connections: Number(v) })}
              >
                <SelectTrigger className="w-28">
                  <SelectValue />
                </SelectTrigger>
                <SelectContent>
                  {CONNECTION_ITEMS.map((item) => (
                    <SelectItem key={item.value} value={item.value}>
                      {item.label}
                    </SelectItem>
                  ))}
                </SelectContent>
              </Select>
            </Row>
            <Row label="下载限速" description="所有下载任务共用这个速度上限，修改后正在进行的下载立刻生效">
              <Select
                items={SPEED_LIMIT_ITEMS}
                value={String(settings.speedLimit)}
                onValueChange={(v) => v != null && updateSettings({ speedLimit: Number(v) })}
              >
                <SelectTrigger className="w-28">
                  <SelectValue />
                </SelectTrigger>
                <SelectContent>
                  {SPEED_LIMIT_ITEMS.map((item) => (
                    <SelectItem key={item.value} value={item.value}>
                      {item.label}
                    </SelectItem>
                  ))}
                </SelectContent>
              </Select>
            </Row>
            <Row
              label="限速时段"
              description="在指定时间段内改用更低的限速（如夜间挂机），其余时间用上面的基础限速"
            >
              <Switch
                checked={settings.speedWindow.enabled}
                onCheckedChange={(checked) => updateSettings({ speedWindow: { ...settings.speedWindow, enabled: checked } })}
              />
            </Row>
            {settings.speedWindow.enabled && (
              <>
                <Row label="时段开始" description="如 23:00">
                  <Input
                    className="w-28 text-center"
                    value={settings.speedWindow.start}
                    placeholder="23:00"
                    onChange={(e) =>
                      updateSettings({ speedWindow: { ...settings.speedWindow, start: e.target.value } })
                    }
                  />
                </Row>
                <Row label="时段结束" description="如 08:00（结束时间在开始之前表示跨午夜）">
                  <Input
                    className="w-28 text-center"
                    value={settings.speedWindow.end}
                    placeholder="08:00"
                    onChange={(e) =>
                      updateSettings({ speedWindow: { ...settings.speedWindow, end: e.target.value } })
                    }
                  />
                </Row>
                <Row label="时段内限速" description="时段内所有下载任务共用这个速度上限">
                  <Select
                    items={SPEED_LIMIT_ITEMS}
                    value={String(settings.speedWindow.kbPerSec)}
                    onValueChange={(v) =>
                      v != null && updateSettings({ speedWindow: { ...settings.speedWindow, kbPerSec: Number(v) } })
                    }
                  >
                    <SelectTrigger className="w-28">
                      <SelectValue />
                    </SelectTrigger>
                    <SelectContent>
                      {SPEED_LIMIT_ITEMS.map((item) => (
                        <SelectItem key={item.value} value={item.value}>
                          {item.label}
                        </SelectItem>
                      ))}
                    </SelectContent>
                  </Select>
                </Row>
              </>
            )}
            <Row label="完成通知" description="窗口不在前台时，传输完成或失败会弹出系统通知">
              <Switch checked={settings.notify} onCheckedChange={(checked) => updateSettings({ notify: checked })} />
            </Row>
            <Row label="剪贴板识别" description="复制了网盘链接或口令时弹出去转存引导">
              <Switch
                checked={settings.clipboardWatch}
                onCheckedChange={(checked) => updateSettings({ clipboardWatch: checked })}
              />
            </Row>
          </Section>

          <Section title="通用">
            <Row label="删除前确认" description="删除文件或文件夹前弹出确认对话框">
              <Switch
                checked={settings.confirmDelete}
                onCheckedChange={(checked) => updateSettings({ confirmDelete: checked })}
              />
            </Row>
            <Row label="关闭窗口时" description="隐藏到托盘后传输和集中盘继续在后台运行，单击托盘图标重新打开">
              <Select
                items={CLOSE_ACTION_ITEMS}
                value={settings.closeAction}
                onValueChange={(v) => v != null && updateSettings({ closeAction: v as CloseAction })}
              >
                <SelectTrigger className="w-32">
                  <SelectValue />
                </SelectTrigger>
                <SelectContent>
                  {CLOSE_ACTION_ITEMS.map((item) => (
                    <SelectItem key={item.value} value={item.value}>
                      {item.label}
                    </SelectItem>
                  ))}
                </SelectContent>
              </Select>
            </Row>
          </Section>

          <Section title="关于">
            <Row label="AllPan" description="统一网盘客户端 · Tauri 2 + React">
              <span className="rounded-full bg-muted px-2 py-0.5 text-xs font-medium text-muted-foreground tabular-nums">
                v0.1.0
              </span>
            </Row>
          </Section>
        </div>
      </ScrollArea>
    </>
  );
}

/** 一组设置放在同一张卡片里，行之间用分隔线 */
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
