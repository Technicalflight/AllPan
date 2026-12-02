import { useId, useRef, useState, type FormEvent, type KeyboardEvent } from "react";
import { toast } from "sonner";
import { Cookie } from "lucide-react";
import { DriveIcon } from "@/components/common/file-icon";
import { BrowserImportDialog } from "@/components/dialogs/browser-import-dialog";
import { OAuthLogin } from "@/components/dialogs/oauth-login";
import { QrLogin } from "@/components/dialogs/qr-login";
import { SmsLogin } from "@/components/dialogs/sms-login";
import { Button } from "@/components/ui/button";
import { Dialog, DialogClose, DialogContent, DialogDescription, DialogTitle } from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { SecretInput } from "@/components/ui/secret-input";
import { Tabs, TabsList, TabsTrigger } from "@/components/ui/tabs";
import { ApiError, errorMessage } from "@/lib/api";
import { DRIVE_KINDS, DRIVE_KIND_LIST, type DriveKindMeta } from "@/lib/drive-kinds";
import { cn } from "@/lib/utils";
import { useAppState, useAppActions } from "@/store/app-store";
import type { DriveAccount, DriveKind } from "@/types/drive";

/** 支持扫码登录的网盘，默认展示扫码 */
const QR_KINDS: ReadonlySet<DriveKind> = new Set(["alipan", "pan115", "baidu", "quark", "uc", "pan123", "tianyi", "xunlei"]);

/** 支持短信验证码登录的网盘 */
const SMS_KINDS: ReadonlySet<DriveKind> = new Set(["xunlei", "guangya", "pan123", "tianyi"]);

/** 走浏览器 OAuth 授权登录的网盘 */
const OAUTH_KINDS: ReadonlySet<DriveKind> = new Set(["onedrive", "gdrive", "dropbox", "box", "baiduopen"]);

/** 本地磁盘后端不支持添加，不放进选择列表 */
const PICKABLE_KINDS = DRIVE_KIND_LIST.filter((m) => m.kind !== "local");

/** 列表里的登录方式提示，帮用户提前知道要准备什么 */
function loginHint(meta: DriveKindMeta): string {
  const ways: string[] = [];
  // 需要代理的网盘在列表里就标注出来，用户点进去之前心里有数
  if (OAUTH_KINDS.has(meta.kind)) ways.push(meta.needsProxy ? "授权登录（需代理）" : "授权登录");
  if (QR_KINDS.has(meta.kind)) ways.push("扫码");
  if (SMS_KINDS.has(meta.kind)) ways.push("短信");
  if (meta.kind === "webdav") ways.push("自定义服务器");
  else if (meta.fields.some((f) => f.key === "password")) ways.push("账号密码");
  else if (meta.fields[0]) ways.push(meta.fields[0].label);
  return ways.join(" · ");
}

type LoginMode = "oauth" | "qr" | "sms" | "manual";

interface AddDriveDialogProps {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  onAdded: (drive: DriveAccount) => void;
}

export function AddDriveDialog({ open, onOpenChange, onAdded }: AddDriveDialogProps) {
  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent className="h-[min(600px,88vh)] gap-0 overflow-hidden p-0 sm:max-w-3xl">
        <AddDriveForm
          onDone={(drive) => {
            onOpenChange(false);
            onAdded(drive);
          }}
        />
      </DialogContent>
    </Dialog>
  );
}

/** 左侧的网盘列表，行为同单选组（上下方向键切换） */
function KindList({
  labelledBy,
  value,
  disabled,
  onChange,
}: {
  labelledBy: string;
  value: DriveKind;
  disabled: boolean;
  onChange: (kind: DriveKind) => void;
}) {
  const refs = useRef<(HTMLButtonElement | null)[]>([]);

  function onKeyDown(e: KeyboardEvent, index: number) {
    const last = PICKABLE_KINDS.length - 1;
    const next = { ArrowDown: index + 1, ArrowUp: index - 1, Home: 0, End: last }[e.key];
    if (next === undefined || next < 0 || next > last) return;
    e.preventDefault();
    onChange(PICKABLE_KINDS[next].kind);
    refs.current[next]?.focus();
  }

  return (
    <div role="radiogroup" aria-labelledby={labelledBy} className="grid gap-0.5">
      {PICKABLE_KINDS.map((meta, index) => {
        const selected = meta.kind === value;
        return (
          <button
            key={meta.kind}
            ref={(el) => {
              refs.current[index] = el;
            }}
            type="button"
            role="radio"
            aria-checked={selected}
            disabled={disabled}
            tabIndex={selected ? 0 : -1}
            onClick={() => !selected && onChange(meta.kind)}
            onKeyDown={(e) => onKeyDown(e, index)}
            className={cn(
              "flex w-full items-center gap-3 rounded-md px-2.5 py-2 text-left transition-colors outline-none",
              "focus-visible:ring-3 focus-visible:ring-ring/50 disabled:pointer-events-none disabled:opacity-60",
              selected ? "bg-background shadow-sm ring-1 ring-border" : "hover:bg-background/60",
            )}
          >
            <DriveIcon kind={meta.kind} className="size-7" />
            <span className="grid min-w-0 flex-1 gap-0.5">
              <span className={cn("truncate text-sm", selected && "font-medium")}>{meta.label}</span>
              <span className="truncate text-xs text-muted-foreground">{loginHint(meta)}</span>
            </span>
          </button>
        );
      })}
    </div>
  );
}

function AddDriveForm({ onDone }: { onDone: (drive: DriveAccount) => void }) {
  const state = useAppState();
  const { addDrive } = useAppActions();
  const id = useId();
  const [kind, setKind] = useState<DriveKind>("alipan");
  const [mode, setMode] = useState<LoginMode>("qr"); // changeKind 会按网盘改默认页
  const [name, setName] = useState("");
  const [values, setValues] = useState<Record<string, string>>({});
  const [errors, setErrors] = useState<Record<string, string>>({});
  // 后端登录失败的原因，显示在表单底部
  const [submitError, setSubmitError] = useState<string | null>(null);
  const [submitting, setSubmitting] = useState(false);
  // 密码登录被要求短信验证后，带到验证码登录的手机号和提示
  const [smsPrefill, setSmsPrefill] = useState<{ mobile: string; notice: string } | null>(null);
  // 从浏览器一键导入的对话框
  const [importOpen, setImportOpen] = useState(false);
  const meta = DRIVE_KINDS[kind];
  const qr = mode === "qr" && QR_KINDS.has(kind);

  function changeKind(next: DriveKind) {
    setKind(next);
    setMode(OAUTH_KINDS.has(next) ? "oauth" : QR_KINDS.has(next) ? "qr" : SMS_KINDS.has(next) ? "sms" : "manual");
    setValues({});
    setErrors({});
    setSubmitError(null);
    setSmsPrefill(null);
  }

  function defaultName(): string {
    const taken = new Set(state.drives.map((d) => d.name));
    if (!taken.has(meta.label)) return meta.label;
    let i = 2;
    while (taken.has(`${meta.label} ${i}`)) i++;
    return `${meta.label} ${i}`;
  }

  const trimmedName = name.trim();
  const nameError = trimmedName && state.drives.some((d) => d.name === trimmedName) ? "已存在同名网盘" : null;

  async function submit(e: FormEvent) {
    e.preventDefault();
    if (submitting || mode !== "manual") return;
    const nextErrors: Record<string, string> = {};
    for (const field of meta.fields) {
      // optional 字段留空合法（如 OneDrive 区域、139 的 Cookie 备选），空值也不进凭据
      if (!field.optional && !values[field.key]?.trim()) nextErrors[field.key] = `请填写${field.label}`;
    }
    if (nameError) nextErrors.name = nameError;
    setErrors(nextErrors);
    setSubmitError(null);
    if (Object.keys(nextErrors).length > 0) return;

    // 凭据交给后端，登录成功后存进系统凭据管理器
    const credentials = Object.fromEntries(
      meta.fields
        .map((f) => [f.key, (values[f.key] ?? "").trim()])
        .filter(([, v]) => v !== ""),
    );
    setSubmitting(true);
    try {
      const drive = await addDrive({ kind, name: trimmedName || defaultName(), credentials });
      toast.success(`已添加「${drive.name}」`);
      onDone(drive);
    } catch (err) {
      // 网盘要求短信验证时直接切到验证码登录，账号是手机号就顺手填上
      if (err instanceof ApiError && err.code === "smsRequired" && SMS_KINDS.has(kind)) {
        const account = values.account?.trim() ?? "";
        setSmsPrefill({ mobile: /^\+?\d{6,15}$/.test(account) ? account : "", notice: err.message });
        setMode("sms");
        return;
      }
      setSubmitError(errorMessage(err));
    } finally {
      setSubmitting(false);
    }
  }

  return (
    <form onSubmit={submit} className="flex h-full min-h-0">
      {/* 左：网盘列表 */}
      <aside className="flex w-56 shrink-0 flex-col border-r bg-muted/40">
        <div className="px-4 pt-5 pb-3">
          <DialogTitle id={`${id}-kind`}>添加网盘</DialogTitle>
          <p className="mt-1 text-xs text-muted-foreground">选择要连接的网盘</p>
        </div>
        <div className="min-h-0 flex-1 overflow-y-auto px-2 pb-3">
          <KindList labelledBy={`${id}-kind`} value={kind} disabled={submitting} onChange={changeKind} />
        </div>
        <div className="border-t p-2">
          <Button type="button" variant="outline" className="w-full justify-center" onClick={() => setImportOpen(true)}>
            <Cookie />
            从浏览器导入
          </Button>
          <BrowserImportDialog open={importOpen} onOpenChange={setImportOpen} />
        </div>
      </aside>

      {/* 右：登录表单 */}
      <section className="flex min-w-0 flex-1 flex-col">
        <header className="flex items-center gap-3 border-b px-6 py-4 pr-12">
          <DriveIcon kind={kind} className="size-10" />
          <div className="min-w-0">
            <h3 className="truncate text-base font-medium">{meta.label}</h3>
            <DialogDescription className="text-xs">登录凭据会保存在系统的凭据管理器中</DialogDescription>
          </div>
        </header>

        <fieldset disabled={submitting} className="grid min-h-0 flex-1 content-start gap-4 overflow-y-auto px-6 py-5">
          <div className="grid gap-2">
            <Label htmlFor={`${id}-name`}>显示名称</Label>
            <Input
              id={`${id}-name`}
              value={name}
              placeholder={defaultName()}
              autoComplete="off"
              aria-invalid={(errors.name ?? nameError) ? true : undefined}
              onChange={(e) => setName(e.target.value)}
            />
            {(errors.name ?? nameError) && <p className="text-xs text-destructive">{errors.name ?? nameError}</p>}
          </div>

          {(OAUTH_KINDS.has(kind) || QR_KINDS.has(kind) || SMS_KINDS.has(kind)) && (
            <Tabs value={mode} onValueChange={(v) => setMode(v as LoginMode)}>
              <TabsList className="w-full">
                {OAUTH_KINDS.has(kind) && <TabsTrigger value="oauth">授权登录</TabsTrigger>}
                {QR_KINDS.has(kind) && <TabsTrigger value="qr">扫码登录</TabsTrigger>}
                {SMS_KINDS.has(kind) && <TabsTrigger value="sms">短信登录</TabsTrigger>}
                <TabsTrigger value="manual">手动填写</TabsTrigger>
              </TabsList>
            </Tabs>
          )}

          {mode === "oauth" && OAUTH_KINDS.has(kind) ? (
            // 名称重复时先不发起授权，避免浏览器走完回来才发现要改名
            nameError ? (
              <p className="py-8 text-center text-sm text-muted-foreground">请先修改显示名称</p>
            ) : (
              <OAuthLogin kind={kind} name={trimmedName || defaultName()} onDone={onDone} />
            )
          ) : qr ? (
            // 名称重复时先不生成二维码，避免扫完码才因重名添加失败
            nameError ? (
              <p className="py-8 text-center text-sm text-muted-foreground">请先修改显示名称</p>
            ) : (
              <QrLogin kind={kind} name={trimmedName || defaultName()} onDone={onDone} />
            )
          ) : mode === "sms" ? (
            nameError ? (
              <p className="py-8 text-center text-sm text-muted-foreground">请先修改显示名称</p>
            ) : (
              <SmsLogin
                // 密码登录转过来时带着新的预填内容，重新挂载让手机号生效
                key={`${kind}-${smsPrefill?.mobile ?? ""}`}
                kind={kind}
                name={trimmedName || defaultName()}
                initialMobile={smsPrefill?.mobile}
                notice={smsPrefill?.notice}
                onDone={onDone}
              />
            )
          ) : (
            meta.fields.map((field) => (
              <div key={`${kind}-${field.key}`} className="grid gap-2">
                <Label htmlFor={`${id}-${field.key}`}>{field.label}</Label>
                {/* WebDAV 的服务器地址提供常用服务预设，一键填入；账号密码仍需手动填写 */}
                {kind === "webdav" && field.key === "url" && (
                  <div className="flex flex-wrap gap-1.5" role="group" aria-label="常用 WebDAV 服务预设">
                    {[
                      { label: "坚果云", url: "https://dav.jianguoyun.com/dav/" },
                      { label: "InfiniCLOUD", url: "https://webdav.infini.cloud/" },
                    ].map((preset) => (
                      <Button
                        key={preset.label}
                        type="button"
                        variant="outline"
                        size="xs"
                        onClick={() => {
                          setValues((v) => ({ ...v, url: preset.url }));
                          setErrors(({ url: _, ...rest }) => rest);
                        }}
                      >
                        {preset.label}
                      </Button>
                    ))}
                  </div>
                )}
                <SecretInput
                  id={`${id}-${field.key}`}
                  secret={field.secret}
                  value={values[field.key] ?? ""}
                  placeholder={field.placeholder}
                  autoComplete="off"
                  spellCheck={false}
                  aria-invalid={errors[field.key] ? true : undefined}
                  onChange={(e) => {
                    setValues((v) => ({ ...v, [field.key]: e.target.value }));
                    setErrors(({ [field.key]: _, ...rest }) => rest);
                  }}
                />
                {errors[field.key] ? (
                  <p className="text-xs text-destructive">{errors[field.key]}</p>
                ) : (
                  field.help && <p className="text-xs text-muted-foreground">{field.help}</p>
                )}
              </div>
            ))
          )}

          {submitError && (
            <p role="alert" className="rounded-md bg-destructive/10 px-3 py-2 text-sm text-destructive">
              {submitError}
            </p>
          )}
        </fieldset>

        <footer className="flex justify-end gap-2 border-t bg-muted/20 px-6 py-3">
          <DialogClose render={<Button type="button" variant="outline" />}>取消</DialogClose>
          {!qr && mode !== "sms" && mode !== "oauth" && (
            <Button type="submit" disabled={submitting}>
              {submitting ? "正在登录…" : "添加"}
            </Button>
          )}
        </footer>
      </section>
    </form>
  );
}
